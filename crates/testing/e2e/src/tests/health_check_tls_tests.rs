//! End-to-end tests for the health checks that probe inside TLS, modes `HTTPS` and
//! `TLS`.
//!
//! The backends are real servers of `rustls` that keep every byte they were sent, what
//! the ClientHello asked for, and what they decrypted. On the same port they answer
//! cleartext requests too, as Sōzu sends the traffic of an HTTP cluster.
//!
//! - The status decides over HTTP/1.1 and HTTP/2, for HTTP and TCP clusters, on the data
//!   port and on a probe port. The request, with its credentials, is nowhere in cleartext.
//! - A backend that does not prove who it is, by name or by address, fails the probe and
//!   reads nothing of the request.
//! - A handshake that stalls, breaks or ends early fails one probe, and the traffic of
//!   the cluster goes on.
//!
//! The certificates are described in `crates/testing/e2e/assets/health_tls/README.md`. The
//! verdicts are read from the `health_check.*` counters of the worker, as in
//! `crates/testing/e2e/src/tests/health_check_mode_tests.rs`.

use std::{
    io::{Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    os::fd::AsRawFd,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rustls::{
    HandshakeKind, RootCertStore, ServerConfig, ServerConnection,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::Acceptor,
};
use sozu_command_lib::proto::command::{
    AddBackend, BackendTlsConfig, BackendTlsVerification, HealthCheckAlpn, HealthCheckConfig,
    HealthCheckMethod, HealthCheckMode, ResponseStatus, SetHealthCheck, WorkerResponse,
    request::RequestType,
};
use sozu_lib::{crypto::default_provider, protocol::mux::hpack::Decoder};

use crate::{
    port_registry::bind_std_listener,
    sozu::worker::Worker,
    tests::{
        h2_security_session::set_linger_zero,
        health_check_mode_tests::{
            PROBE_AUTHORIZATION, VERDICT_BUDGET, add_backend, fast_health_check,
            query_health_counters, request_through, response_without_body, set_health_check,
            set_health_check_with_headers, stop, wait_for_health_counters,
        },
        setup_async_test,
        tcp_tests::setup_tcp_test,
        tests::create_local_address,
    },
};

macro_rules! asset {
    ($name:literal) => {
        include_str!(concat!("../../assets/health_tls/", $name, ".pem"))
    };
}

const NAME: &str = "app.internal";
const APP: &str = asset!("app");

/// How a backend treats a connection that begins a handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Manner {
    Serves,
    /// One byte in each segment.
    Trickles,
    /// It reads the ClientHello, and says nothing.
    Stalls,
    /// It leaves in the middle of its first flight.
    Truncates,
    /// It resets the connection instead of its first flight.
    Resets,
    /// It leaves once the handshake is over, without a word (`close_notify`).
    Leaves,
    /// It knows nothing of TLS.
    Cleartext,
}

/// What a backend saw of one connection that began a handshake.
#[derive(Clone, Debug, Default)]
struct Seen {
    /// Every byte that the probe sent.
    raw: Vec<u8>,
    name: Option<String>,
    offered: Vec<Vec<u8>>,
    /// The handshake went to its end, from scratch.
    is_complete: bool,
    is_whole: bool,
    /// What it decrypted.
    request: Vec<u8>,
}

struct Shared {
    config: Arc<ServerConfig>,
    manner: Manner,
    status: AtomicU16,
    seen: Mutex<Vec<Seen>>,
    stops: AtomicBool,
}

struct TlsBackend {
    shared: Arc<Shared>,
    address: SocketAddr,
    server: Option<JoinHandle<()>>,
}

impl TlsBackend {
    fn new(certificate: &str, manner: Manner) -> Self {
        Self::at(create_local_address(), certificate, manner)
    }

    fn at(address: SocketAddr, certificate: &str, manner: Manner) -> Self {
        let chain = vec![CertificateDer::from_pem_slice(certificate.as_bytes()).expect("PEM")];
        let key = PrivateKeyDer::from_pem_slice(asset!("key").as_bytes()).expect("a key");
        let mut config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .expect("the versions of the provider")
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .expect("a server");
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let shared = Arc::new(Shared {
            config: Arc::new(config),
            manner,
            status: AtomicU16::new(200),
            seen: Mutex::default(),
            stops: AtomicBool::new(false),
        });
        let listener = bind_std_listener(address, "a TLS backend");
        listener.set_nonblocking(true).expect("nonblocking");
        let server = thread::spawn({
            let shared = Arc::clone(&shared);
            move || accept(listener, &shared)
        });
        TlsBackend {
            shared,
            address,
            server: Some(server),
        }
    }

    fn answer(&self, status: u16) {
        self.shared.status.store(status, Ordering::SeqCst);
    }

    fn seen(&self) -> Vec<Seen> {
        self.shared.seen.lock().expect("what it saw").to_owned()
    }

    /// What it saw, once `count` connections ended. The worker counts a probe before the
    /// backend notices that it is over.
    fn seen_at_least(&self, count: usize) -> Vec<Seen> {
        let deadline = Instant::now() + VERDICT_BUDGET;
        while Instant::now() < deadline {
            let seen = self.seen();
            if seen.len() >= count {
                return seen;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("fewer than {count} probes reached {}", self.address);
    }

    /// The first connection that ended.
    fn first_seen(&self) -> Seen {
        self.seen_at_least(1).remove(0)
    }
}

impl Drop for TlsBackend {
    fn drop(&mut self) {
        self.shared.stops.store(true, Ordering::SeqCst);
        if let Some(server) = self.server.take()
            && server.join().is_err()
            && !thread::panicking()
        {
            panic!("a backend panicked");
        }
    }
}

fn accept(listener: TcpListener, shared: &Arc<Shared>) {
    let mut connections = Vec::new();
    while !shared.stops.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let shared = Arc::clone(shared);
                connections.push(thread::spawn(move || meet(stream, &shared)));
            }
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
    for connection in connections {
        connection.join().expect("a connection");
    }
}

/// Read once. `None` at the end of the connection, or when the backend stops.
fn read(stream: &mut TcpStream, shared: &Shared) -> Option<Vec<u8>> {
    let mut bytes = [0; 4096];
    while !shared.stops.load(Ordering::SeqCst) {
        match stream.read(&mut bytes) {
            Ok(0) => return None,
            Ok(size) => return Some(bytes[..size].to_vec()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return None,
        }
    }
    None
}

fn meet(mut stream: TcpStream, shared: &Shared) {
    const HANDSHAKE: u8 = 0x16;
    stream.set_nonblocking(false).expect("blocking");
    stream.set_nodelay(true).expect("nodelay");
    let timeout = Some(Duration::from_millis(100));
    stream.set_read_timeout(timeout).expect("a timeout");
    let Some(first) = read(&mut stream, shared) else {
        return;
    };
    if first[0] != HANDSHAKE || shared.manner == Manner::Cleartext {
        let status = if first[0] == HANDSHAKE { 400 } else { 200 };
        let answer = format!("HTTP/1.1 {status} Status\r\nContent-Length: 4\r\n\r\npong");
        let _ = stream.write_all(answer.as_bytes());
        while read(&mut stream, shared).is_some() {}
        return;
    }
    let mut seen = Seen::default();
    shake(&mut stream, shared, first, &mut seen);
    shared.seen.lock().expect("what it saw").push(seen);
}

/// Speak TLS on a connection whose `first` bytes are those of a ClientHello.
fn shake(stream: &mut TcpStream, shared: &Shared, first: Vec<u8>, seen: &mut Seen) {
    let mut acceptor = Acceptor::default();
    let mut bytes = first;
    let accepted = loop {
        seen.raw.extend(&bytes);
        acceptor.read_tls(&mut &bytes[..]).expect("a slice");
        match acceptor.accept() {
            Ok(Some(accepted)) => break accepted,
            Ok(None) => {}
            Err(_) => panic!("a probe sends a good ClientHello"),
        }
        match read(stream, shared) {
            Some(more) => bytes = more,
            None => return,
        }
    };
    let hello = accepted.client_hello();
    seen.name = hello.server_name().map(ToOwned::to_owned);
    seen.offered = hello
        .alpn()
        .into_iter()
        .flatten()
        .map(<[u8]>::to_vec)
        .collect();

    if shared.manner == Manner::Stalls {
        while let Some(more) = read(stream, shared) {
            seen.raw.extend(more);
        }
        return;
    }
    if shared.manner == Manner::Resets {
        set_linger_zero(stream.as_raw_fd());
        return;
    }
    let mut session = match accepted.into_connection(Arc::clone(&shared.config)) {
        Ok(session) => session,
        Err(_) => panic!("the protocols of a probe are among those of the backend"),
    };
    let mut is_answered = false;
    loop {
        // A probe of the handshake alone is gone before the tickets that end it here.
        seen.is_complete = !session.is_handshaking();
        // With OpenSSL before 3.5, a server of `rustls` asks for another key share.
        seen.is_whole = matches!(
            session.handshake_kind(),
            Some(HandshakeKind::Full | HandshakeKind::FullWithHelloRetryRequest)
        );
        if !say(stream, shared, &mut session) {
            return;
        }
        if seen.is_complete && shared.manner == Manner::Leaves {
            return;
        }
        if !is_answered && is_request(&seen.request) {
            is_answered = true;
            let status = shared.status.load(Ordering::SeqCst).to_string();
            let answer = response_without_body(seen.request.starts_with(b"PRI "), &status);
            session.writer().write_all(&answer).expect("room");
            continue;
        }
        let Some(more) = read(stream, shared) else {
            return;
        };
        seen.raw.extend(&more);
        let mut more = &more[..];
        while !more.is_empty() {
            session.read_tls(&mut more).expect("a slice");
            // A probe that gives up says so.
            if session.process_new_packets().is_err() {
                return;
            }
        }
        let _ = session.reader().read_to_end(&mut seen.request);
    }
}

/// Send what a session has to say. `false` when the backend leaves there.
fn say(stream: &mut TcpStream, shared: &Shared, session: &mut ServerConnection) -> bool {
    let mut flight = Vec::new();
    while session.wants_write() {
        session.write_tls(&mut flight).expect("a vector");
    }
    if shared.manner == Manner::Truncates && !flight.is_empty() {
        let _ = stream.write_all(&flight[..20]);
        let _ = stream.shutdown(Shutdown::Both);
        return false;
    }
    let size = match shared.manner {
        Manner::Trickles => 1,
        _ => flight.len().max(1),
    };
    // The probe may have left already.
    flight
        .chunks(size)
        .all(|piece| stream.write_all(piece).is_ok())
}

fn is_request(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"PRI ") {
        return bytes.ends_with(b"\r\n\r\n");
    }
    // The preface, an empty SETTINGS frame, then HEADERS.
    let frame = bytes.get(24 + 9..).unwrap_or_default();
    let Some([high, middle, low, kind, ..]) = frame.first_chunk::<9>() else {
        return false;
    };
    assert_eq!(*kind, 1, "HEADERS follows SETTINGS");
    frame.len() >= 9 + u32::from_be_bytes([0, *high, *middle, *low]) as usize
}

/// The fields of a request, with the names of HTTP/2, in order.
fn fields(request: &[u8]) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    if request.starts_with(b"PRI ") {
        let block = &request[24 + 9 + 9..];
        let decoded = Decoder::new().decode_with_cb(block, |name, value| {
            let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).expect("UTF-8");
            fields.push((text(&name), text(&value)));
        });
        decoded.expect("a block");
        return fields;
    }
    let text = String::from_utf8(request.to_vec()).expect("UTF-8");
    let mut lines = text.lines();
    let mut line = lines.next().expect("a request line").split(' ');
    for name in [":method", ":path"] {
        let value = line.next().expect("a part of the line");
        fields.push((name.to_owned(), value.to_owned()));
    }
    for (name, value) in lines.filter_map(|line| line.split_once(": ")) {
        let name = match name {
            "Host" => ":authority".to_owned(),
            name => name.to_lowercase(),
        };
        fields.push((name, value.to_owned()));
    }
    fields
}

fn field<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let found = fields.iter().find(|(one, _)| one == name);
    found.map(|(_, value)| value.as_str())
}

fn contains(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|part| part == text.as_bytes())
}

/// Cycles of one second, a verdict on the first result, and the authority of the fixtures.
fn check(mode: HealthCheckMode, name: Option<&str>) -> HealthCheckConfig {
    HealthCheckConfig {
        tls: Some(BackendTlsConfig {
            server_name: name.map(ToOwned::to_owned),
            verification: Some(BackendTlsVerification::CaCertificates as i32),
            ca_certificates: vec![asset!("ca").to_owned()],
        }),
        ..fast_health_check(mode)
    }
}

fn without_verification(mode: HealthCheckMode) -> HealthCheckConfig {
    HealthCheckConfig {
        tls: Some(BackendTlsConfig {
            server_name: Some(NAME.to_owned()),
            verification: Some(BackendTlsVerification::None as i32),
            ca_certificates: Vec::new(),
        }),
        ..fast_health_check(mode)
    }
}

/// A worker with `cluster_0`, which has no backend.
fn worker(name: &str, is_tcp: bool) -> (Worker, SocketAddr) {
    if is_tcp {
        let (worker, _, front) = setup_tcp_test(name, 0);
        return (worker, front);
    }
    let front = create_local_address();
    let (config, listeners, state) = Worker::empty_config();
    let (worker, _) = setup_async_test(name, config, listeners, state, front, 0, false);
    (worker, front)
}

fn assert_ok(response: WorkerResponse) {
    assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
}

/// Whether the first probe of `backend` passes, and what the backend saw of it.
fn first_verdict(name: &str, config: HealthCheckConfig, backend: &TlsBackend) -> (bool, Seen) {
    let (mut worker, _) = worker(name, false);
    add_backend(&mut worker, "cluster_0-tls", backend.address);
    assert_ok(set_health_check(&mut worker, config));
    let [success, failure, ..] =
        wait_for_health_counters(&mut worker, |[success, failure, ..]| success + failure > 0);
    assert!(success + failure > 0, "a probe ends within its timeout");
    assert!(
        success == 0 || failure == 0,
        "every probe ends the same way"
    );
    let seen = backend.first_seen();
    stop(worker);
    (success > 0, seen)
}

// ---------------------------------------------------------------------------
// HTTPS mode
// ---------------------------------------------------------------------------

/// A 200, a 503 and a 200 mark the backend up, down and up. Each request came inside TLS,
/// for the name of the check, in the version that was agreed on.
fn the_status_decides(name: &str, is_tcp: bool, http2: bool, method: Option<HealthCheckMethod>) {
    let (mut worker, front) = worker(name, is_tcp);
    let backend = TlsBackend::new(APP, Manner::Serves);
    // An HTTP cluster has its probe port apart: its traffic goes to another server.
    let traffic = TlsBackend::new(APP, Manner::Cleartext);
    let (data, port) = match is_tcp {
        true => (backend.address, None),
        false => (traffic.address, Some(u32::from(backend.address.port()))),
    };
    add_backend(&mut worker, "cluster_0-tls", data);
    let alpn = if http2 {
        HealthCheckAlpn::H2
    } else {
        HealthCheckAlpn::Http11
    };
    let config = HealthCheckConfig {
        port,
        alpn: Some(alpn as i32),
        method: method.map(Into::into),
        ..check(HealthCheckMode::Https, Some(NAME))
    };
    let headers = [("Authorization", PROBE_AUTHORIZATION)];
    assert_ok(set_health_check_with_headers(&mut worker, config, &headers));

    let counters = wait_for_health_counters(&mut worker, |[success, ..]| success > 0);
    assert_eq!(counters[1..], [0, 0, 0], "a 200 passes");
    backend.answer(503);
    let counters = wait_for_health_counters(&mut worker, |[_, _, down, _]| down > 0);
    assert_eq!(counters[2..], [1, 0], "a 503 marks the backend down");
    backend.answer(200);
    let counters = wait_for_health_counters(&mut worker, |[_, _, _, up]| up > 0);
    assert_eq!(counters[2..], [1, 1], "a 200 marks it up again");
    assert!(request_through(front).is_some_and(|response| response.contains("pong")));

    let authority = format!("{NAME}:{}", backend.address.port());
    let method = method.unwrap_or(HealthCheckMethod::Get).as_str_name();
    let method = method.rsplit('_').next().expect("GET or HEAD");
    let seen = backend.seen_at_least(3);
    assert!(seen.len() >= 3, "each verdict had its probe");
    for probe in seen {
        assert_eq!(probe.name.as_deref(), Some(NAME));
        let protocol: &[u8] = if http2 { b"h2" } else { b"http/1.1" };
        assert_eq!(probe.offered, [protocol]);
        assert_eq!(probe.request.starts_with(b"PRI "), http2);
        let fields = fields(&probe.request);
        assert_eq!(field(&fields, ":method"), Some(method));
        assert_eq!(field(&fields, ":path"), Some("/livez"));
        assert_eq!(field(&fields, ":authority"), Some(authority.as_str()));
        if http2 {
            assert_eq!(field(&fields, ":scheme"), Some("https"));
        }
        assert_eq!(field(&fields, "authorization"), Some(PROBE_AUTHORIZATION));
        for secret in [PROBE_AUTHORIZATION, "/livez"] {
            assert!(!contains(&probe.raw, secret), "{secret} left in cleartext");
        }
    }
    stop(worker);
}

#[test]
fn test_health_check_https_status_decides_http_cluster_h1() {
    the_status_decides("HC-HTTPS-H1", false, false, None);
}

#[test]
fn test_health_check_https_status_decides_http_cluster_h2_head() {
    the_status_decides(
        "HC-HTTPS-H2-HEAD",
        false,
        true,
        Some(HealthCheckMethod::Head),
    );
}

#[test]
fn test_health_check_https_status_decides_tcp_cluster_h1_head() {
    the_status_decides(
        "HC-HTTPS-TCP-H1",
        true,
        false,
        Some(HealthCheckMethod::Head),
    );
}

#[test]
fn test_health_check_https_status_decides_tcp_cluster_h2() {
    the_status_decides("HC-HTTPS-TCP-H2", true, true, None);
}

/// Without `alpn`, the probe speaks what the backends of the cluster do.
#[test]
fn test_health_check_https_follows_the_http2_of_the_cluster() {
    for http2 in [false, true] {
        let (mut worker, _) = worker("HC-HTTPS-ALPN", false);
        let mut cluster = Worker::default_cluster("cluster_0");
        cluster.http2 = Some(http2);
        worker.send_proxy_request_type(RequestType::AddCluster(cluster));
        worker.read_to_last();
        let backend = TlsBackend::new(APP, Manner::Serves);
        add_backend(&mut worker, "cluster_0-tls", backend.address);
        let config = check(HealthCheckMode::Https, Some(NAME));
        assert_ok(set_health_check(&mut worker, config));
        let counters = wait_for_health_counters(&mut worker, |[success, ..]| success > 0);
        assert_eq!(counters[1..], [0, 0, 0]);
        let seen = backend.first_seen();
        assert_eq!(seen.request.starts_with(b"PRI "), http2);
        stop(worker);
    }
}

// ---------------------------------------------------------------------------
// Who the backend is
// ---------------------------------------------------------------------------

/// A backend proves the name of the check, or the address it is probed at. One that does
/// not fails the probe, and learns nothing of the request.
#[test]
fn test_health_check_tls_verifies_who_the_backend_is() {
    let named = || check(HealthCheckMode::Https, Some(NAME));
    let by_address = || check(HealthCheckMode::Https, None);
    for (what, certificate, config, passes) in [
        ("its name", APP, named(), true),
        ("another name", asset!("other-name"), named(), false),
        ("an unknown authority", asset!("stranger"), named(), false),
        ("an old certificate", asset!("expired"), named(), false),
        (
            "its address, for a name",
            asset!("address-1"),
            named(),
            false,
        ),
        ("its address", asset!("address-1"), by_address(), true),
        ("another address", asset!("address-2"), by_address(), false),
        (
            "its address as a DNS name",
            asset!("address-as-dns"),
            by_address(),
            false,
        ),
        (
            "its address as a common name",
            asset!("address-as-cn"),
            by_address(),
            false,
        ),
        ("a name, for an address", APP, by_address(), false),
        (
            "whatever",
            asset!("stranger"),
            without_verification(HealthCheckMode::Https),
            true,
        ),
    ] {
        let name = config
            .tls
            .as_ref()
            .and_then(|tls| tls.server_name.to_owned());
        let backend = TlsBackend::new(certificate, Manner::Serves);
        let (passed, seen) = first_verdict("HC-TLS-IDENTITY", config, &backend);
        assert_eq!(passed, passes, "{what}");
        assert_eq!(seen.name, name, "an address is no server name: {what}");
        assert_eq!(seen.request.is_empty(), !passes, "{what}");
        assert!(!contains(&seen.raw, "/livez"), "{what}");
    }
}

/// A check without authorities of its own trusts the ones of the system. A system that
/// has none sends no probe, and says nothing of the backend.
///
/// TO SEE THIS RED: build with `RootCertStore::empty()` in `HealthChecker::update_tls`,
/// or with a `NoVerification` for `SystemRoots` in `TlsClient::build`.
#[test]
fn test_health_check_tls_trusts_the_roots_of_the_system() {
    let system = |authority: Option<&str>| {
        let mut roots = RootCertStore::empty();
        if let Some(pem) = authority {
            let certificate = CertificateDer::from_pem_slice(pem.as_bytes()).expect("PEM");
            roots.add(certificate).expect("a trust anchor");
        }
        Arc::new(roots)
    };
    let config = HealthCheckConfig {
        tls: Some(BackendTlsConfig {
            server_name: Some(NAME.to_owned()),
            verification: Some(BackendTlsVerification::SystemRoots as i32),
            ca_certificates: Vec::new(),
        }),
        ..fast_health_check(HealthCheckMode::Https)
    };
    for (what, authority, verdict) in [
        ("its authority", Some(asset!("ca")), Some(true)),
        ("another authority", Some(asset!("other-ca")), Some(false)),
        ("nobody", None, None),
    ] {
        let (server_config, listeners, state) = Worker::empty_config();
        let mut worker = Worker::start_new_worker_trusting(
            "HC-TLS-SYSTEM",
            server_config,
            &listeners,
            state,
            system(authority),
        );
        let cluster = Worker::default_cluster("cluster_0");
        worker.send_proxy_request_type(RequestType::AddCluster(cluster));
        worker.read_to_last();
        let backend = TlsBackend::new(APP, Manner::Serves);
        add_backend(&mut worker, "cluster_0-tls", backend.address);
        assert_ok(set_health_check(&mut worker, config.to_owned()));

        let mut skipped = 0;
        let [success, failure, down, _] = wait_for_health_counters(&mut worker, |counters| {
            counters[0] + counters[1] > 0 || {
                skipped += 1;
                // Three cycles of a second.
                verdict.is_none() && skipped > 15
            }
        });
        let ended = (success + failure > 0).then_some(failure == 0);
        assert_eq!(ended, verdict, "the system trusts {what}");
        assert_eq!(down > 0, verdict == Some(false), "the system trusts {what}");
        let seen = backend.seen_at_least(usize::from(verdict.is_some()));
        assert_eq!(seen.is_empty(), verdict.is_none(), "{what}");
        stop(worker);
    }
}

/// Two backends of one cluster prove an address each, on a probe port they share.
#[test]
fn test_health_check_tls_verifies_each_backend_by_its_own_address() {
    for (certificates, passes) in [
        ([asset!("address-1"), asset!("address-2")], true),
        ([asset!("address-2"), asset!("address-1")], false),
    ] {
        let (mut worker, _) = worker("HC-TLS-ADDRESSES", false);
        let first = create_local_address();
        let second = SocketAddr::from(([127, 0, 0, 2], first.port()));
        let backends = [
            TlsBackend::at(first, certificates[0], Manner::Serves),
            TlsBackend::at(second, certificates[1], Manner::Serves),
        ];
        for (index, backend) in backends.iter().enumerate() {
            // Nobody listens on the data port.
            let data = SocketAddr::new(backend.address.ip(), 1);
            add_backend(&mut worker, &format!("cluster_0-{index}"), data);
        }
        let config = HealthCheckConfig {
            port: Some(first.port().into()),
            ..check(HealthCheckMode::Https, None)
        };
        assert_ok(set_health_check(&mut worker, config));
        let [success, failure, ..] = wait_for_health_counters(&mut worker, |counters| {
            counters[0] + counters[1] >= 2 && backends.iter().all(|one| !one.seen().is_empty())
        });
        assert_eq!((success >= 2, failure >= 2), (passes, !passes));
        for backend in &backends {
            let seen = backend.first_seen();
            let host = field(&fields_of(&seen), ":authority").map(ToOwned::to_owned);
            let expected = passes.then(|| backend.address.to_string());
            assert_eq!(host, expected, "each is asked as the address it proves");
        }
        stop(worker);
    }
}

/// [`fields`] of a probe, none when it asked for nothing.
fn fields_of(seen: &Seen) -> Vec<(String, String)> {
    match seen.request.is_empty() {
        true => Vec::new(),
        false => fields(&seen.request),
    }
}

/// The kernel dials the IPv4 host of an IPv4-mapped address: its certificate names that.
#[test]
fn test_health_check_tls_verifies_an_ipv4_mapped_address_as_ipv4() {
    let backend = TlsBackend::new(asset!("address-1"), Manner::Serves);
    let (mut worker, _) = worker("HC-TLS-MAPPED", false);
    let mapped = format!("[::ffff:127.0.0.1]:{}", backend.address.port());
    let mapped = mapped.parse().expect("an address");
    add_backend(&mut worker, "cluster_0-tls", mapped);
    assert_ok(set_health_check(
        &mut worker,
        check(HealthCheckMode::Tls, None),
    ));
    let counters =
        wait_for_health_counters(&mut worker, |[success, failure, ..]| success + failure > 0);
    assert!(counters[0] > 0 && counters[1] == 0, "{counters:?}");
    stop(worker);
}

/// Nothing is remembered from one probe to the next, though the backend offers to resume:
/// each verifies the certificate again.
#[test]
fn test_health_check_tls_never_resumes_a_session() {
    let (mut worker, _) = worker("HC-TLS-RESUME", false);
    let backend = TlsBackend::new(APP, Manner::Serves);
    add_backend(&mut worker, "cluster_0-tls", backend.address);
    let config = check(HealthCheckMode::Https, Some(NAME));
    assert_ok(set_health_check(&mut worker, config));
    let counters = wait_for_health_counters(&mut worker, |[success, ..]| success >= 3);
    assert_eq!(counters[1], 0);
    stop(worker);
    let seen = backend.seen_at_least(3);
    assert!(seen.len() >= 3);
    assert!(seen.iter().all(|probe| probe.is_complete && probe.is_whole));
}

// ---------------------------------------------------------------------------
// TLS mode, and handshakes that go wrong
// ---------------------------------------------------------------------------

/// The handshake alone decides in `TLS` mode, however slowly it comes: nothing is asked
/// for, and no protocol offered. A listener that knows nothing of TLS fails it.
#[test]
fn test_health_check_tls_mode_passes_on_the_handshake_alone() {
    for (manner, passes) in [
        (Manner::Serves, true),
        (Manner::Trickles, true),
        (Manner::Cleartext, false),
    ] {
        let (mut worker, _) = worker("HC-TLS-MODE", true);
        let backend = TlsBackend::new(APP, manner);
        backend.answer(503);
        add_backend(&mut worker, "cluster_0-tls", backend.address);
        let config = check(HealthCheckMode::Tls, Some(NAME));
        assert_ok(set_health_check(&mut worker, config));
        let counters =
            wait_for_health_counters(&mut worker, |[success, failure, ..]| success + failure > 0);
        assert_eq!(
            (counters[0] > 0, counters[1] > 0),
            (passes, !passes),
            "{manner:?}"
        );
        if passes {
            let seen = backend.first_seen();
            assert!(
                seen.offered.is_empty() && seen.request.is_empty(),
                "{manner:?}"
            );
            assert!(seen.is_complete, "the probe finished its handshake");
        }
        stop(worker);
    }
}

/// A response in pieces of one byte is judged like any other. A handshake that breaks, or a
/// backend that leaves before it answered, fails the probe.
#[test]
fn test_health_check_https_fails_when_the_connection_breaks() {
    for (manner, passes, is_asked) in [
        (Manner::Trickles, true, true),
        (Manner::Truncates, false, false),
        (Manner::Resets, false, false),
        (Manner::Leaves, false, false),
        (Manner::Cleartext, false, false),
    ] {
        let backend = TlsBackend::new(APP, manner);
        let (mut worker, _) = worker("HC-TLS-BREAKS", false);
        add_backend(&mut worker, "cluster_0-tls", backend.address);
        let config = check(HealthCheckMode::Https, Some(NAME));
        assert_ok(set_health_check(&mut worker, config));
        let counters =
            wait_for_health_counters(&mut worker, |[success, failure, ..]| success + failure > 0);
        assert_eq!(
            (counters[0] > 0, counters[1] > 0),
            (passes, !passes),
            "{manner:?}"
        );
        if is_asked {
            assert!(!backend.first_seen().request.is_empty());
        }
        stop(worker);
    }
}

/// A backend that stalls in the handshake costs one failure, at the timeout, and nothing to
/// the traffic of the cluster meanwhile.
#[test]
fn test_health_check_tls_stalled_handshake_fails_once_while_traffic_flows() {
    let (mut worker, front) = worker("HC-TLS-STALL", false);
    let stalled = TlsBackend::new(APP, Manner::Stalls);
    let traffic = TlsBackend::new(APP, Manner::Cleartext);
    add_backend(&mut worker, "cluster_0-tls", traffic.address);
    let config = HealthCheckConfig {
        interval: 60,
        timeout: 2,
        unhealthy_threshold: 2,
        port: Some(stalled.address.port().into()),
        ..check(HealthCheckMode::Https, Some(NAME))
    };
    assert_ok(set_health_check(&mut worker, config));
    let deadline = Instant::now() + VERDICT_BUDGET;
    let mut served = 0;
    while query_health_counters(&mut worker)[1] == 0 && Instant::now() < deadline {
        let response = request_through(front);
        assert!(response.is_some_and(|response| response.contains("pong")));
        served += 1;
    }
    assert!(
        served > 10,
        "{served} requests went through during the handshake"
    );
    assert_eq!(query_health_counters(&mut worker), [0, 1, 0, 0]);
    let seen = stalled.first_seen();
    assert_eq!(seen.name.as_deref(), Some(NAME));
    assert!(!contains(&seen.raw, "/livez"));
    stop(worker);
}

/// A `unix_path` backend has no address to prove. The worker refuses the pair whichever
/// comes first, and takes it once the check gives a name.
#[test]
fn test_health_check_tls_by_address_and_a_unix_backend_are_refused_together() {
    let (mut worker, _) = worker("HC-TLS-UNIX", false);
    let mut order = |request: RequestType| {
        worker.send_proxy_request_type(request);
        loop {
            let response = worker.read_proxy_response().expect("an answer");
            if response.id == worker.command_id.last {
                return response.status == ResponseStatus::Ok as i32;
            }
        }
    };
    let unix = || AddBackend {
        unix_path: Some("/nonexistent/app.sock".to_owned()),
        ..Worker::default_backend("cluster_0", "cluster_0-unix", create_local_address(), None)
    };
    let set = |name| {
        RequestType::SetHealthCheck(SetHealthCheck {
            cluster_id: "cluster_0".to_owned(),
            config: check(HealthCheckMode::Tls, name),
        })
    };
    assert!(order(set(None)));
    assert!(
        !order(RequestType::add_backend(unix())),
        "the check came first"
    );
    assert!(!order(RequestType::AddBackend(unix())), "in any order");
    assert!(order(set(Some(NAME))));
    assert!(order(RequestType::add_backend(unix())));
    assert!(!order(set(None)), "the backend came first");
    stop(worker);
}
