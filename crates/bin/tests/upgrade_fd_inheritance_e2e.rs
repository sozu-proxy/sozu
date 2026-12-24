//! sozu#1668 end-to-end test: after worker and main upgrades, no sozu process
//! may hold a descriptor that belongs to another one.
//!
//! Every exec'd process inherits each descriptor its parent has not marked
//! close-on-exec. The main process hands over, on purpose, only the command
//! socket, each adopted worker's channel and SCM socket (to the next main) and
//! a worker's own channel, SCM socket and state file (to that worker). Before
//! the fix it also leaked: the main end of every worker's SCM socket into every
//! later worker, the channels of stopped workers and the upgrade-state file
//! and confirmation channel into the next main, and from there into its
//! workers, while each worker kept its deleted state file open. A worker that
//! holds a copy of another worker's main-side socket keeps that socket alive,
//! so its peer never sees EOF when the other end goes away.
//!
//! Spawns the real `sozu` binary (`CARGO_BIN_EXE_sozu`) with two workers, a
//! TCP and an HTTP listener, then runs `upgrade --worker 0`, `upgrade --worker
//! 1` and a main `upgrade`. After each step it reads `/proc/<pid>/fd` of the
//! main process (from the pid file) and of every running worker (from `sozu
//! --json status`) and fails when a socket inode is held by two sozu processes,
//! twice by one process, or when a process holds a deleted file. Linux-only.
//!
//! The main is hardened (non-dumpable), so its `/proc/<pid>/fd` is owned by
//! root of its user namespace. The fixture spawns it directly: this test
//! executable must itself run as root of a user namespace (`unshare --user
//! --map-root-user`) to list the main's descriptors. Run directly as an
//! ordinary user, the test fails naming the process, pid and path instead of
//! skipping it.
//!
//! `#[ignore]`d so a contributor's `cargo test` stays fast; CI runs the compiled
//! test executable under `sudo setpriv … unshare --user --map-root-user`, which
//! maps the normal runner owner UID/GID to namespace root, in the
//! `proc-observer-e2e` and `proc-observer-full` jobs of
//! `.github/workflows/ci.yml`. Run it by hand as root of a user namespace, for
//! example:
//!
//! ```bash
//! cargo test -p sozu --test upgrade_fd_inheritance_e2e --no-run
//! unshare --user --map-root-user -- target/debug/deps/upgrade_fd_inheritance_e2e-<hash> \
//!   --ignored --exact upgrades_leave_no_descriptor_shared_between_sozu_processes \
//!   --nocapture --test-threads=1
//! ```
#![cfg(target_os = "linux")]

use sozu_command_lib::{
    channel::Channel,
    proto::command::{Request, Response, ResponseStatus, UpgradeMain, request::RequestType},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{ErrorKind, Read},
    net::{TcpListener, TcpStream},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Owns the private process group of the spawned main, so a panic anywhere in
/// the test still reaches the main, its workers and any upgrade candidate.
struct ProcessGuard {
    process_group: u32,
    leader: Child,
}

impl ProcessGuard {
    fn new(leader: Child) -> Self {
        Self {
            process_group: leader.id(),
            leader,
        }
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        // The leader is reaped only after this signal, so its PID cannot be
        // reused while it names the process group this test created. The
        // group is killed even when the leader already exited: workers or the
        // upgraded main may still be members of it.
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(-(self.process_group as i32)),
            nix::sys::signal::Signal::SIGKILL,
        );
        let _ = self.leader.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local_addr")
        .port()
}

fn sozu(config_path: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args(["-c", config_path.to_str().unwrap(), "-t", "30000"])
        .args(args)
        .output()
        .expect("run sozu")
}

/// Pids of the workers the master reports as running, from `sozu --json
/// status`. Empty when the master does not answer yet.
fn running_workers(config_path: &Path) -> Vec<u32> {
    let output = sozu(config_path, &["--json", "status"]);
    let Ok(status) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return Vec::new();
    };
    status["WORKERS"]["vec"]
        .as_array()
        .into_iter()
        .flatten()
        // `RunState::Running` is 0 on the wire
        .filter(|worker| worker["run_state"].as_i64() == Some(0))
        .filter_map(|worker| worker["pid"].as_u64())
        .filter_map(|pid| u32::try_from(pid).ok())
        .collect()
}

fn is_gone(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| stat.contains(") Z "))
}

fn main_pid(pid_file: &Path) -> Option<u32> {
    std::fs::read_to_string(pid_file).ok()?.trim().parse().ok()
}

/// Wait until the master answers with two running workers, the set differs
/// from `before` (unless `before` is empty), and every pid of `before` that is
/// no longer running has exited.
fn wait_for_workers(config_path: &Path, before: &[u32]) -> Vec<u32> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let workers = running_workers(config_path);
        if workers.len() == 2
            && (before.is_empty() || workers.as_slice() != before)
            && before
                .iter()
                .filter(|pid| !workers.contains(pid))
                .all(|pid| is_gone(*pid))
        {
            return workers;
        }
        assert!(
            Instant::now() < deadline,
            "expected two settled running workers, got {workers:?} (before {before:?})"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// How long `descriptors` keeps scanning a process whose descriptors close
/// under each pass before it gives up.
const SCAN_SETTLE: Duration = Duration::from_secs(5);

/// Every socket inode and deleted file each process holds beyond its standard
/// streams, as `(process label, fd, target)`. Every process listed here was
/// settled before this call, so a descriptor that cannot be observed (the
/// directory, an entry or a link) fails the test with its context instead of
/// being skipped: an unobserved process proves nothing about leaks.
///
/// A settled process still closes descriptors in its own time. The main closes
/// its end of the `sozu --json status` connection that `wait_for_workers` has
/// just made only once it reads the client's EOF, after the CLI has exited, so
/// a pass can list that descriptor and find it gone at `read_link` (ENOENT).
/// Such a pass observed a close, not a leak, but it did not observe every
/// descriptor either: the whole process is scanned again, until one pass reads
/// every link it lists, and the result only ever comes from that complete pass.
/// A leaked descriptor stays open, so it cannot hide behind a rescan.
fn descriptors(step: &str, processes: &[(String, u32)]) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for (label, pid) in processes {
        let deadline = Instant::now() + SCAN_SETTLE;
        loop {
            match scan_process(step, label, *pid) {
                Ok(descriptors) => {
                    found.extend(descriptors);
                    break;
                }
                Err(closed) => {
                    assert!(
                        Instant::now() < deadline,
                        "{closed}, and no pass in {SCAN_SETTLE:?} read every descriptor it listed"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    found
}

/// One pass of `descriptors` over `/proc/<pid>/fd`. `Err` names a descriptor
/// the directory listed and `read_link` no longer found: the process closed it
/// during the pass. Every other failure panics with its context.
fn scan_process(
    step: &str,
    label: &str,
    pid: u32,
) -> Result<Vec<(String, String, String)>, String> {
    let fd_dir = format!("/proc/{pid}/fd");
    let entries = std::fs::read_dir(&fd_dir)
        .unwrap_or_else(|error| panic!("{step}: {label} (pid {pid}): read_dir {fd_dir}: {error}"));
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.unwrap_or_else(|error| {
            panic!("{step}: {label} (pid {pid}): read entry of {fd_dir}: {error}")
        });
        let fd = entry.file_name().to_string_lossy().into_owned();
        // Standard input, output and error are inherited by design.
        if matches!(fd.as_str(), "0" | "1" | "2") {
            continue;
        }
        let target = match std::fs::read_link(entry.path()) {
            Ok(target) => target,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(format!(
                    "{step}: {label} (pid {pid}): fd {fd} closed while {fd_dir} was being read"
                ));
            }
            Err(error) => panic!(
                "{step}: {label} (pid {pid}): read_link {} (fd {fd}): {error}",
                entry.path().display()
            ),
        };
        let target = target.to_string_lossy().into_owned();
        if target.starts_with("socket:[") || target.ends_with(" (deleted)") {
            found.push((label.to_owned(), fd, target));
        }
    }
    Ok(found)
}

/// Wait until the worker that accepted `probe` has closed its end of it.
///
/// A TCP listener without a cluster accepts a connection and drops it at once
/// (`TcpProxy::create_session`, `crates/lib/src/tcp.rs`), but in the worker's own
/// time. A probe dropped as soon as it connects therefore leaves the accepted
/// socket in flight in a worker, and a scan that runs meanwhile can list its
/// descriptor in `/proc/<pid>/fd` and see it gone at `read_link` (ENOENT): a
/// closed descriptor, not a leak, which `descriptors` answers with another
/// pass rather than skip what it cannot observe. The worker's FIN, or its RST,
/// reaches the probe only after that close, so reading the probe to its end
/// orders every close before the scan, and the probes never cost a rescan.
fn wait_for_worker_close(mut probe: TcpStream, address: std::net::SocketAddr) {
    probe
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set a read timeout on the probe");
    let mut byte = [0u8; 1];
    loop {
        match probe.read(&mut byte) {
            // The worker sends nothing on a listener without a cluster; EOF
            // is its close.
            Ok(0) => return,
            Ok(_) => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) =>
            {
                return;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => panic!(
                "listener {address} after upgrade: the worker never closed the probe: {error}"
            ),
        }
    }
}

/// The violations after `step`: a socket inode held twice, anywhere, and any
/// deleted file still open.
fn violations(step: &str, processes: &[(String, u32)]) -> Vec<String> {
    let found = descriptors(step, processes);
    let mut by_socket: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut problems = Vec::new();
    for (label, fd, target) in &found {
        if target.starts_with("socket:[") {
            by_socket
                .entry(target.as_str())
                .or_default()
                .push(format!("{label} fd {fd}"));
        } else {
            problems.push(format!("{step}: {label} fd {fd} holds {target}"));
        }
    }
    for (socket, holders) in by_socket {
        if holders.len() > 1 {
            problems.push(format!("{step}: {socket} held by {}", holders.join(", ")));
        }
    }
    problems
}

fn processes(pid_file: &Path, workers: &[u32]) -> Vec<(String, u32)> {
    let mut processes = vec![("main".to_owned(), main_pid(pid_file).expect("pid file"))];
    processes.extend(
        workers
            .iter()
            .map(|pid| (format!("worker pid {pid}"), *pid)),
    );
    processes
}

/// Ask the current main to shut down and give it time to go. The
/// [`ProcessGuard`] is the backstop, and the original leader is never reaped
/// here.
fn stop(config_path: &Path, pid_file: &Path) {
    let main = main_pid(pid_file);
    let _ = sozu(config_path, &["shutdown"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && main.is_some_and(|pid| !is_gone(pid)) {
        thread::sleep(Duration::from_millis(50));
    }
}

fn upgrade_main_only(socket_path: &Path) -> Response {
    let mut channel: Channel<Request, Response> = Channel::from_path(
        socket_path.to_str().expect("UTF-8 command socket"),
        4096,
        65536,
    )
    .expect("connect to main");
    channel.blocking().expect("blocking command channel");
    channel
        .write_message(&RequestType::UpgradeMain(UpgradeMain {}).into())
        .expect("send UpgradeMain");
    loop {
        let response = channel
            .read_message_blocking_timeout(Some(Duration::from_secs(10)))
            .expect("read UpgradeMain response");
        if response.status != ResponseStatus::Processing as i32 {
            return response;
        }
    }
}

#[test]
#[ignore = "process-level: exercises repeated main handoffs and a real worker crash"]
fn inherited_worker_exit_restores_capacity_after_main_handoff() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config_path = temp.path().join("config.toml");
    let socket_path = temp.path().join("sozu.sock");
    let pid_file = temp.path().join("sozu.pid");
    let config = format!(
        r#"
command_socket = "{socket}"
pid_file_path = "{pid_file}"
worker_count = 1
worker_automatic_restart = true
handle_process_affinity = false
log_level = "info"
log_target = "stdout"
"#,
        socket = socket_path.display(),
        pid_file = pid_file.display(),
    );
    std::fs::write(&config_path, config).expect("write config");
    let _guard = ProcessGuard::new(
        Command::new(env!("CARGO_BIN_EXE_sozu"))
            .args(["start", "-c", config_path.to_str().unwrap()])
            .process_group(0)
            .spawn()
            .expect("spawn sozu start"),
    );
    let ready_by = Instant::now() + Duration::from_secs(10);
    let worker = loop {
        if let [worker] = running_workers(&config_path).as_slice() {
            break *worker;
        }
        assert!(Instant::now() < ready_by, "original worker never ran");
        thread::sleep(Duration::from_millis(50));
    };
    // The original main still owns its live child in our private process
    // group. Hold its identity across the upgrade, independently of Sōzu.
    // SAFETY: pidfd_open takes a pid and flags and returns a fresh fd on success.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, worker as libc::pid_t, 0) };
    assert!(fd >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
    // SAFETY: successful pidfd_open returned this descriptor to the test.
    let worker_handle = unsafe { OwnedFd::from_raw_fd(fd as i32) };

    for attempt in 0..2 {
        let old_main = main_pid(&pid_file).expect("old main pid");
        if attempt == 1 {
            // Force the next candidate to abort after receiving the snapshot.
            let saved_pid = temp.path().join("saved.pid");
            std::fs::rename(&pid_file, &saved_pid).expect("move pid file");
            std::fs::create_dir(&pid_file).expect("block candidate pid file");
            let refused = upgrade_main_only(&socket_path);
            std::fs::remove_dir(&pid_file).expect("unblock candidate pid file");
            std::fs::rename(&saved_pid, &pid_file).expect("restore pid file");
            assert_eq!(
                refused.status,
                ResponseStatus::Failure as i32,
                "{refused:?}"
            );
            assert_eq!(main_pid(&pid_file), Some(old_main));
            assert_eq!(running_workers(&config_path), [worker]);
        }
        let upgraded = upgrade_main_only(&socket_path);
        assert_eq!(upgraded.status, ResponseStatus::Ok as i32, "{upgraded:?}");
        assert_ne!(main_pid(&pid_file), Some(old_main));
        assert_eq!(running_workers(&config_path), [worker]);
    }

    // SAFETY: the test owns the original worker's pidfd and sends SIGKILL
    // to that process alone, with no siginfo and zero flags.
    let signal = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            worker_handle.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    assert_eq!(
        signal,
        0,
        "pidfd_send_signal: {}",
        std::io::Error::last_os_error()
    );
    let recovery_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let running = running_workers(&config_path);
        if let [replacement] = running.as_slice()
            && *replacement != worker
        {
            break;
        }
        assert!(
            Instant::now() < recovery_deadline,
            "actual inherited worker exit did not restore capacity: exited={}, running={running:?}",
            is_gone(worker)
        );
        thread::sleep(Duration::from_millis(50));
    }

    let upgraded = upgrade_main_only(&socket_path);
    assert_eq!(upgraded.status, ResponseStatus::Ok as i32, "{upgraded:?}");
    assert!(
        sozu(&config_path, &["shutdown"]).status.success(),
        "the recovered fleet must shut down after another main handoff"
    );
}

#[test]
#[ignore = "process-level: spawns a real master and workers, upgrades them and binds ephemeral ports; run from the dedicated CI step or with --ignored (see module docs)"]
fn upgrades_leave_no_descriptor_shared_between_sozu_processes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let socket_path = temp.path().join("sozu.sock");
    let config_path = temp.path().join("config.toml");
    let pid_file = temp.path().join("sozu.pid");

    let config = format!(
        r#"
command_socket = "{socket}"
pid_file_path = "{pid_file}"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 2
worker_automatic_restart = false
handle_process_affinity = false
log_level = "info"
log_target = "stderr"
max_connections = 100
activate_listeners = true

[[listeners]]
protocol = "tcp"
address = "127.0.0.1:{tcp_port}"

[[listeners]]
protocol = "http"
address = "127.0.0.1:{http_port}"
"#,
        socket = socket_path.display(),
        pid_file = pid_file.display(),
        tcp_port = free_port(),
        http_port = free_port(),
    );
    std::fs::write(&config_path, &config).expect("write config");

    let guard = ProcessGuard::new(
        Command::new(env!("CARGO_BIN_EXE_sozu"))
            .args(["start", "-c", config_path.to_str().unwrap()])
            .process_group(0)
            .spawn()
            .expect("spawn sozu start"),
    );

    let mut problems = Vec::new();
    let workers = wait_for_workers(&config_path, &[]);
    problems.extend(violations("start", &processes(&pid_file, &workers)));

    let mut current = workers;
    for index in 0..2 {
        let worker_id = index.to_string();
        let output = sozu(&config_path, &["upgrade", "--worker", &worker_id]);
        assert!(
            output.status.success(),
            "upgrade --worker {worker_id} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        current = wait_for_workers(&config_path, &current);
        problems.extend(violations(
            &format!("after upgrade --worker {worker_id}"),
            &processes(&pid_file, &current),
        ));
    }

    let old_main = main_pid(&pid_file).expect("pid file");
    let output = sozu(&config_path, &["upgrade"]);
    assert!(
        output.status.success(),
        "main upgrade failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while main_pid(&pid_file) == Some(old_main) || !is_gone(old_main) {
        assert!(Instant::now() < deadline, "the old main never handed over");
        thread::sleep(Duration::from_millis(100));
    }
    let current = wait_for_workers(&config_path, &current);
    problems.extend(violations(
        "after the main upgrade",
        &processes(&pid_file, &current),
    ));

    stop(&config_path, &pid_file);
    drop(guard);

    assert!(
        problems.is_empty(),
        "descriptors leaked between sozu processes:\n{}",
        problems.join("\n")
    );
}

#[test]
#[ignore = "process-level: reads hardened workers' socket inodes under a root user namespace (see module docs)"]
fn worker_upgrade_preserves_sockets_across_listener_batches() {
    use std::fmt::Write as _;

    let temp = tempfile::tempdir().expect("tempdir");
    let socket_path = temp.path().join("sozu.sock");
    let config_path = temp.path().join("config.toml");
    let pid_file = temp.path().join("sozu.pid");
    let reservations = (0..205)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("reserve a distinct listener port"))
        .collect::<Vec<_>>();
    let addresses = reservations
        .iter()
        .map(|listener| listener.local_addr().expect("reserved listener address"))
        .collect::<Vec<_>>();
    let mut config = format!(
        r#"
command_socket = "{socket}"
pid_file_path = "{pid_file}"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 2
worker_automatic_restart = false
handle_process_affinity = false
log_level = "warn"
log_target = "stdout"
max_connections = 16
activate_listeners = true
"#,
        socket = socket_path.display(),
        pid_file = pid_file.display(),
    );
    for address in &addresses {
        writeln!(
            config,
            "\n[[listeners]]\nprotocol = \"tcp\"\naddress = \"{address}\""
        )
        .expect("append listener configuration");
    }
    std::fs::write(&config_path, config).expect("write config");
    drop(reservations);
    let guard = ProcessGuard::new(
        Command::new(env!("CARGO_BIN_EXE_sozu"))
            .args([
                "start",
                "-c",
                config_path.to_str().expect("UTF-8 config path"),
            ])
            .process_group(0)
            .spawn()
            .expect("spawn sozu start"),
    );
    let before = wait_for_workers(&config_path, &[]);
    let socket_inodes = |pid| {
        descriptors("observe worker sockets", &[("worker".to_owned(), pid)])
            .into_iter()
            .map(|(_, _, target)| target)
            .filter(|target| target.starts_with("socket:["))
            .collect::<BTreeSet<_>>()
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let original_sockets = loop {
        let observed = before
            .iter()
            .map(|&pid| (pid, socket_inodes(pid)))
            .collect::<BTreeMap<_, _>>();
        // The command and SCM channels are the only other sockets in this
        // configuration. Wait for the static listener requests to take effect.
        if observed
            .values()
            .all(|sockets| sockets.len() >= addresses.len() + 2)
        {
            break observed;
        }
        assert!(
            Instant::now() < deadline,
            "listeners never finished starting"
        );
        thread::sleep(Duration::from_millis(50));
    };

    let output = sozu(&config_path, &["upgrade", "--worker", "0"]);
    assert!(
        output.status.success(),
        "the worker must upgrade across listener batches: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after = wait_for_workers(&config_path, &before);
    let retired = before
        .iter()
        .find(|pid| !after.contains(pid))
        .expect("one retired worker");
    let replacement = *after
        .iter()
        .find(|pid| !before.contains(pid))
        .expect("one replacement worker");
    let replacement_sockets = socket_inodes(replacement);
    assert_eq!(
        original_sockets[retired]
            .intersection(&replacement_sockets)
            .count(),
        addresses.len(),
        "the replacement must inherit every listening socket, preserving its kernel queues"
    );
    for address in addresses {
        let probe = TcpStream::connect_timeout(&address, Duration::from_secs(1))
            .unwrap_or_else(|error| panic!("listener {address} after upgrade: {error}"));
        wait_for_worker_close(probe, address);
    }
    let leaks = violations(
        "after batched worker upgrade",
        &processes(&pid_file, &after),
    );
    assert!(leaks.is_empty(), "descriptor leaks: {}", leaks.join("\n"));

    stop(&config_path, &pid_file);
    drop(guard);
}

#[test]
fn process_guard_kills_owned_group_descendant_when_the_test_panics() {
    let temp = tempfile::tempdir().expect("tempdir");
    let descendant_pid_file = temp.path().join("descendant.pid");
    // The guard owns the group from the instant the leader exists, so a panic
    // in any later setup step still unwinds through it.
    let guard = ProcessGuard::new(
        Command::new("/bin/sh")
            .args([
                "-c",
                "sleep 60 & printf '%s\\n' \"$!\" > \"$1\"; exit 0",
                "owned-process-group",
                descendant_pid_file.to_str().expect("UTF-8 path"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn process-group leader"),
    );
    let process_group = guard.process_group;

    // The leader exits after publishing the descendant; it stays an unreaped
    // zombie, so its PID cannot be reused while it names the group.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !is_gone(process_group) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(is_gone(process_group), "the leader never exited");
    let descendant: u32 = std::fs::read_to_string(&descendant_pid_file)
        .expect("the leader publishes the descendant pid")
        .trim()
        .parse()
        .expect("numeric descendant pid");
    assert!(!is_gone(descendant), "the descendant must be live");

    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = guard;
        panic!("simulated assertion failure while the guard is scoped");
    }));
    assert!(unwound.is_err());

    let deadline = Instant::now() + Duration::from_secs(5);
    while !is_gone(descendant) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(25));
    }
    let survived = !is_gone(descendant);
    // Keep a red run self-cleaning: the group stays alive, so its id is not
    // reusable, while any member is live.
    if survived {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(-(process_group as i32)),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    assert!(
        !survived,
        "the guard left a descendant of its process group alive"
    );
}

#[test]
fn a_descriptor_closed_during_the_scan_is_scanned_again() {
    // A thread opens and closes socket pairs while this process scans its own
    // `/proc/<pid>/fd`, so some scans list a descriptor that is gone by the
    // time `read_link` reaches it, as the main's end of a finished `sozu
    // status` connection can be.
    let stop = Arc::new(AtomicBool::new(false));
    let churning = Arc::new(AtomicBool::new(false));
    let churn = {
        let stop = Arc::clone(&stop);
        let churning = Arc::clone(&churning);
        thread::spawn(move || {
            let mut pairs = 0u64;
            while !stop.load(Ordering::Relaxed) {
                drop(UnixStream::pair().expect("socket pair"));
                pairs += 1;
                churning.store(true, Ordering::Relaxed);
            }
            pairs
        })
    };
    let this_process = [("this test".to_owned(), std::process::id())];
    let scanned = std::panic::catch_unwind(|| {
        // On a loaded machine, 500 scans can be over before the thread has had its
        // first turn.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut scans = 0;
        while scans < 500 || (!churning.load(Ordering::Relaxed) && Instant::now() < deadline) {
            descriptors("self scan", &this_process);
            scans += 1;
        }
    });
    stop.store(true, Ordering::Relaxed);
    let pairs = churn.join().expect("the churn thread");
    assert!(pairs > 0, "the churn thread never opened a socket pair");
    if let Err(panic) = scanned {
        std::panic::resume_unwind(panic);
    }
}
