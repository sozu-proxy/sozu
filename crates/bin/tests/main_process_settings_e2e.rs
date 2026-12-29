//! Settings that only the main process reads, seen from outside: what `sozu
//! start` does with the keys of its configuration file, before and after a
//! worker dies.
//!
//! Each test spawns the real `sozu` binary (`CARGO_BIN_EXE_sozu`) with one
//! worker, one HTTP listener on a free port and one cluster with an answering
//! backend, all from the configuration file.
//!
//! `#[ignore]`d so a contributor's `cargo test` stays fast; CI runs them from its
//! process-level e2e step (`.github/workflows/ci.yml`). Run them by hand with:
//!
//! ```bash
//! cargo test -p sozu --test main_process_settings_e2e -- --ignored
//! ```
#![cfg(target_os = "linux")]

use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};

/// The host of the only frontend of the configuration, and the path of the
/// requests these tests send.
const HOST: &str = "settings.test";
const PATH: &str = "/of-the-test";
/// The only cluster of the configuration.
const CLUSTER: &str = "configured";

fn wait_until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(value) = probe() {
            return value;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("no {what} after 20 seconds");
}

/// An address that no other test of this file got. The port is free again as soon as it
/// is known, so the system can give it twice. Two Sōzu would then share it, since their
/// listeners set `SO_REUSEPORT`, and each would answer some requests of the other.
fn free_address() -> SocketAddr {
    static GIVEN: Mutex<Vec<SocketAddr>> = Mutex::new(Vec::new());
    let mut given = GIVEN.lock().expect("the addresses already given");
    loop {
        let address = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .and_then(|listener| listener.local_addr())
            .expect("a free port");
        if !given.contains(&address) {
            given.push(address);
            return address;
        }
    }
}

/// A backend that answers every request with its name.
struct HttpBackend {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl HttpBackend {
    fn start(name: &'static str) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind a backend");
        listener.set_nonblocking(true).expect("nonblocking");
        let address = listener.local_addr().expect("the address of the backend");
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => answer(stream, name),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        Self { address, stop }
    }
}

impl Drop for HttpBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn answer(mut stream: TcpStream, name: &str) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut request = Vec::new();
    let mut chunk = [0; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{name}",
        name.len()
    );
}

/// A running main process with the files it works on, stopped when dropped.
struct Sozu {
    process: Child,
    listener: SocketAddr,
    config: PathBuf,
    output: PathBuf,
    _backend: HttpBackend,
    _directory: tempfile::TempDir,
}

impl Sozu {
    /// Start Sōzu with `keys` at the root of its configuration file, and wait for
    /// its worker to answer a request. `{directory}` in a key is a directory of
    /// this test.
    fn start(keys: &str) -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        let backend = HttpBackend::start("configured backend");
        let listener = free_address();
        let config = directory.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                r#"
command_socket = "{directory}/sozu.sock"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = 1
worker_automatic_restart = true
log_level = "info"
max_connections = 100
activate_listeners = true
{keys}

[[listeners]]
protocol = "http"
address = "{listener}"

[clusters.{CLUSTER}]
protocol = "http"
frontends = [{{ address = "{listener}", hostname = "{HOST}" }}]
backends = [{{ address = "{backend}" }}]
"#,
                directory = directory.path().display(),
                keys = keys.replace("{directory}", &directory.path().display().to_string()),
                backend = backend.address,
            ),
        )
        .expect("write the configuration");
        let output = directory.path().join("output");
        let sozu = Self {
            process: Self::spawn(&config, &output),
            listener,
            config,
            output,
            _backend: backend,
            _directory: directory,
        };
        sozu.request();
        sozu
    }

    /// `sozu start`, its standard output in the file `output`.
    fn spawn(config: &Path, output: &Path) -> Child {
        let output = File::options()
            .create(true)
            .append(true)
            .open(output)
            .expect("the output file");
        Command::new(env!("CARGO_BIN_EXE_sozu"))
            .env_remove("RUST_LOG")
            .args(["start", "-c", config.to_str().unwrap()])
            .stdout(output)
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sozu start")
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_sozu"))
            .args(["-c", self.config.to_str().unwrap()])
            .args(args)
            .output()
            .expect("run the command line")
    }

    /// The standard output of a command that must succeed.
    fn cli_ok(&self, args: &[&str]) -> String {
        let output = self.cli(args);
        assert!(output.status.success(), "sozu {args:?}: {output:?}");
        String::from_utf8(output.stdout).expect("a readable answer")
    }

    /// Wait for a `200` to one request, and return its body.
    fn request(&self) -> String {
        wait_until("answer to a request", || {
            let mut stream = TcpStream::connect(self.listener).ok()?;
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("a read timeout");
            write!(
                stream,
                "GET {PATH} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n"
            )
            .ok()?;
            let mut response = String::new();
            stream.read_to_string(&mut response).ok()?;
            let (head, body) = response.split_once("\r\n\r\n")?;
            head.starts_with("HTTP/1.1 200")
                .then(|| body.trim().to_owned())
        })
    }

    /// Identifier and pid of the only running worker.
    fn worker(&self) -> (u64, i32) {
        wait_until("running worker", || {
            let output = self.cli(&["status", "--json"]);
            let status: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
            let mut running = status["WORKERS"]["vec"]
                .as_array()?
                .iter()
                .filter(|worker| worker["run_state"].as_u64() == Some(0));
            let worker = running.next()?;
            assert!(running.next().is_none(), "one worker: {status}");
            Some((
                worker["id"].as_u64()?,
                i32::try_from(worker["pid"].as_i64()?).ok()?,
            ))
        })
    }

    /// Kill the worker, and wait for the one that takes its place to answer.
    fn replace_worker(&self) {
        let (dead, pid) = self.worker();
        kill(Pid::from_raw(pid), Signal::SIGKILL).expect("kill the worker");
        wait_until("replacement of the worker", || {
            (self.worker().0 != dead).then_some(())
        });
        self.request();
    }

    /// Wait for the end of a process that was told to stop.
    fn wait_for_exit(&mut self) {
        let process = &mut self.process;
        wait_until("end of the main process", || {
            process.try_wait().expect("wait for the main process")
        });
    }
}

impl Drop for Sozu {
    fn drop(&mut self) {
        let _ = kill(Pid::from_raw(self.process.id() as i32), Signal::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if matches!(self.process.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// The access log line of the first request, as the worker wrote it.
fn access_log_line(sozu: &Sozu) -> String {
    wait_until("access log line", || {
        std::fs::read_to_string(&sozu.output)
            .ok()?
            .lines()
            .find(|line| line.contains(PATH) && line.contains("200"))
            .map(ToOwned::to_owned)
    })
}

/// `access_logs_colored` decides alone for the access logs of the workers.
///
/// TO SEE THIS RED: in `begin_worker_process` (`crates/bin/src/worker.rs`), pass
/// `Some(worker_config.log_colored)` to `setup_logging` for the access logs.
#[test]
#[ignore = "spawns the sozu binary with a worker"]
fn the_access_logs_have_a_colour_setting_of_their_own() {
    for (log_colored, access_logs_colored, expected) in [
        (true, Some(false), false),
        (false, Some(true), true),
        (true, None, true),
        (false, None, false),
    ] {
        let mut keys = format!(
            "log_target = \"stdout\"\naccess_logs_target = \"stdout\"\nlog_colored = {log_colored}\n"
        );
        if let Some(colored) = access_logs_colored {
            keys.push_str(&format!("access_logs_colored = {colored}\n"));
        }
        let sozu = Sozu::start(&keys);
        let line = access_log_line(&sozu);
        assert_eq!(
            line.contains("\x1b["),
            expected,
            "log_colored = {log_colored}, access_logs_colored = {access_logs_colored:?}: {line:?}"
        );
    }
}

/// Whether a worker keeps metrics of the configured cluster in memory.
fn cluster_in_metrics(sozu: &Sozu) -> bool {
    let answer = sozu.cli_ok(&["metrics", "get", "--json"]);
    // The metrics of the proxy itself are there in every case.
    assert!(answer.contains("http.requests"), "{answer}");
    answer.contains(CLUSTER)
}

/// `disable_cluster_metrics` holds for every worker of the main process, the
/// replacement of a dead one included.
///
/// TO SEE THIS RED: remove the reading of `disable_cluster_metrics` from
/// `begin_worker_process` (`crates/bin/src/worker.rs`).
#[test]
#[ignore = "spawns the sozu binary with a worker, which it kills"]
fn a_replaced_worker_keeps_cluster_metrics_off() {
    for (key, expected) in [
        ("disable_cluster_metrics = true", false),
        ("disable_cluster_metrics = false", true),
        ("", true),
    ] {
        let sozu = Sozu::start(key);
        assert_eq!(cluster_in_metrics(&sozu), expected, "first worker, {key:?}");
        sozu.replace_worker();
        assert_eq!(
            cluster_in_metrics(&sozu),
            expected,
            "second worker, {key:?}"
        );
    }
}

/// A backend added with `sozu backend add` takes the same share of the traffic as
/// one of the configuration file, or the share its `--weight` gives.
///
/// TO SEE THIS RED: send `LoadBalancingParams::default()`, of weight 0, in
/// `backend_order` (`crates/bin/src/ctl/request_builder.rs`). Every backend of
/// weight 0 counts as 1 against the 100 of the configuration file, so the added
/// one receives none of the twenty requests.
#[test]
#[ignore = "spawns the sozu binary with a worker"]
fn a_backend_added_by_the_command_line_shares_the_traffic_with_those_of_the_file() {
    let sozu = Sozu::start("");
    let added = HttpBackend::start("added backend");
    let address = added.address.to_string();
    let mut add = vec!["backend", "add", "--id", CLUSTER, "--backend-id", "added"];
    add.extend(["--address", &address]);

    for (weight, share) in [(None, 10), (Some("25"), 4)] {
        if let Some(weight) = weight {
            add.extend(["--weight", weight]);
        }
        sozu.cli_ok(&add);
        let served = (0..20)
            .filter(|_| sozu.request() == "added backend")
            .count();
        assert_eq!(served, share, "of 20 requests, --weight {weight:?}");
    }
}

/// `sozu frontend http replace` moves the route of the configuration file to another
/// cluster when the command names the one that holds it, and a worker started later
/// routes the same way.
///
/// TO SEE THIS RED: in `Server::handle_client_request`
/// (`crates/bin/src/command/requests.rs`), refuse `ReplaceHttpFrontend` as `LaunchWorker`.
#[test]
#[ignore = "spawns the sozu binary with a worker"]
fn a_frontend_replaced_by_the_command_line_moves_its_route() {
    let sozu = Sozu::start("");
    let new = HttpBackend::start("new backend");
    sozu.add_cluster("new");
    let address = new.address.to_string();
    let add = ["backend", "add", "--id", "new", "--backend-id", "new-0"];
    sozu.cli_ok(&[&add[..], &["--address", &address]].concat());

    let listener = sozu.listener.to_string();
    let replace = ["frontend", "http", "replace", "--address", &listener];
    let replace = [&replace[..], &["--hostname", HOST]].concat();
    let refused = sozu.cli(&[&replace[..], &["id", "new"]].concat());
    assert!(!refused.status.success(), "another cluster holds the route");
    assert_eq!(sozu.request(), "configured backend");

    sozu.cli_ok(&[&replace[..], &["--current-cluster", CLUSTER, "id", "new"]].concat());
    assert_eq!(sozu.request(), "new backend");
    sozu.replace_worker();
    assert_eq!(sozu.request(), "new backend");
}

/// A statsd collector: the lines it received, in order.
struct Collector {
    socket: UdpSocket,
    lines: Vec<String>,
}

impl Collector {
    fn new() -> Self {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind a collector");
        socket.set_nonblocking(true).expect("nonblocking");
        Self {
            socket,
            lines: Vec::new(),
        }
    }

    /// The `[metrics]` section that sends to this collector.
    fn section(&self) -> String {
        let address = self.socket.local_addr().expect("the collector's address");
        format!("[metrics]\naddress = \"{address}\"\n")
    }

    /// The last value received for `key`, statsd type included.
    fn last(&mut self, key: &str) -> Option<&str> {
        let mut datagram = [0; 65_536];
        while let Ok(length) = self.socket.recv(&mut datagram) {
            let text = String::from_utf8_lossy(&datagram[..length]);
            self.lines.extend(text.lines().map(ToOwned::to_owned));
        }
        self.lines
            .iter()
            .rev()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
    }

    /// Wait for `key` to be received with `value`.
    fn wait_for(&mut self, key: &str, value: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.last(key) != Some(value) {
            assert!(
                Instant::now() < deadline,
                "`{key}:{value}` never came, the collector received {:#?}",
                self.lines
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The main process sends its counters and gauges to the collector as they change, and
/// each process sends the last values of its own when it stops.
///
/// TO SEE THIS RED: remove the call to `send_and_flush` from `CommandHub::turn`
/// (`crates/bin/src/command/server.rs`) for the first two waits, and the one to
/// `send_and_flush_last` from `Server::shut_down_sessions` (`crates/lib/src/server.rs`)
/// for the wait on `server.live`.
#[test]
#[ignore = "spawns the sozu binary with a worker"]
fn the_statsd_collector_receives_the_metrics_of_the_main_process_and_the_last_ones() {
    let mut collector = Collector::new();
    let mut sozu = Sozu::start(&collector.section());

    collector.wait_for("sozu.MAIN.configuration.clusters", "1|g");
    sozu.cli_ok(&[
        "cluster",
        "add",
        "--id",
        "added",
        "--load-balancing-policy",
        "round_robin",
    ]);
    collector.wait_for("sozu.MAIN.config.cluster_added", "1|c");
    collector.wait_for("sozu.MAIN.configuration.clusters", "2|g");

    // The worker writes this gauge once per second at most, and stops in between.
    let (id, _) = sozu.worker();
    let live = format!("sozu.WRK-{id:02}.server.live");
    sozu.cli_ok(&["shutdown"]);
    sozu.wait_for_exit();
    assert_eq!(collector.last(&live), Some("0|g"), "{live}");
}

/// `sozu events` in the background, with the lines it printed so far.
struct Events {
    process: Child,
    output: PathBuf,
}

impl Events {
    fn subscribe(sozu: &Sozu) -> Self {
        let output = sozu.config.with_file_name("events");
        let events = Self {
            process: Command::new(env!("CARGO_BIN_EXE_sozu"))
                .args(["-c", sozu.config.to_str().unwrap(), "events"])
                .stdout(File::create(&output).expect("the file of the events"))
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sozu events"),
            output,
        };
        // The subscription is itself an event, and the first one of the stream.
        events.wait_for("events subscribed");
        events
    }

    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.output)
            .expect("read the events")
            .lines()
            .map(ToOwned::to_owned)
            .collect()
    }

    fn wait_for(&self, text: &str) {
        wait_until(text, || {
            self.lines()
                .iter()
                .any(|line| line.contains(text))
                .then_some(())
        });
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// `sozu events` tells of a worker that dies and of the one that replaces it, and
/// says nothing of a worker that `sozu upgrade --worker` replaces.
///
/// TO SEE THIS RED: remove either call to `push_worker_event`
/// (`crates/bin/src/command/server/workers.rs`) for the first half; forget
/// `stop_requested` in `Server::scatter_on_matching`
/// (`crates/bin/src/command/server.rs`) for the second.
#[test]
#[ignore = "spawns the sozu binary with a worker, which it kills and upgrades"]
fn the_events_tell_of_a_dead_worker_and_of_its_replacement() {
    let sozu = Sozu::start("");
    let events = Events::subscribe(&sozu);

    let (dead, _) = sozu.worker();
    sozu.replace_worker();
    let (relaunched, _) = sozu.worker();
    events.wait_for(&format!("worker={relaunched}"));

    sozu.cli_ok(&["upgrade", "--worker", &relaunched.to_string()]);
    wait_until("end of the upgraded worker", || {
        (sozu.worker().0 != relaunched).then_some(())
    });
    // An event that must come after all those of the upgrade.
    sozu.cli_ok(&["cluster", "remove", "--id", CLUSTER]);
    events.wait_for("cluster removed");

    let of_workers: Vec<String> = events
        .lines()
        .into_iter()
        .filter(|line| line.contains("worker="))
        .collect();
    assert_eq!(of_workers.len(), 2, "{of_workers:?}");
    assert!(
        of_workers[0].contains("worker killed")
            && of_workers[0].ends_with(&format!("worker={dead}")),
        "{of_workers:?}"
    );
    assert!(
        of_workers[1].contains("worker relaunched")
            && of_workers[1].ends_with(&format!("worker={relaunched}")),
        "{of_workers:?}"
    );
}

impl Sozu {
    /// The main process dies with its worker, and another one starts on the same
    /// files.
    fn crash_and_start(&mut self) {
        let (_, worker) = self.worker();
        self.process.kill().expect("kill the main process");
        self.process.wait().expect("the main process is over");
        // The worker may have left already, at the end of its command socket.
        let _ = kill(Pid::from_raw(worker), Signal::SIGKILL);
        self.process = Self::spawn(&self.config, &self.output);
        self.request();
    }

    fn add_cluster(&self, id: &str) {
        let add = ["cluster", "add", "--id", id];
        self.cli_ok(&[&add[..], &["--load-balancing-policy", "round_robin"]].concat());
    }
}

/// `automatic_state_save` keeps what a client changed: after the death of the main
/// process once the file has it, and after a stop that follows the change at once.
///
/// TO SEE THIS RED: remove the call of `save_state_when_due` from
/// `CommandHub::turn` (`crates/bin/src/command/server.rs`) for the death, and the one
/// of `save_state_before_exit` for the stop.
#[test]
#[ignore = "spawns the sozu binary with a worker, and kills both"]
fn what_a_client_changed_is_there_at_the_next_start() {
    let mut sozu =
        Sozu::start("saved_state = \"{directory}/state.json\"\nautomatic_state_save = true\n");
    let file = sozu.config.with_file_name("state.json");
    let holds = |id: &str| {
        let state = std::fs::read_to_string(&file).expect("the state file");
        state.contains(&format!("\"{id}\""))
    };
    assert!(!holds(CLUSTER), "no client changed anything yet");

    sozu.add_cluster("added");
    wait_until("saved cluster", || holds("added").then_some(()));
    assert!(holds(CLUSTER), "the whole state is there");
    sozu.crash_and_start();
    let clusters = sozu.cli_ok(&["cluster", "list"]);
    assert!(clusters.contains("added"), "{clusters}");

    sozu.cli_ok(&["cluster", "remove", "--id", "added"]);
    sozu.add_cluster("last");
    sozu.cli_ok(&["shutdown"]);
    sozu.wait_for_exit();
    assert!(holds("last") && !holds("added"));
    let log = std::fs::read_to_string(&sozu.output).expect("the log");
    let mut lines = log.lines();
    let line = lines.find(|line| line.contains("commands to file"));
    assert_eq!(line, None, "each save writes a line");
}

/// `sozu connection-limit show` and its twin for the subnets tell the limit that
/// each worker applies: the one of the configuration file, then the last one that
/// `set` gave.
///
/// TO SEE THIS RED: in `WorkerTask::on_finish`
/// (`crates/bin/src/command/requests.rs`), answer `finish_ok` whatever the
/// workers said. Measured: `No content` in place of the worker and its limit.
#[test]
#[ignore = "spawns the sozu binary with a worker"]
fn the_connection_limits_of_each_worker_are_shown() {
    let sozu = Sozu::start(
        r#"
max_connections_per_ip = 7
max_connections_per_subnet = 70
subnet_ipv4_prefix = 20
subnet_ipv6_prefix = 56
"#,
    );
    let shown = |command: &str| {
        let answer = sozu.cli_ok(&[command, "show"]);
        let (_, limits) = answer
            .split_once("to all workers\n")
            .expect("the line of a success, then the limits");
        limits.to_owned()
    };

    for (set, limit, subnet_limit) in [(false, "7", "70"), (true, "12", "120")] {
        if set {
            sozu.cli_ok(&["connection-limit", "set", limit]);
            sozu.cli_ok(&["subnet-connection-limit", "set", subnet_limit]);
        }
        assert_eq!(
            shown("connection-limit"),
            format!("Worker 0\nMax connections per (cluster, source-IP): {limit}\n")
        );
        assert_eq!(
            shown("subnet-connection-limit"),
            format!(
                "Worker 0\nMax connections per (cluster, source-subnet): {subnet_limit}\n\
                 Subnet prefixes: IPv4 /20, IPv6 /56\n"
            )
        );
    }
}
