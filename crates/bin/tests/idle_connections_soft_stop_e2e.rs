//! What a soft stop does to the idle HTTP/1.1 connections, with the real `sozu` binary.
//!
//! A worker that stops leaves them open for the `drain_timeout_seconds` of their
//! listener, five seconds when it is not set, and answers the request that comes
//! meanwhile with `Connection: close` (`SoftStopDrain::for_http1`,
//! `crates/proto/src/lib.rs`). The clients of an upgrade lose no request then. The price is
//! that a stop with idle connections lasts that long, once, however many workers and
//! connections there are.
//!
//! The lower bounds hold by construction: a worker counts from the soft stop, which it
//! gets after the command that orders it has started. The upper bounds tell one drain
//! from none, or from two.
//!
//! `#[ignore]`d so a contributor's `cargo test` stays fast; CI runs it from its
//! process-level e2e step (`.github/workflows/ci.yml`). Run it by hand with:
//!
//! ```bash
//! cargo test -p sozu --test idle_connections_soft_stop_e2e -- --ignored
//! ```
#![cfg(target_os = "linux")]

use std::{
    fmt::Write as _,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use sozu_lib::testing::provide_port;

/// What an idle connection has when its listener does not set `drain_timeout_seconds`.
const GRACE: Duration = Duration::from_secs(5);
/// The buffer pool of a worker. An HTTP/1.1 connection takes two.
const BUFFERS: usize = 100;
/// How long a client waits for an answer, on a loaded host too.
const PATIENCE: Duration = Duration::from_secs(30);

/// Answer every request with an empty `200`, on connections that stay open.
fn spawn_backend() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind backend");
    let port = listener.local_addr().expect("backend addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            thread::spawn(move || {
                while read_head(&mut stream).is_some() {
                    let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                    if stream.write_all(answer).is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

/// The next message of a peer that sends no body, or nothing if it closes before the end.
fn read_head(stream: &mut impl Read) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    String::from_utf8(head).ok()
}

/// A main process, killed with its workers at the end of the test.
struct Sozu {
    main: Child,
    config: PathBuf,
    pid_file: PathBuf,
    http: u16,
    https: u16,
    _directory: tempfile::TempDir,
}

impl Sozu {
    /// Start it with `workers`, and wait until it serves. `listeners` more TCP listeners
    /// are there for their number alone.
    fn start(workers: usize, listeners: usize) -> Self {
        let directory = tempfile::tempdir().expect("tempdir");
        let config = directory.path().join("config.toml");
        let pid_file = directory.path().join("sozu.pid");
        let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lib/assets");
        let (http, https, backend) = (provide_port(), provide_port(), spawn_backend());
        let mut text = format!(
            r#"
command_socket = "{socket}"
pid_file_path = "{pid_file}"
command_buffer_size = 16384
max_command_buffer_size = 163840
worker_count = {workers}
worker_automatic_restart = true
handle_process_affinity = false
log_level = "warn"
log_target = "stderr"
max_connections = 500
max_buffers = {BUFFERS}
activate_listeners = true

[[listeners]]
protocol = "http"
address = "127.0.0.1:{http}"

[[listeners]]
protocol = "https"
address = "127.0.0.1:{https}"

[clusters.idle]
protocol = "http"
frontends = [
  {{ address = "127.0.0.1:{http}", hostname = "localhost" }},
  {{ address = "127.0.0.1:{https}", hostname = "localhost", certificate = "{certificate}", key = "{key}" }},
]
backends = [ {{ address = "127.0.0.1:{backend}", backend_id = "idle-backend" }} ]
"#,
            socket = directory.path().join("sozu.sock").display(),
            pid_file = pid_file.display(),
            certificate = assets.join("local-certificate.pem").display(),
            key = assets.join("local-key.pem").display(),
        );
        for _ in 0..listeners {
            let port = provide_port();
            writeln!(
                text,
                "\n[[listeners]]\nprotocol = \"tcp\"\naddress = \"127.0.0.1:{port}\""
            )
            .expect("write to a string");
        }
        std::fs::write(&config, text).expect("write config");
        let main = Command::new(env!("CARGO_BIN_EXE_sozu"))
            .args(["start", "-c"])
            .arg(&config)
            .spawn()
            .expect("spawn sozu start");
        let sozu = Self {
            main,
            config,
            pid_file,
            http,
            https,
            _directory: directory,
        };
        let ready_by = Instant::now() + PATIENCE;
        while !(serves(tcp(sozu.http)) && serves(tls(sozu.https))) || sozu.workers().len() < workers
        {
            assert!(Instant::now() < ready_by, "the proxy never served");
            thread::sleep(Duration::from_millis(100));
        }
        sozu
    }

    fn command(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_sozu"))
            .arg("-c")
            .arg(&self.config)
            .args(["-t", "60000"])
            .args(args)
            .output()
            .expect("run sozu")
    }

    /// The process ids of the running workers.
    fn workers(&self) -> Vec<i32> {
        let output = self.command(&["--json", "status"]);
        let Ok(status) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
            return Vec::new();
        };
        status["WORKERS"]["vec"]
            .as_array()
            .into_iter()
            .flatten()
            // `RunState::Running` is 0 on the wire
            .filter(|worker| worker["run_state"].as_i64() == Some(0))
            .filter_map(|worker| worker["pid"].as_i64())
            .map(|pid| i32::try_from(pid).expect("a process id"))
            .collect()
    }

    /// Run `args`, a command that stops the proxy, and tell how long it took until the
    /// main process was gone.
    fn stop(&mut self, args: &[&str]) -> Duration {
        let started = Instant::now();
        let output = self.command(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        while self.main.try_wait().expect("wait for the main").is_none() {
            assert!(started.elapsed() < PATIENCE, "the main never exited");
            thread::sleep(Duration::from_millis(20));
        }
        started.elapsed()
    }
}

impl Drop for Sozu {
    fn drop(&mut self) {
        // Nothing to stop once the main process has exited and removed its pid file.
        let ended = matches!(self.main.try_wait(), Ok(Some(_)));
        let pid = std::fs::read_to_string(&self.pid_file)
            .ok()
            .and_then(|pid| pid.trim().parse::<i32>().ok());
        // The main process of an upgrade is another one.
        if ended && pid == i32::try_from(self.main.id()).ok() {
            return;
        }
        if pid.is_some() {
            self.command(&["shutdown", "--hard"]);
        }
        let _ = self.main.kill();
        let _ = self.main.wait();
    }
}

fn tcp(port: u16) -> Option<TcpStream> {
    let stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(PATIENCE)).ok()?;
    stream.set_nodelay(true).ok()?;
    Some(stream)
}

fn tls(port: u16) -> Option<StreamOwned<ClientConnection, TcpStream>> {
    let provider = Arc::new(sozu_lib::crypto::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("the provider supports the default versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let name = ServerName::try_from("localhost").expect("a valid name");
    let connection = ClientConnection::new(Arc::new(config), name).expect("a TLS client");
    Some(StreamOwned::new(connection, tcp(port)?))
}

/// The certificate of the tests is signed by itself.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _certificate: &CertificateDer<'_>,
        _signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _certificate: &CertificateDer<'_>,
        _signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Send one request and read its answer.
fn ask(stream: &mut (impl Read + Write)) -> Option<String> {
    let request = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
    stream.write_all(request).ok()?;
    stream.flush().ok()?;
    read_head(stream)
}

fn serves(stream: Option<impl Read + Write>) -> bool {
    let answer = stream.and_then(|mut stream| ask(&mut stream));
    answer.is_some_and(|answer| answer.starts_with("HTTP/1.1 200 "))
}

/// Connections that were served a request, and have no other.
fn idle_connections(sozu: &Sozu, count: usize) -> Vec<TcpStream> {
    (0..count)
        .map(|_| {
            let mut stream = tcp(sozu.http).expect("the proxy accepts");
            let answer = ask(&mut stream).expect("the proxy answers");
            assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
            stream
        })
        .collect()
}

/// What the clients of a load saw.
#[derive(Default)]
struct Load {
    served: AtomicUsize,
    /// Answers that said that the connection closes.
    announced: AtomicUsize,
    /// Requests without an answer.
    cut: AtomicUsize,
    over: AtomicBool,
}

impl Load {
    /// One client: a request, then a pause that is far shorter than the time an idle
    /// connection has. It never looks whether its connection was closed before it sends,
    /// and opens another one when an answer says so.
    fn client<S: Read + Write>(&self, connect: impl Fn() -> Option<S>) {
        let mut stream = None;
        while !self.over.load(Ordering::Relaxed) {
            let answer = stream
                .take()
                .or_else(&connect)
                .and_then(|mut stream| ask(&mut stream).map(|answer| (stream, answer)));
            match answer {
                Some((kept, answer)) => {
                    self.served.fetch_add(1, Ordering::Relaxed);
                    if answer.contains("\r\nConnection: close\r\n") {
                        self.announced.fetch_add(1, Ordering::Relaxed);
                    } else {
                        stream = Some(kept);
                    }
                }
                None => {
                    self.cut.fetch_add(1, Ordering::Relaxed);
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Clients that send their requests faster than the time an idle connection has lose
/// none of them in `sozu upgrade`, over HTTP or over HTTPS.
///
/// TO SEE THIS RED: set `DEFAULT_IDLE_DRAIN_TIMEOUT` (`crates/command/src/config.rs`) to
/// 0. Every client that waits between two requests loses the next one.
#[test]
#[ignore = "process-level: spawns a real master and workers, upgrades them and binds ephemeral ports; run from the dedicated CI step or with --ignored (see module docs)"]
fn an_upgrade_under_load_cuts_no_request() {
    let sozu = Sozu::start(2, 0);
    let [http, https] = [(); 2].map(|()| Arc::new(Load::default()));
    let mut clients = Vec::new();
    for _ in 0..12 {
        let (load, port) = (http.clone(), sozu.http);
        clients.push(thread::spawn(move || load.client(|| tcp(port))));
        let (load, port) = (https.clone(), sozu.https);
        clients.push(thread::spawn(move || load.client(|| tls(port))));
    }
    thread::sleep(Duration::from_secs(1));
    let output = sozu.command(&["upgrade"]);
    thread::sleep(Duration::from_secs(1));
    for load in [&http, &https] {
        load.over.store(true, Ordering::Relaxed);
    }
    for client in clients {
        client.join().expect("a client must not panic");
    }
    assert!(output.status.success(), "{output:?}");
    for (name, load) in [("HTTP", http), ("HTTPS", https)] {
        let [served, announced, cut] =
            [&load.served, &load.announced, &load.cut].map(|count| count.load(Ordering::Relaxed));
        println!("{name}: {served} served, {announced} announced the close, {cut} cut");
        assert_eq!(cut, 0, "{name}: of {served} served");
        assert!(announced > 0, "{name}: the old workers served nobody");
    }
}

/// The idle connections of all the workers have the same time: the stop takes it once.
///
/// TO SEE THIS RED: set `DEFAULT_IDLE_DRAIN_TIMEOUT` (`crates/command/src/config.rs`) to
/// 0, and the stop does not wait.
#[test]
#[ignore = "process-level: spawns a real master and workers and binds ephemeral ports; run from the dedicated CI step or with --ignored (see module docs)"]
fn a_shutdown_waits_once_for_the_idle_connections_of_all_workers() {
    let mut sozu = Sozu::start(3, 0);
    let _clients = idle_connections(&sozu, 30);
    let elapsed = sozu.stop(&["shutdown"]);
    println!("stopped in {elapsed:?}");
    assert!(
        elapsed >= GRACE,
        "an idle connection was closed: {elapsed:?}"
    );
    assert!(
        elapsed < 2 * GRACE,
        "the workers waited in turn: {elapsed:?}"
    );
}

/// The idle connections hold every buffer of the worker, and other clients are in their TLS
/// handshake, which takes none. The worker is told to stop, then the handshakes end
/// together. The worker closes all the idle connections, as soon as the first of these
/// clients lacks a buffer, and serves them all.
///
/// TO SEE THIS RED: in `Admission::may_lack_buffers`
/// (`crates/proto/src/admission/mod.rs`), answer `false` during a stop. None of them has an
/// answer, and the idle connections stay.
#[test]
#[ignore = "process-level: spawns a real master and worker and binds ephemeral ports; run from the dedicated CI step or with --ignored (see module docs)"]
fn idle_connections_give_their_buffers_to_the_handshakes_that_end_during_a_stop() {
    let mut sozu = Sozu::start(1, 0);
    let mut opening: Vec<_> = (0..10)
        .map(|_| {
            let mut client = tls(sozu.https).expect("the proxy accepts");
            let StreamOwned { conn, sock } = &mut client;
            // All of it but what the client says last.
            conn.write_tls(sock).expect("a ClientHello");
            while conn.wants_read() && !conn.wants_write() {
                conn.read_tls(sock).expect("the proxy answers");
                conn.process_new_packets().expect("a handshake");
            }
            client
        })
        .collect();
    let mut idle = idle_connections(&sozu, BUFFERS / 2);

    let elapsed = thread::scope(|scope| {
        let stop = scope.spawn(|| sozu.stop(&["shutdown"]));
        thread::sleep(Duration::from_millis(300));
        // At once: the first bytes of each end its handshake and hold its request.
        let request = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
        for client in &mut opening {
            client.write_all(request).expect("the proxy reads");
        }
        for client in &mut opening {
            let answer = read_head(client).expect("an answer");
            assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        }
        stop.join().expect("the proxy stops")
    });
    for client in &mut idle {
        let told = client.read(&mut [0]);
        assert!(matches!(told, Ok(0)), "an idle connection stays: {told:?}");
    }
    assert!(elapsed < GRACE, "{elapsed:?}");
}

/// A hard stop waits for no connection, and a soft one does not wait without any.
///
/// TO SEE THIS RED: have the `SubCmd::Shutdown` arm of `CommandManager::handle_command`
/// (`crates/bin/src/ctl/mod.rs`) call `soft_stop` whatever `hard` is.
#[test]
#[ignore = "process-level: spawns a real master and workers and binds ephemeral ports; run from the dedicated CI step or with --ignored (see module docs)"]
fn a_stop_with_nothing_to_wait_for_is_immediate() {
    for (args, idle) in [(&["shutdown", "--hard"][..], 10), (&["shutdown"], 0)] {
        let mut sozu = Sozu::start(2, 0);
        let clients = idle_connections(&sozu, idle);
        let elapsed = sozu.stop(args);
        println!("{args:?} with {idle} connections: {elapsed:?}");
        assert!(elapsed < GRACE, "{args:?}: {elapsed:?}");
        drop(clients);
    }
}

/// A worker that dies is replaced as fast with idle connections: it stops without being
/// asked, and nothing of it is left to wait for.
#[test]
#[ignore = "process-level: spawns a real master and worker, kills it and binds ephemeral ports; run from the dedicated CI step or with --ignored (see module docs)"]
fn a_dead_worker_is_replaced_without_a_wait() {
    let sozu = Sozu::start(1, 0);
    let clients = idle_connections(&sozu, 10);
    let [worker] = sozu.workers()[..] else {
        panic!("one worker runs");
    };
    let killed = Instant::now();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(worker),
        nix::sys::signal::Signal::SIGKILL,
    )
    .expect("the worker is a process of this test");
    while !serves(tcp(sozu.http)) {
        assert!(killed.elapsed() < PATIENCE, "no worker took over");
        thread::sleep(Duration::from_millis(20));
    }
    let elapsed = killed.elapsed();
    println!("replaced in {elapsed:?}");
    assert!(elapsed < GRACE, "{elapsed:?}");
    drop(clients);
}

/// A worker that hands its listeners over in several batches has the time of its idle
/// connections, and one `worker_timeout` more, to stop: a listener that a patch gives 12
/// seconds does not make its upgrade a failure, with a `worker_timeout` of 10 seconds.
///
/// TO SEE THIS RED: in `UpgradeWorkerTask::stop_old_activate_new`
/// (`crates/bin/src/command/upgrade.rs`), give `Timeout::Default` to an
/// `already_activated` replacement.
#[test]
#[ignore = "process-level: spawns a real master and worker, upgrades it and binds ephemeral ports; run from the dedicated CI step or with --ignored (see module docs)"]
fn an_upgrade_in_batches_ends_with_idle_connections() {
    const DRAIN: Duration = Duration::from_secs(12);

    let sozu = Sozu::start(1, 205);
    let address = format!("127.0.0.1:{}", sozu.http);
    let patch = ["listener", "http", "update", "--address", &address];
    let seconds = DRAIN.as_secs().to_string();
    let output = sozu.command(&[&patch[..], &["--drain-timeout-seconds", &seconds]].concat());
    assert!(output.status.success(), "{output:?}");
    let clients = idle_connections(&sozu, 10);
    let started = Instant::now();
    let output = sozu.command(&["upgrade", "--worker", "0"]);
    let elapsed = started.elapsed();
    println!("upgraded in {elapsed:?}");
    assert!(output.status.success(), "{output:?}");
    assert!(
        elapsed >= DRAIN,
        "an idle connection was closed: {elapsed:?}"
    );
    assert!(serves(tcp(sozu.http)), "the new worker serves");
    drop(clients);
}
