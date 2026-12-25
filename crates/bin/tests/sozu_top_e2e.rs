//! Subprocess e2e tests for the `sozu top` TUI subcommand.
//!
//! These tests spawn the actual `sozu` binary (located via Cargo's
//! `CARGO_BIN_EXE_sozu` env var) and exercise the TUI's entry-point
//! behaviour — clap parsing, binary linkage, and (under `--ignored`) the
//! full transport-thread + render-loop lifecycle against a real Sōzu
//! master.
//!
//! The non-`#[ignore]`d tests run in CI and validate the bits that don't
//! depend on a running master: building the bin with `--features tui`,
//! invoking it without crashing, and producing the expected `--help`
//! shape. The full master-side e2e (`sozu_top_tick_once_against_real_master`)
//! is `#[ignore]`d so operators can run it manually with `cargo test
//! -p sozu --features tui --tests -- --ignored sozu_top` because it
//! spawns a daemonised master + writes to the filesystem.

#![cfg(feature = "tui")]

use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Path to the freshly-compiled `sozu` binary. Cargo populates this env
/// var for every integration test under `crates/bin/tests/` so the binary the
/// test exercises is always the one the rest of the suite just built.
fn sozu_bin() -> &'static str {
    env!("CARGO_BIN_EXE_sozu")
}

/// A main process with one worker, a command socket and no traffic, killed
/// when the test ends.
struct RunningMain {
    process: Child,
    config_path: PathBuf,
    _directory: tempfile::TempDir,
}

impl RunningMain {
    fn start() -> Self {
        let directory = tempfile::tempdir().expect("tempdir");
        let socket_path = directory.path().join("sozu.sock");
        let config_path = directory.path().join("config.toml");
        let config = format!(
            r#"
command_socket = "{socket}"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 1
worker_automatic_restart = false
log_level = "warn"
log_target = "stderr"
max_connections = 100
buffer_size = 16393
"#,
            socket = socket_path.display(),
        );
        std::fs::write(&config_path, config).expect("write config");

        let process = Command::new(sozu_bin())
            .args(["start", "-c", config_path.to_str().unwrap()])
            .spawn()
            .expect("spawn sozu start");
        let main = Self {
            process,
            config_path,
            _directory: directory,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !socket_path.exists() {
            assert!(Instant::now() < deadline, "no command socket after 10 s");
            std::thread::sleep(Duration::from_millis(50));
        }
        main
    }

    /// `sozu top` against this main process, its standard output captured.
    fn top(&self, args: &[&str]) -> Command {
        let mut command = Command::new(sozu_bin());
        command
            .args(["-c", self.config_path.to_str().unwrap(), "top"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

impl Drop for RunningMain {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Wait for `child` to end by itself, and fail after `limit`.
fn wait_at_most(child: &mut Child, limit: Duration) -> ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().expect("wait for sozu top") {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("sozu top was still there after {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Wait for `child`, and return how it ended with the processor time it took.
fn wait_with_cpu_time(child: Child) -> (ExitStatus, Duration) {
    let pid = libc::pid_t::try_from(child.id()).expect("a process id");
    let mut status = 0;
    // SAFETY: `rusage` holds only integers, for which zero is a valid value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `pid` is a child nobody has waited for yet, and both pointers are
    // to values that live until the call returns.
    let waited = unsafe { libc::wait4(pid, &mut status, 0, &mut usage) };
    assert_eq!(waited, pid, "{}", std::io::Error::last_os_error());
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    (
        ExitStatus::from_raw(status),
        time(usage.ru_utime) + time(usage.ru_stime),
    )
}

/// `sozu top --help` must parse cleanly and print every flag added by
/// week-1's clap surface. Regression guard against accidentally dropping
/// a flag from `crates/bin/src/cli.rs` or breaking the `#[cfg(feature = "tui")]`
/// gate on the `SubCmd::Top` variant.
#[test]
fn sozu_top_help_lists_every_flag() {
    let output = Command::new(sozu_bin())
        .args(["top", "--help"])
        .output()
        .expect("spawn sozu top --help");
    assert!(
        output.status.success(),
        "sozu top --help exited non-zero: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Flag set per `crates/bin/src/cli.rs::SubCmd::Top`. `--no-color` and
    // `--log-file` were dropped (commit ddce50e4) once they ceased to
    // influence behaviour; the help text mustn't regress that. If a flag
    // lands or leaves the surface, this list and the operator docs in
    // `doc/configure_cli.md` + `doc/sozu-top.md` move together.
    for flag in [
        "--refresh-ms",
        "--no-mouse",
        "--skin",
        "--detail",
        "--lease-ttl-seconds",
        "--snapshot",
        "--tick-once",
        "--glyphs",
    ] {
        assert!(
            stdout.contains(flag),
            "sozu top --help missing flag `{flag}`. output:\n{stdout}",
        );
    }
    // Flags that used to exist but were intentionally removed — assert
    // they stay gone so a future regression can't quietly resurface them.
    for removed in ["--no-color", "--log-file"] {
        assert!(
            !stdout.contains(removed),
            "sozu top --help unexpectedly carries removed flag `{removed}`. output:\n{stdout}",
        );
    }
}

/// `sozu --version` must report `+tui` when built with the feature, and
/// `-tui` otherwise. Build matrices that ship both variants rely on the
/// banner to tell them apart at deployment time. This test only runs
/// under `--features tui`, so it asserts the `+tui` side; the `-tui`
/// banner is covered by the default-feature snapshot of the version
/// string in CI's lean-build cell.
#[test]
fn sozu_version_reports_plus_tui() {
    let output = Command::new(sozu_bin())
        .arg("--version")
        .output()
        .expect("spawn sozu --version");
    assert!(output.status.success(), "sozu --version exited non-zero");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("+tui"),
        "sozu --version did not list +tui under --features tui. output:\n{stdout}",
    );
    assert!(
        !stdout.contains("-tui"),
        "sozu --version listed -tui under --features tui. output:\n{stdout}",
    );
}

/// `sozu top --tick-once` against a real master: spawns a daemonised
/// `sozu start`, waits for the command socket to appear, runs the TUI
/// for exactly one frame, and asserts a clean exit. `#[ignore]`d by
/// default because it writes to a temp dir, binds an ephemeral port,
/// and depends on graceful master shutdown (a hung master would block
/// CI). It needs no controlling terminal: `sozu top --snapshot` takes no
/// terminal control and renders fixed-size frames to stdout, so CI runs it
/// on the `msrv-full` cell. Run manually with:
///
/// ```bash
/// cargo test -p sozu --features tui --tests -- --ignored sozu_top
/// ```
#[test]
#[ignore = "manual: drives a real master process over a unix socket; run with --ignored (see module docs)"]
fn sozu_top_tick_once_against_real_master() {
    let temp = tempfile::tempdir().expect("tempdir");
    let socket_path = temp.path().join("sozu.sock");
    let config_path = temp.path().join("config.toml");

    // Minimum viable config: command socket only, no listeners, no
    // clusters, no saved state, one worker, automatic-restart disabled
    // (so the master exits cleanly when we send SIGTERM). `saved_state`
    // is left unset rather than empty: `saved_state = ""` is a path, not
    // an opt-out, and the master refuses to start when it cannot create it.
    let config = format!(
        r#"
command_socket = "{socket}"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 1
worker_automatic_restart = false
log_level = "warn"
log_target = "stderr"
max_connections = 100
buffer_size = 16393
"#,
        socket = socket_path.display(),
    );
    std::fs::write(&config_path, config).expect("write config");

    let mut master = Command::new(sozu_bin())
        .args(["start", "-c", config_path.to_str().unwrap()])
        .spawn()
        .expect("spawn sozu start");

    // Wait up to 10 s for the master to create the command socket.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket_path.exists() {
        if Instant::now() > deadline {
            let _ = master.kill();
            let _ = master.wait();
            panic!("sozu master never created {socket_path:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // Now exercise the TUI for a single tick. `--no-mouse` skips SGR
    // mouse capture (avoids stale escape sequences in the parent shell
    // if the test harness leaks them); `--snapshot 1` renders one
    // frame and exits.
    let mut top = Command::new(sozu_bin())
        .args([
            "-c",
            config_path.to_str().unwrap(),
            "top",
            "--snapshot",
            "1",
            "--no-mouse",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sozu top --snapshot 1");

    // The frame is the last thing `sozu top` writes: once it is out, the
    // render loop has returned and `run_top` is shutting down. Stdout
    // reaches EOF when the process exits, so the gap between the last
    // frame byte and EOF is the shutdown latency, independent of how long
    // startup and the first frame took on a loaded host.
    let mut stdout = top.stdout.take().expect("piped stdout");
    let mut chunk = [0u8; 8192];
    let mut last_frame_byte = None;
    loop {
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(_) => last_frame_byte = Some(Instant::now()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => panic!("read sozu top stdout: {e}"),
        }
    }
    let exited = Instant::now();
    let output = top.wait_with_output().expect("wait for sozu top");

    // Send SIGTERM to the master; SoftStop drains and exits. Give it 5 s.
    let _ = master.kill();
    let _ = master.wait();

    assert!(
        output.status.success(),
        "sozu top --snapshot 1 exited non-zero: stderr=\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // sozu#1829: exit used to join collectors sleeping out their polling
    // interval, up to the 30 s certs cadence. Once shutdown wakes them, the
    // longest wait left is the events thread's 1 s bounded read
    // (`EVENTS_READ_TIMEOUT` in `crates/bin/src/ctl/top/transport.rs`); the bound
    // is twice that.
    let last_frame_byte = last_frame_byte.expect("sozu top --snapshot 1 wrote no frame");
    let shutdown = exited.duration_since(last_frame_byte);
    eprintln!("sozu top exited {shutdown:.2?} after its last frame");
    assert!(
        shutdown < Duration::from_secs(2),
        "sozu top took {shutdown:.2?} to exit after its last frame: shutdown must \
         wake the polling collectors instead of waiting out their interval",
    );
}

/// On a proxy without traffic, `sozu top` waits for the next snapshot rather
/// than turn around it: three frames are two seconds of real time and little
/// processor time. A loop that does not wait spends most of these two seconds.
///
/// TO SEE THIS RED: move `next_frame` in `FrameClock::due`
/// (`crates/bin/src/ctl/top/render.rs`) only when a frame is drawn.
#[test]
#[ignore = "process-level: spawns a real main process and a worker; run from the dedicated CI step or with --ignored (see module docs)"]
fn sozu_top_sleeps_between_two_snapshots() {
    let main = RunningMain::start();
    let started = Instant::now();
    let mut top = main
        .top(&["--snapshot", "3"])
        .spawn()
        .expect("spawn sozu top --snapshot 3");
    let mut frames = Vec::new();
    let mut stdout = top.stdout.take().expect("piped stdout");
    stdout.read_to_end(&mut frames).expect("read the frames");
    let elapsed = started.elapsed();
    let (status, cpu) = wait_with_cpu_time(top);

    assert!(status.success(), "sozu top --snapshot 3 failed: {status}");
    assert!(!frames.is_empty(), "sozu top --snapshot 3 wrote no frame");
    eprintln!("sozu top took {cpu:.2?} of processor time in {elapsed:.2?}");
    assert!(
        cpu < elapsed / 4,
        "sozu top took {cpu:.2?} of processor time in {elapsed:.2?}: the render \
         loop must wait when it has nothing to draw",
    );
}

/// The frame of `--snapshot 1` shows metrics. It used to be drawn whether or not
/// the first poll had answered.
#[test]
#[ignore = "process-level: spawns a real main process and a worker; run from the dedicated CI step or with --ignored (see module docs)"]
fn sozu_top_draws_its_first_frame_with_metrics() {
    let main = RunningMain::start();
    let output = main
        .top(&["--snapshot", "1"])
        .output()
        .expect("spawn sozu top");
    let frame = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(frame.contains("sōzu top · live"), "{frame}");
    assert!(!frame.contains("no snapshot yet"), "{frame}");
}

/// `sozu top` leaves when it is asked to, also when the main process does not
/// answer: its collectors, which it waits for, used to poll for ever. Without
/// metrics to draw, `--snapshot` draws nothing and fails.
#[test]
#[ignore = "process-level: spawns a real main process and a worker; run from the dedicated CI step or with --ignored (see module docs)"]
fn sozu_top_leaves_a_main_process_that_does_not_answer() {
    let main = RunningMain::start();
    // The kernel still accepts the connections of a stopped process.
    let pid = libc::pid_t::try_from(main.process.id()).expect("a process id");
    // SAFETY: a plain signal to a child of this test, which `main` still owns.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);

    let mut top = main
        .top(&["--snapshot", "1", "--refresh-ms", "100"])
        .spawn()
        .expect("spawn sozu top");
    // The lease, the first metrics and the poll under way each time out
    // after 5 s.
    wait_at_most(&mut top, Duration::from_secs(40));

    let output = top.wait_with_output().expect("the output of sozu top");
    assert!(!output.status.success(), "{output:?}");
    let frame = String::from_utf8_lossy(&output.stdout);
    assert!(!frame.contains("sōzu top"), "{frame}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("no metrics from the main process within"),
        "{error}"
    );
}

/// A terminal of 80 columns and 24 lines: the end of the window, and the one of
/// the program in it. The standard library opens both, so that no child of a test
/// that runs at the same time inherits the first, which would keep the terminal.
fn terminal() -> (File, File) {
    let open = |path: &str| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)
            .unwrap_or_else(|error| panic!("{path}: {error}"))
    };
    let window = open("/dev/ptmx");
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let mut name = [0; 64];
    let fd = window.as_raw_fd();
    // SAFETY: `window` keeps `fd` open, and both pointers are to values that live
    // until the calls return, `name` with its length.
    let done = unsafe {
        libc::grantpt(fd) == 0
            && libc::unlockpt(fd) == 0
            && libc::ioctl(fd, libc::TIOCSWINSZ, &size) == 0
            && libc::ptsname_r(fd, name.as_mut_ptr(), name.len()) == 0
    };
    assert!(done, "{}", std::io::Error::last_os_error());
    // SAFETY: `ptsname_r` succeeded, so `name` ends with a nul.
    let name = unsafe { CStr::from_ptr(name.as_ptr()) };
    (window, open(name.to_str().expect("a path in ASCII")))
}

/// `sozu top` leaves when its terminal is closed, as when an SSH connection
/// drops. It read the end of the terminal in a loop instead: a processor core and
/// a lease on the metrics of the backends, until `kill -9`.
///
/// The terminal is not the controlling one of `sozu top`, so no signal helps.
///
/// TO SEE THIS RED: let `crossterm::event::poll` do the whole wait in
/// `wait_for_input` (`crates/bin/src/ctl/top/render.rs`), or drop the `terminal`
/// of `run` there when it is gone.
#[test]
#[ignore = "process-level: spawns a real main process and a worker; run from the dedicated CI step or with --ignored (see module docs)"]
fn sozu_top_leaves_a_terminal_that_is_closed() {
    let main = RunningMain::start();
    let (mut ours, theirs) = terminal();

    let mut top = main
        .top(&[])
        .stdin(theirs.try_clone().expect("a copy of the terminal"))
        .stdout(theirs.try_clone().expect("a copy of the terminal"))
        .stderr(theirs)
        .spawn()
        .expect("spawn sozu top");
    // It draws, so it is in its loop.
    let mut screen = Vec::new();
    let mut chunk = [0; 4096];
    while !String::from_utf8_lossy(&screen).contains("live") {
        let read = ours.read(&mut chunk).expect("read the screen of sozu top");
        screen.extend_from_slice(&chunk[..read]);
    }

    drop(ours);
    let status = wait_at_most(&mut top, Duration::from_secs(30));
    assert!(status.success(), "{status}");
}
