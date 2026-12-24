//! The main process logs the close of a worker's command channel once.
//!
//! A worker that ends its event loop closes its command channel, and the poll
//! of the main process can report that channel several times before the worker
//! has exited. Each report runs `Server::handle_worker_close`
//! (`crates/bin/src/command/server/workers.rs`) again, and each run used to log
//! `closing session of worker N` at `info`: one `sozu upgrade --worker` left
//! between 17 and 44 identical lines in a row, and up to 2 090 were seen under
//! systemd. The close still runs on every report; only the first is logged at
//! `info`. It is also the only one that shuts the channel down: each shutdown
//! made one more report
//! (`the_loop_sleeps_while_a_worker_that_closed_its_channel_exits`).
//!
//! Spawns the real `sozu` binary (`CARGO_BIN_EXE_sozu`) with two workers, no
//! listener and a `file://` log target, upgrades worker 0 and then its
//! replacement, waits for each old worker to be reaped, stops the main process
//! and counts the lines in the log file. The main process writes its log
//! through a buffer that it flushes as it exits, so the file is read only once
//! it has.
//!
//! `#[ignore]`d so a contributor's `cargo test` stays fast; CI runs it from its
//! process-level e2e step (`.github/workflows/ci.yml`). Run it by hand with:
//!
//! ```bash
//! cargo test -p sozu --test worker_close_log_e2e -- --ignored
//! ```
//!
//! TO SEE THIS RED: in `Server::handle_worker_close`, log
//! `closing session of worker N` at `info` on every call, as before. Each
//! upgraded worker then shows up more than once.
#![cfg(target_os = "linux")]

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};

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

/// Wait until two workers run, none of them in `retired`, and return them.
fn wait_for_two_workers(config_path: &Path, retired: &[u64]) -> Vec<(u64, u32)> {
    let ready_by = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(workers) = running_workers(config_path)
            && workers.len() == 2
            && workers.iter().all(|(id, _)| !retired.contains(id))
        {
            return workers;
        }
        assert!(
            Instant::now() < ready_by,
            "two workers never ran without {retired:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// Wait until the process `pid` is gone: it exited and the main process
/// reaped it.
fn wait_for_exit(pid: u32) {
    let gone_by = Instant::now() + Duration::from_secs(20);
    while Path::new(&format!("/proc/{pid}")).exists() {
        assert!(
            Instant::now() < gone_by,
            "worker process {pid} never exited"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// Stop the main process with `SIGTERM` and wait for it to exit, which
/// flushes its log.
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
    panic!("the main process did not stop on SIGTERM");
}

/// Start a main process with two workers that logs to `temp/sozu.log`.
fn start(temp: &Path) -> (Child, PathBuf, PathBuf) {
    let socket_path = temp.join("sozu.sock");
    let config_path = temp.join("config.toml");
    let log_path = temp.join("sozu.log");
    let config = format!(
        r#"
command_socket = "{socket}"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 2
worker_automatic_restart = false
log_level = "info"
log_target = "file://{log}"
max_connections = 100
activate_listeners = true
"#,
        socket = socket_path.display(),
        log = log_path.display(),
    );
    std::fs::write(&config_path, &config).expect("write config");
    let master = Command::new(env!("CARGO_BIN_EXE_sozu"))
        .env_remove("RUST_LOG")
        .args(["start", "-c", config_path.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sozu start");
    (master, config_path, log_path)
}

#[test]
#[ignore = "spawns the sozu binary and upgrades its workers"]
fn the_close_of_an_upgraded_worker_is_logged_once() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (master, config_path, log_path) = start(temp.path());

    let mut retired = Vec::new();
    let mut workers = wait_for_two_workers(&config_path, &retired);
    for _ in 0..2 {
        let (id, pid) = *workers.iter().min().expect("a worker");
        assert!(
            sozu(&config_path, &["upgrade", "--worker", &id.to_string()]).is_some(),
            "upgrade --worker {id}"
        );
        retired.push(id);
        workers = wait_for_two_workers(&config_path, &retired);
        wait_for_exit(pid);
    }
    stop(master);

    let log = std::fs::read_to_string(&log_path).expect("read the main process's log");
    for id in &retired {
        let line = format!("closing session of worker {id}");
        let count = log
            .lines()
            .filter(|logged| logged.ends_with(line.as_str()))
            .count();
        assert_eq!(count, 1, "`{line}` is logged {count} times, once expected");
    }
}
