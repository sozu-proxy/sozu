//! `handle_process_affinity` end-to-end test: with the key on, `sozu start`
//! pins each worker to one of the CPUs the main process may use, and a worker
//! started later by `sozu upgrade --worker` is pinned too. With the key off,
//! no worker is pinned.
//!
//! The key used to be documented and parsed while nothing read it: the former
//! `set_workers_affinity` (`crates/bin/src/util.rs`) had no caller, and every worker
//! ran on every CPU.
//!
//! Spawns the real `sozu` binary (`CARGO_BIN_EXE_sozu`) with two workers and
//! no listener, reads the worker pids from `sozu status --json`, and reads
//! each process's `Cpus_allowed_list` in `/proc`. The assertions hold on any
//! number of CPUs: with one, both workers share it.
//!
//! `#[ignore]`d so a contributor's `cargo test` stays fast; CI runs it from its
//! process-level e2e step (`.github/workflows/ci.yml`). Run it by hand with:
//!
//! ```bash
//! cargo test -p sozu --test process_affinity_e2e -- --ignored
//! ```
//!
//! TO SEE THIS RED: remove the `self.server.rebalance_worker_affinity()` call
//! from `CommandHub::turn` (`crates/bin/src/command/server.rs`). Every worker then runs
//! on the main process's whole set.
#![cfg(target_os = "linux")]

use std::{
    collections::BTreeSet,
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};

/// The CPUs `/proc/<pid>/status` allows the process to run on.
fn cpus_allowed(pid: u32) -> BTreeSet<usize> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_else(|error| panic!("read /proc/{pid}/status: {error}"));
    let list = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .expect("Cpus_allowed_list")
        .trim();
    let mut cpus = BTreeSet::new();
    for range in list.split(',') {
        match range.split_once('-') {
            Some((first, last)) => {
                let (first, last): (usize, usize) =
                    (first.parse().expect("cpu"), last.parse().expect("cpu"));
                cpus.extend(first..=last);
            }
            None => {
                cpus.insert(range.parse().expect("cpu"));
            }
        }
    }
    cpus
}

fn sozu(config_path: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args(["-c", config_path.to_str().unwrap()])
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `(worker id, pid)` of every running worker, from `sozu status --json`.
fn running_workers(config_path: &Path) -> Option<Vec<(u64, u32)>> {
    let status: serde_json::Value =
        serde_json::from_str(&sozu(config_path, &["status", "--json"])?).ok()?;
    let workers = status["WORKERS"]["vec"].as_array()?;
    workers
        .iter()
        .filter(|worker| worker["run_state"].as_u64() == Some(0))
        .map(|worker| Some((worker["id"].as_u64()?, worker["pid"].as_u64()? as u32)))
        .collect()
}

/// Wait until `count` workers run, and return them.
fn wait_for_workers(config_path: &Path, count: usize, ignore: &[u64]) -> Vec<(u64, u32)> {
    let ready_by = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(workers) = running_workers(config_path) {
            let workers: Vec<_> = workers
                .into_iter()
                .filter(|(id, _)| !ignore.contains(id))
                .collect();
            if workers.len() == count {
                return workers;
            }
        }
        assert!(
            Instant::now() < ready_by,
            "{count} workers never answered on {}",
            config_path.display()
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn stop(mut master: Child) {
    let _ = kill(Pid::from_raw(master.id() as i32), Signal::SIGTERM);
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        if master.try_wait().expect("try_wait").is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = master.kill();
    let _ = master.wait();
}

/// Start a master with two workers. `cpus`, when given, is the only set the
/// master may run on, as a cpuset or `taskset` would make it.
fn start(temp: &Path, affinity: bool, cpus: Option<Vec<usize>>) -> (Child, std::path::PathBuf) {
    let socket_path = temp.join("sozu.sock");
    let config_path = temp.join("config.toml");
    let config = format!(
        r#"
command_socket = "{socket}"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 2
worker_automatic_restart = false
handle_process_affinity = {affinity}
log_level = "info"
log_target = "stderr"
max_connections = 100
activate_listeners = true
"#,
        socket = socket_path.display(),
    );
    std::fs::write(&config_path, &config).expect("write config");
    let mut command = Command::new(env!("CARGO_BIN_EXE_sozu"));
    command
        .env_remove("RUST_LOG")
        .args(["start", "-c", config_path.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(cpus) = cpus {
        // SAFETY: between fork and exec the closure only builds a CPU set on
        // its own stack and makes one system call, both async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                let mut set: libc::cpu_set_t = std::mem::zeroed();
                for cpu in &cpus {
                    libc::CPU_SET(*cpu, &mut set);
                }
                if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let master = command.spawn().expect("spawn sozu start");
    (master, config_path)
}

/// Each worker is pinned to exactly one CPU of the main process's set, and
/// two workers share a CPU only when there are more workers than CPUs.
fn pinned(workers: &[(u64, u32)], main_cpus: &BTreeSet<usize>) -> Result<(), String> {
    let mut taken = BTreeSet::new();
    for (id, pid) in workers {
        let cpus = cpus_allowed(*pid);
        if cpus.len() != 1 {
            return Err(format!(
                "worker {id} (pid {pid}) may run on {cpus:?}, not on one CPU"
            ));
        }
        let cpu = *cpus.first().unwrap();
        if !main_cpus.contains(&cpu) {
            return Err(format!(
                "worker {id} is pinned to CPU {cpu}, outside the main process's {main_cpus:?}"
            ));
        }
        taken.insert(cpu);
    }
    if taken.len() != workers.len().min(main_cpus.len()) {
        return Err(format!(
            "the workers {workers:?} share {taken:?} instead of spreading over {main_cpus:?}"
        ));
    }
    Ok(())
}

/// Poll `check` until it passes, or for `within`, and return its last verdict.
fn eventually(
    within: Duration,
    mut check: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let end = Instant::now() + within;
    loop {
        let verdict = check();
        if verdict.is_ok() || Instant::now() > end {
            return verdict;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// The master may run on two CPUs at most (on one if the machine has one),
/// so its two workers fill them. A worker upgrade starts a third worker
/// while the old one still runs: once the old one is gone, the two workers
/// left must run on the two CPUs again, not share one.
#[test]
#[ignore = "process-level: spawns a real master and workers; run from the dedicated CI step or with --ignored (see module docs)"]
fn workers_are_pinned_at_start_and_after_a_worker_upgrade() {
    let own = cpus_allowed(std::process::id());
    let two: Vec<usize> = own.iter().copied().take(2).collect();
    let temp = tempfile::tempdir().expect("tempdir");
    let (master, config_path) = start(temp.path(), true, Some(two.clone()));
    let main_pid = master.id();

    let outcome = std::panic::catch_unwind(|| {
        let main_cpus = cpus_allowed(main_pid);
        assert_eq!(
            main_cpus.iter().copied().collect::<Vec<_>>(),
            two,
            "the master runs on the CPUs it was started on"
        );
        let workers = wait_for_workers(&config_path, 2, &[]);
        eventually(Duration::from_secs(10), || pinned(&workers, &main_cpus))
            .unwrap_or_else(|failure| panic!("at start: {failure}"));
        assert_eq!(
            cpus_allowed(main_pid),
            main_cpus,
            "the main process keeps the set it started with"
        );

        // The replacement of a worker is pinned as well, and the CPU the old
        // worker leaves is handed out again.
        let (old_id, _) = workers[0];
        sozu(&config_path, &["upgrade", "--worker", &old_id.to_string()])
            .expect("sozu upgrade --worker");
        eventually(Duration::from_secs(10), || {
            let workers = running_workers(&config_path).ok_or("sozu status")?;
            if workers.iter().any(|(id, _)| *id == old_id) {
                return Err(format!("worker {old_id} still runs"));
            }
            if workers.len() != 2 {
                return Err(format!("{} workers run, not 2", workers.len()));
            }
            pinned(&workers, &main_cpus)
        })
        .unwrap_or_else(|failure| panic!("after the worker upgrade: {failure}"));
    });
    stop(master);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[test]
#[ignore = "process-level: spawns a real master and workers; run from the dedicated CI step or with --ignored (see module docs)"]
fn workers_are_not_pinned_without_the_key() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (master, config_path) = start(temp.path(), false, None);
    let main_pid = master.id();

    let outcome = std::panic::catch_unwind(|| {
        let workers = wait_for_workers(&config_path, 2, &[]);
        let main_cpus = cpus_allowed(main_pid);
        for (id, pid) in &workers {
            assert_eq!(
                cpus_allowed(*pid),
                main_cpus,
                "worker {id} must keep the main process's set"
            );
        }
    });
    stop(master);
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}
