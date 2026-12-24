//! A main upgrade under systemd ends with the unit `active` again.
//!
//! Under `Type=notify` with `NotifyAccess=main`, as in the packaged units,
//! systemd takes a notification only from the process it knows as the
//! service's main process, and drops the others. `sozu upgrade` opens a reload
//! window: the old main sends `RELOADING=1`, and the window closes on the next
//! `READY=1` systemd takes. The replacement main used to send `MAINPID=` and
//! `READY=1` itself, from a PID systemd did not know: both were dropped, and
//! the unit stayed `reloading` until systemd's reload timeout (90 s by
//! default), with `ReloadResult=timeout`. The old main now hands the main PID
//! over itself, before COMMIT (`hand_main_pid_to_replacement`,
//! `crates/bin/src/command/upgrade.rs`).
//!
//! The test plays systemd's side. It binds a datagram socket, passes it to the
//! real `sozu` binary (`CARGO_BIN_EXE_sozu`) as `NOTIFY_SOCKET`, and reads the
//! sender of each datagram from `SCM_CREDENTIALS`, which is what systemd
//! checks. It keeps, as systemd does, the main PID (first the process it
//! started), drops a datagram from any other process, follows an accepted
//! `MAINPID=`, and tracks the unit's state. After `sozu upgrade`, the main PID
//! must be the new main process, as named in the PID file, and the state must
//! be ready again.
//!
//! `#[ignore]`d so a contributor's `cargo test` stays fast; CI runs it from its
//! process-level e2e step (`.github/workflows/ci.yml`). Run it by hand with:
//!
//! ```bash
//! cargo test -p sozu --test main_upgrade_notify_e2e -- --ignored
//! ```
//!
//! TO SEE THIS RED: remove the `hand_main_pid_to_replacement` call from
//! `commit_and_wait_for_activation` (`crates/bin/src/command/upgrade.rs`). The
//! replacement's `MAINPID=` and `READY=1` are then dropped, and the state
//! stays `reloading`.
#![cfg(target_os = "linux")]

use std::{
    fs,
    os::{
        fd::AsRawFd,
        unix::{net::UnixDatagram, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};

/// One datagram: the PID `SCM_CREDENTIALS` names as its sender, and its
/// lines.
#[derive(Debug)]
struct Notification {
    sender: i32,
    lines: Vec<String>,
}

/// A datagram socket that receives the sender's credentials with each
/// datagram, as systemd's notification socket does.
fn notify_socket(path: &Path) -> UnixDatagram {
    let socket = UnixDatagram::bind(path).expect("bind the notification socket");
    let enable: libc::c_int = 1;
    // SAFETY: `socket` is an open socket; the option value is a `c_int` that
    // lives across the call, and its size is passed with it.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            (&enable as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    assert_eq!(
        result,
        0,
        "SO_PASSCRED: {}",
        std::io::Error::last_os_error()
    );
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set a read timeout");
    socket
}

/// The next datagram and its sender, or `None` once none arrived for 100 ms.
fn receive(socket: &UnixDatagram) -> Option<Notification> {
    let mut payload = [0u8; 4096];
    // Room for one `struct ucred` control message, 8-byte aligned.
    let mut control = [0u64; 8];
    let mut iov = libc::iovec {
        iov_base: payload.as_mut_ptr().cast(),
        iov_len: payload.len(),
    };
    // SAFETY: all-zero is a valid `msghdr`; the pointers set below outlive the
    // `recvmsg` call.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = std::mem::size_of_val(&control) as _;
    // SAFETY: `header` describes buffers owned by this frame, and the kernel
    // writes at most `iov_len` and `msg_controllen` bytes into them.
    let received = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut header, 0) };
    if received < 0 {
        let error = std::io::Error::last_os_error();
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "recvmsg: {error}"
        );
        return None;
    }
    let mut sender = None;
    // SAFETY: `header` was filled by `recvmsg`; the CMSG_* macros walk the
    // control buffer it describes, and an `SCM_CREDENTIALS` message carries
    // one `struct ucred`, read unaligned.
    unsafe {
        let mut message = libc::CMSG_FIRSTHDR(&header);
        while !message.is_null() {
            if (*message).cmsg_level == libc::SOL_SOCKET
                && (*message).cmsg_type == libc::SCM_CREDENTIALS
            {
                let credentials: libc::ucred =
                    std::ptr::read_unaligned(libc::CMSG_DATA(message).cast());
                sender = Some(credentials.pid);
            }
            message = libc::CMSG_NXTHDR(&header, message);
        }
    }
    let text = String::from_utf8_lossy(&payload[..received as usize]);
    Some(Notification {
        sender: sender.expect("every datagram carries its sender's credentials"),
        lines: text.lines().map(str::to_owned).collect(),
    })
}

/// systemd's view of a `Type=notify`, `NotifyAccess=main` service.
#[derive(Debug)]
struct Unit {
    main_pid: i32,
    ready: bool,
    reloading: bool,
    dropped: Vec<Notification>,
}

impl Unit {
    fn started(main_pid: i32) -> Self {
        Self {
            main_pid,
            ready: false,
            reloading: false,
            dropped: Vec::new(),
        }
    }

    /// Take or drop one notification, as `NotifyAccess=main` does.
    fn take(&mut self, notification: Notification) {
        if notification.sender != self.main_pid {
            self.dropped.push(notification);
            return;
        }
        for line in &notification.lines {
            if let Some(pid) = line.strip_prefix("MAINPID=") {
                self.main_pid = pid.parse().expect("MAINPID= names a pid");
            } else if line == "READY=1" {
                self.ready = true;
                self.reloading = false;
            } else if line == "RELOADING=1" {
                self.reloading = true;
            }
        }
    }

    /// Read every notification that arrives until `done` holds, or panic
    /// after `within`.
    fn follow(
        &mut self,
        socket: &UnixDatagram,
        within: Duration,
        what: &str,
        done: impl Fn(&Self) -> bool,
    ) {
        let deadline = Instant::now() + within;
        loop {
            while let Some(notification) = receive(socket) {
                self.take(notification);
            }
            if done(self) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{what}, systemd's view: {self:?}"
            );
        }
    }
}

fn sozu(config_path: &Path, args: &[&str]) -> bool {
    Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args(["-c", config_path.to_str().unwrap()])
        .args(args)
        .env_remove("NOTIFY_SOCKET")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn read_pid(pid_file: &Path) -> Option<i32> {
    fs::read_to_string(pid_file).ok()?.trim().parse().ok()
}

fn process_exists(pid: i32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Start a main process with `NOTIFY_SOCKET` set, whose launcher left it
/// `sigchld` as the disposition of `SIGCHLD`.
fn start(
    temp: &Path,
    notify_path: &Path,
    worker_count: u16,
    sigchld: libc::sighandler_t,
) -> (Child, PathBuf, PathBuf) {
    let socket_path = temp.join("sozu.sock");
    let config_path = temp.join("config.toml");
    let pid_file = temp.join("sozu.pid");
    let config = format!(
        r#"
command_socket = "{socket}"
pid_file_path = "{pid_file}"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = {worker_count}
worker_automatic_restart = false
log_level = "info"
log_target = "stderr"
max_connections = 100
activate_listeners = true
"#,
        socket = socket_path.display(),
        pid_file = pid_file.display(),
    );
    fs::write(&config_path, &config).expect("write config");
    let mut command = Command::new(env!("CARGO_BIN_EXE_sozu"));
    command
        .env_remove("RUST_LOG")
        .env("NOTIFY_SOCKET", notify_path)
        .args(["start", "-c", config_path.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `signal` is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            libc::signal(libc::SIGCHLD, sigchld);
            Ok(())
        });
    }
    let master = command.spawn().expect("spawn sozu start");
    (master, config_path, pid_file)
}

/// Stop the main process `pid` with `SIGTERM`, and wait for it to be gone.
fn stop(pid: i32) {
    let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
    let end = Instant::now() + Duration::from_secs(20);
    while process_exists(pid) && Instant::now() < end {
        thread::sleep(Duration::from_millis(50));
    }
    if process_exists(pid) {
        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
    }
}

#[test]
#[ignore = "spawns the sozu binary and upgrades its main process"]
fn a_main_upgrade_hands_the_main_pid_over_and_ends_ready() {
    let temp = tempfile::tempdir().expect("tempdir");
    let notify_path = temp.path().join("notify.sock");
    let socket = notify_socket(&notify_path);
    let (mut master, config_path, pid_file) = start(temp.path(), &notify_path, 1, libc::SIG_DFL);
    let first_main = master.id() as i32;

    let mut unit = Unit::started(first_main);
    unit.follow(
        &socket,
        Duration::from_secs(20),
        "the main process never sent READY=1",
        |unit| unit.ready,
    );
    assert!(
        unit.dropped.is_empty(),
        "before the upgrade, systemd dropped {:?}",
        unit.dropped
    );
    assert_eq!(
        read_pid(&pid_file),
        Some(first_main),
        "the process systemd started is the main process"
    );

    assert!(sozu(&config_path, &["upgrade"]), "sozu upgrade failed");
    // The old main is this test's child: reap it, or it stays a zombie.
    let exit_by = Instant::now() + Duration::from_secs(20);
    while master.try_wait().expect("try_wait").is_none() {
        assert!(
            Instant::now() < exit_by,
            "the old main process never exited"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let new_main = read_pid(&pid_file).expect("the new main process wrote its PID file");
    assert_ne!(
        new_main, first_main,
        "the PID file still names the old main process"
    );

    unit.follow(
        &socket,
        Duration::from_secs(5),
        "after the main upgrade, systemd does not see the new main process ready",
        |unit| unit.main_pid == new_main && unit.ready && !unit.reloading,
    );
    stop(new_main);
}

/// Stops the main process at the end of a test, whatever its outcome.
struct Main(i32);

impl Drop for Main {
    fn drop(&mut self) {
        stop(self.0);
    }
}

/// Without a worker, the main processes do alone two things that the launch and
/// the upgrade of a worker would do as well: wait for the protocol probe
/// although the launcher of Sōzu ignores `SIGCHLD`, and close the reload window.
///
/// TO SEE THIS RED: in `Kernel::probe_new_main`
/// (`crates/bin/src/command/system.rs`), delete the call to
/// `ensure_waitable_children`; in `PreparedMain::take_over`
/// (`crates/bin/src/upgrade.rs`), do not send `READY=1`.
#[test]
#[ignore = "spawns the sozu binary and upgrades its main process"]
fn a_main_upgrade_without_a_worker_ends_ready() {
    let temp = tempfile::tempdir().expect("tempdir");
    let notify_path = temp.path().join("notify.sock");
    let socket = notify_socket(&notify_path);
    let (mut master, config_path, pid_file) = start(temp.path(), &notify_path, 0, libc::SIG_IGN);
    let mut main = Main(master.id() as i32);
    let mut unit = Unit::started(main.0);
    unit.follow(
        &socket,
        Duration::from_secs(20),
        "the main process never sent READY=1",
        |unit| unit.ready,
    );

    assert!(sozu(&config_path, &["upgrade"]), "sozu upgrade failed");
    main.0 = read_pid(&pid_file).expect("the new main process wrote its PID file");
    unit.follow(
        &socket,
        Duration::from_secs(5),
        "after the main upgrade, systemd does not see the new main process ready",
        |unit| unit.main_pid == main.0 && unit.ready && !unit.reloading,
    );
    let exit_by = Instant::now() + Duration::from_secs(20);
    while master.try_wait().expect("try_wait").is_none() {
        assert!(Instant::now() < exit_by, "the old main process still runs");
        thread::sleep(Duration::from_millis(50));
    }
}
