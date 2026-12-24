//! A standard output that fails must not stop the proxy.
//!
//! `println!` panics when its write fails, and the standard output of a
//! long-lived process can fail at any time: here it is a pipe whose reader
//! went away, as with `sozu | logger` or a supervisor's log pipeline once the
//! reader restarts. Three bare prints sat on paths a client reaches:
//!
//! - `ConnectionH1::handle_read` (`crates/lib/src/protocol/mux/h1.rs`), in its
//!   "Unexpected malformed request" branch, called `kawa::debug_kawa` for a
//!   request without a `Host`: an 18-byte request stopped the worker;
//! - `ConfigState::write_initial_state_to_file` (`crates/command/src/state.rs`)
//!   printed a progress line, so the main process panicked in turn while it
//!   respawned that worker;
//! - `Logger::init` (`crates/command/src/logging/logs.rs`) printed where the logs go,
//!   so a respawned worker could not start either.
//!
//! Spawns the real `sozu` binary (`CARGO_BIN_EXE_sozu`) with one worker and
//! its standard output on a pipe, closes the reading end, then sends the
//! request, and kills the worker to walk the respawn path.
//!
//! `#[ignore]`d so a contributor's `cargo test` stays fast; CI runs it from its
//! process-level e2e step (`.github/workflows/ci.yml`). Run it by hand with:
//!
//! ```bash
//! cargo test -p sozu --test broken_stdout_e2e -- --ignored
//! ```
#![cfg(target_os = "linux")]

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local_addr")
        .port()
}

/// Answer every request with an empty `200` and close the connection.
fn spawn_backend() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind backend");
    let port = listener.local_addr().expect("backend addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    port
}

/// Send `request` on its own connection and return everything that comes back
/// before the proxy closes, or before five seconds without a byte.
fn exchange(port: u16, request: &[u8]) -> Vec<u8> {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return Vec::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    if stream.write_all(request).is_err() {
        return Vec::new();
    }
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    response
}

/// An ordinary request; `true` on a `200` from the backend.
fn get(port: u16) -> bool {
    exchange(
        port,
        b"GET / HTTP/1.1\r\nHost: stdout.test\r\nConnection: close\r\n\r\n",
    )
    .starts_with(b"HTTP/1.1 200")
}

/// Pids of the workers the main process reports as running, from `sozu --json
/// status`. Empty when it does not answer.
fn running_workers(config_path: &Path) -> Vec<u32> {
    let Ok(output) = Command::new(env!("CARGO_BIN_EXE_sozu"))
        .args(["-c", config_path.to_str().unwrap(), "--json", "status"])
        .output()
    else {
        return Vec::new();
    };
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

/// Poll `condition` every 100 ms until it holds or `deadline` passes.
fn wait_until(deadline: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + deadline;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() > end {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Stops the main process when the test leaves, whichever way it leaves.
struct Proxy(Child);

impl Proxy {
    /// `SIGTERM`, then the exit status, or `None` after twenty seconds.
    fn stop(&mut self) -> Option<std::process::ExitStatus> {
        let _ = kill(Pid::from_raw(self.0.id() as i32), Signal::SIGTERM);
        let mut status = None;
        wait_until(Duration::from_secs(20), || {
            status = self.0.try_wait().ok().flatten();
            status.is_some()
        });
        status
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) && self.stop().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

const WITHOUT_HOST: &[u8] = b"GET / HTTP/1.1\r\n\r\n";

/// TO SEE THIS RED: put `kawa::debug_kawa(kawa)` back in the "Unexpected
/// malformed request" branch of `ConnectionH1::handle_read`, and the request gets
/// no answer because the worker is gone. Or put the `println!` back in
/// `ConfigState::write_initial_state_to_file` or in `Logger::init`, and no
/// worker comes back after the kill.
#[test]
#[ignore = "process-level: spawns a real master and worker and binds ephemeral ports; run from the dedicated CI step or with --ignored (see module docs)"]
fn a_broken_standard_output_stops_neither_a_worker_nor_its_respawn() {
    let temp = tempfile::tempdir().expect("tempdir");
    let socket_path = temp.path().join("sozu.sock");
    let config_path = temp.path().join("config.toml");
    let backend_port = spawn_backend();
    let front_port = free_port();

    let config = format!(
        r#"
command_socket = "{socket}"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 1
worker_automatic_restart = true
handle_process_affinity = false
log_level = "info"
log_target = "stdout"
max_connections = 100
activate_listeners = true

[[listeners]]
protocol = "http"
address = "127.0.0.1:{front_port}"

[clusters.stdout]
protocol = "http"
frontends = [ {{ address = "127.0.0.1:{front_port}", hostname = "stdout.test" }} ]
backends = [ {{ address = "127.0.0.1:{backend_port}", backend_id = "stdout-backend" }} ]
"#,
        socket = socket_path.display(),
    );
    std::fs::write(&config_path, &config).expect("write config");

    let mut main = Command::new(env!("CARGO_BIN_EXE_sozu"))
        .env_remove("RUST_LOG")
        .args(["start", "-c", config_path.to_str().unwrap()])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn sozu start");
    // The reading end of the pipe the main process and its workers write
    // their standard output to. Nothing reads it: what a start logs fits in
    // the pipe's buffer many times over.
    let stdout_reader = main.stdout.take().expect("the piped standard output");
    let mut proxy = Proxy(main);

    assert!(
        wait_until(Duration::from_secs(20), || get(front_port)),
        "the proxy never answered on 127.0.0.1:{front_port}"
    );
    let mut workers = Vec::new();
    assert!(
        wait_until(Duration::from_secs(10), || {
            workers = running_workers(&config_path);
            workers.len() == 1
        }),
        "expected one running worker, found {workers:?}"
    );
    let first_worker = workers[0];

    // The reader goes away: from here every write to the standard output of
    // the main process and of its workers fails with `EPIPE`.
    drop(stdout_reader);

    let answer = exchange(front_port, WITHOUT_HOST);
    assert!(
        answer.starts_with(b"HTTP/1.1 400"),
        "a request without a Host must be answered 400, got {:?}",
        String::from_utf8_lossy(&answer)
    );
    assert_eq!(
        running_workers(&config_path),
        [first_worker],
        "the worker that answered must still be running"
    );
    assert!(get(front_port), "an ordinary request must still be served");

    // The respawn path: the main process serializes its state for the new
    // worker, and the new worker sets its logger up, both on the broken pipe.
    kill(Pid::from_raw(first_worker as i32), Signal::SIGKILL).expect("SIGKILL the worker");
    assert!(
        wait_until(Duration::from_secs(30), || {
            workers = running_workers(&config_path);
            workers.len() == 1 && workers[0] != first_worker && get(front_port)
        }),
        "the main process must respawn a worker that serves, found {workers:?}"
    );
    let answer = exchange(front_port, WITHOUT_HOST);
    assert!(
        answer.starts_with(b"HTTP/1.1 400"),
        "the respawned worker must answer 400 too, got {:?}",
        String::from_utf8_lossy(&answer)
    );
    assert!(get(front_port), "the respawned worker must keep serving");

    let status = proxy
        .stop()
        .expect("the main process did not exit within 20 s of SIGTERM");
    assert!(
        status.success(),
        "the main process must stop cleanly, got {status:?}"
    );
}
