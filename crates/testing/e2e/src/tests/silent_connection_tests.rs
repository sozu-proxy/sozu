//! End-to-end coverage for connections that never send a byte
//! (sozu-proxy/sozu#1960).
//!
//! A plain HTTP session checks its request and response buffers out of the
//! worker's pool when it is accepted, before the client has sent anything:
//! `HttpSession::new` (`crates/proto/src/http.rs`) builds the first mux stream there,
//! and `Stream::new` (`crates/proto/src/protocol/mux/stream.rs`) takes two buffers. A
//! pool of `max_buffers` buffers therefore backs `max_buffers / 2` such
//! sessions, which is below `max_connections` whenever
//! `max_buffers < 2 * max_connections`, the default ratio (1000 against
//! 10000) included. Silent connections can then hold the whole pool while the
//! connection count stays under its cap.
//!
//! Each test below runs a worker with `max_connections = 100` and
//! `max_buffers = 20`, so the pool backs ten plain HTTP sessions, a tenth of
//! the cap.
//!
//! Coverage:
//! - `test_silent_flood_past_the_pool_does_not_starve_http`: thirty silent
//!   connections, then one legitimate request, with `evict_on_queue_full` at
//!   its default `false`. The request MUST be served: a connection that has
//!   sent nothing is evicted to make room for it, and
//!   `sessions.evicted_silent` MUST advance.
//! - `test_silent_flood_past_the_pool_with_eviction_enabled`: the same with
//!   `evict_on_queue_full = true`, the setting the issue reports as having no
//!   effect.
//! - `test_silent_tls_connections_do_not_shield_a_silent_flood`: the flood of
//!   the first test, opened behind a few silent TLS connections. These hold no
//!   pool buffer, so evicting them, the oldest silence of the worker, makes no
//!   room. The request MUST be served all the same, well before the silent
//!   connections time out, and no connection refused. Before the fix the first
//!   eviction closed a TLS connection for nothing, the accept gate closed, and
//!   every client waited in the kernel backlog until that timeout.
//! - `test_pool_held_by_active_sessions_refuses_and_counts`: the pool held by
//!   connections that HAVE sent bytes (a partial request each), knob off. The
//!   new connection MUST be refused rather than evict a session that is
//!   working on a request, and `listener.connection_capped` MUST count that
//!   refusal exactly once, as it does for the connection cap.
//! - `test_pool_held_by_active_sessions_evicts_with_the_knob`: the same with
//!   `evict_on_queue_full = true`. The least recently active session MUST be
//!   evicted and the new request served: the knob reaches the pool too.
//! - `test_silent_flood_at_the_cap_does_not_starve_https`: an HTTPS session
//!   takes no pool buffer before its handshake, so silent TLS connections are
//!   held by `max_connections` alone. Twice the cap in connections that never
//!   send a ClientHello, then a real TLS request, knob off: the request MUST
//!   be served. Before the fix the cap closed the accept gate until the
//!   silent sessions timed out, and the legitimate client waited in the
//!   kernel backlog for `request_timeout`.
//! - `test_a_tls_client_finds_buffers_at_the_end_of_its_handshake`: a TLS client
//!   accepted while the pool had room, then the silent flood, then the client's
//!   handshake and request. An HTTPS session takes its buffers when its
//!   handshake ends: the request MUST be served, silent sessions giving theirs
//!   back. Before the fix the client was closed right after its handshake.
//! - `test_a_request_for_another_backend_finds_a_buffer`: a client whose first
//!   request was served by an HTTP/1.1 backend, then the silent flood, then its
//!   next request, on the same connection, for a cluster whose backend speaks
//!   HTTP/2. The connection to that backend takes a buffer: the request MUST be
//!   served, a silent session giving its own back. Before the fix the answer was
//!   a 503.
//! - `test_silent_plain_tcp_clients_are_not_evicted`: a plain TCP client may
//!   stay silent by design (the backend speaks first: SMTP, MySQL, ...), so a
//!   TCP pipe never counts as silent. With the pool held by two such clients
//!   and the knob off, a third connection MUST be refused and counted once in
//!   `listener.connection_capped`, and neither silent client evicted.

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::{FileConfig, ListenerBuilder},
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, Cluster, ListenerType,
        QueryMetricsOptions, Request, RequestHttpFrontend, ResponseStatus, filtered_metrics,
        request::RequestType, response_content::ContentType,
    },
    scm_socket::Listeners,
    state::ConfigState,
};
use sozu_lib::metrics::names;

use crate::{
    mock::{
        client::Client, h2_backend::H2Backend, https_client::Verifier,
        sync_backend::Backend as SyncBackend,
    },
    port_registry::{
        attach_reserved_http_listener, attach_reserved_https_listener, attach_reserved_tcp_listener,
    },
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

use super::tests::create_local_address;

/// The connection cap, ten times what the pool can back.
const MAX_CONNECTIONS: u64 = 100;
/// Two buffers per plain HTTP session: the pool backs ten sessions.
const MAX_BUFFERS: u64 = 20;
/// The sessions the pool can back at once.
const SESSIONS_THE_POOL_BACKS: u64 = MAX_BUFFERS / 2;
/// Three times what the pool can back, the issue's ratio.
const SILENT_CONNECTIONS: usize = 30;

const LEGITIMATE_REQUEST: &str =
    "GET /legitimate HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

// ── Helpers ────────────────────────────────────────────────────────────────

/// A worker with one HTTP listener routing `localhost` to one backend, its
/// pool sized by [`MAX_BUFFERS`] and its cap by [`MAX_CONNECTIONS`].
fn start_http_worker(name: &str, evict: bool) -> (Worker, SocketAddr, SyncBackend) {
    start_http_worker_beside_tls(name, evict, None)
}

/// [`start_http_worker`], with an HTTPS listener at `tls_address` when there is
/// one.
fn start_http_worker_beside_tls(
    name: &str,
    evict: bool,
    tls_address: Option<SocketAddr>,
) -> (Worker, SocketAddr, SyncBackend) {
    let front_address = create_local_address();
    let back_address = create_local_address();

    let mut config = Worker::into_config(FileConfig::default());
    config.max_connections = MAX_CONNECTIONS;
    config.max_buffers = MAX_BUFFERS;
    config.evict_on_queue_full = Some(evict);
    let mut listeners = Listeners::default();
    attach_reserved_http_listener(&mut listeners, front_address);
    if let Some(tls_address) = tls_address {
        attach_reserved_https_listener(&mut listeners, tls_address);
    }

    let mut worker = Worker::start_new_worker_owned(name, config, listeners, ConfigState::new());
    if let Some(tls_address) = tls_address {
        worker.send_proxy_request_type(RequestType::AddHttpsListener(
            ListenerBuilder::new_https(tls_address.into())
                .to_tls(None)
                .expect("the test listener config must build"),
        ));
        worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: tls_address.into(),
            proxy: ListenerType::Https.into(),
            from_scm: false,
        }));
    }
    worker.send_proxy_request(Request {
        request_type: Some(RequestType::AddHttpListener(
            ListenerBuilder::new_http(front_address.into())
                .to_http(None)
                .expect("the test listener config must build"),
        )),
    });
    worker.send_proxy_request(Request {
        request_type: Some(RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: front_address.into(),
            proxy: ListenerType::Http.into(),
            from_scm: false,
        })),
    });
    worker.send_proxy_request(
        RequestType::AddCluster(Worker::default_cluster("silent_cluster")).into(),
    );
    worker.send_proxy_request(
        RequestType::AddHttpFrontend(Worker::default_http_frontend(
            "silent_cluster",
            front_address,
        ))
        .into(),
    );
    worker.send_proxy_request(
        RequestType::AddBackend(Worker::default_backend(
            "silent_cluster",
            "silent_back_0",
            back_address,
            None,
        ))
        .into(),
    );
    worker.read_to_last();

    let mut backend = SyncBackend::new(
        "silent_back_0",
        back_address,
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong",
    );
    backend.connect();
    (worker, front_address, backend)
}

/// Open `count` connections that never write a byte.
fn open_silent_connections(address: SocketAddr, count: usize) -> Vec<TcpStream> {
    (0..count)
        .filter_map(|_| TcpStream::connect(address).ok())
        .collect()
}

/// Open a connection that writes the start of a request and never ends its
/// headers: a session working on a request, not a silent one.
fn open_active_connection(address: SocketAddr) -> Option<TcpStream> {
    let mut stream = TcpStream::connect(address).ok()?;
    stream
        .write_all(b"GET /dangling HTTP/1.1\r\nHost: localhost\r\n")
        .ok()?;
    Some(stream)
}

/// Read one proxy-level metric of the worker. `Some(0)` for a counter never
/// incremented (the local drain has no row for it), `None` when the query
/// failed or the metric has another type.
pub(super) fn query_metric(worker: &mut Worker, name: &str) -> Option<u64> {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![],
        backend_ids: vec![],
        metric_names: vec![name.to_owned()],
        no_clusters: true,
        workers: false,
    }));
    let expected_id = worker.command_id.last.clone();
    loop {
        let response = worker.read_proxy_response()?;
        if response.id != expected_id {
            continue;
        }
        if response.status != ResponseStatus::Ok as i32 {
            return None;
        }
        let ContentType::WorkerMetrics(metrics) = response.content?.content_type? else {
            return None;
        };
        return match metrics.proxy.get(name).and_then(|m| m.inner.as_ref()) {
            None => Some(0),
            Some(filtered_metrics::Inner::Count(value)) => u64::try_from(*value).ok(),
            Some(filtered_metrics::Inner::Gauge(value)) => Some(*value),
            Some(_) => None,
        };
    }
}

/// Poll `name` until `accept` holds for its value, or `deadline` elapses.
/// Returns the last value read.
pub(super) fn await_metric(
    worker: &mut Worker,
    name: &str,
    deadline: Duration,
    accept: impl Fn(u64) -> bool,
) -> Option<u64> {
    let started = Instant::now();
    loop {
        let value = query_metric(worker, name);
        if value.is_some_and(&accept) || started.elapsed() > deadline {
            return value;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Send the legitimate request and report whether the backend saw it within
/// `deadline`, answering it when it did.
fn legitimate_request_reaches_backend(
    front_address: SocketAddr,
    backend: &mut SyncBackend,
    deadline: Duration,
) -> (Client, bool) {
    let mut client = Client::new("legitimate", front_address, LEGITIMATE_REQUEST);
    client.connect();
    client.send();
    let started = Instant::now();
    while started.elapsed() < deadline {
        if backend.accept(0) {
            backend.receive(0);
            backend.send(0);
            return (client, true);
        }
        thread::sleep(Duration::from_millis(20));
    }
    (client, false)
}

// ══════════════════════════════════════════════════════════════════════
// Silent flood past the pool: the legitimate request is served
// ══════════════════════════════════════════════════════════════════════

fn try_silent_flood_past_the_pool(name: &str, evict: bool) -> State {
    let (mut worker, front_address, mut backend) = start_http_worker(name, evict);

    let silent = open_silent_connections(front_address, SILENT_CONNECTIONS);
    if silent.len() != SILENT_CONNECTIONS {
        println!("only {} silent connections opened", silent.len());
        return State::Fail;
    }
    // The pool is held once the worker counts as many sessions as it backs.
    let held = await_metric(
        &mut worker,
        names::client::CONNECTIONS,
        Duration::from_secs(5),
        |connections| connections >= SESSIONS_THE_POOL_BACKS,
    );
    println!("client.connections with the silent connections in: {held:?}");

    let (mut client, reached) =
        legitimate_request_reaches_backend(front_address, &mut backend, Duration::from_secs(5));
    let response = if reached {
        client.receive_response(Duration::from_secs(5))
    } else {
        None
    };
    let evicted_silent = query_metric(&mut worker, names::sessions::EVICTED_SILENT);
    println!(
        "legitimate request reached the backend: {reached}, response: {response:?}, \
         sessions.evicted_silent: {evicted_silent:?}"
    );

    drop(silent);
    worker.soft_stop();
    worker.wait_for_server_stop();

    match response {
        Some(response) if response.contains("200") && evicted_silent.unwrap_or(0) >= 1 => {
            State::Success
        }
        _ => State::Fail,
    }
}

#[test]
fn test_silent_flood_past_the_pool_does_not_starve_http() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "silent connections past the buffer pool do not starve a legitimate request",
            || try_silent_flood_past_the_pool("SILENT-POOL", false),
        ),
        State::Success,
    );
}

#[test]
fn test_silent_flood_past_the_pool_with_eviction_enabled() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "silent connections past the buffer pool do not starve a legitimate request \
             with evict_on_queue_full",
            || try_silent_flood_past_the_pool("SILENT-POOL-EVICT", true),
        ),
        State::Success,
    );
}

// ══════════════════════════════════════════════════════════════════════
// Silent TLS connections in front of the flood
// ══════════════════════════════════════════════════════════════════════

/// Silent TLS connections opened before the flood: more than one eviction round
/// closes, which is one session at [`MAX_BUFFERS`].
const SHIELD_CONNECTIONS: usize = 3;

fn try_silent_tls_connections_do_not_shield_a_silent_flood() -> State {
    let tls_address = create_local_address();
    let (mut worker, front_address, mut backend) =
        start_http_worker_beside_tls("SILENT-SHIELD", false, Some(tls_address));

    let shield = open_silent_connections(tls_address, SHIELD_CONNECTIONS);
    let shielded = await_metric(
        &mut worker,
        names::client::CONNECTIONS,
        Duration::from_secs(5),
        |connections| connections == SHIELD_CONNECTIONS as u64,
    );
    let silent = open_silent_connections(front_address, SILENT_CONNECTIONS);
    if shielded != Some(SHIELD_CONNECTIONS as u64) || silent.len() != SILENT_CONNECTIONS {
        println!(
            "client.connections with the silent TLS connections in: {shielded:?}, \
             silent HTTP connections: {}",
            silent.len()
        );
        return State::Fail;
    }

    // Half the time it takes the first silent session to time out.
    let started = Instant::now();
    let (mut client, reached) =
        legitimate_request_reaches_backend(front_address, &mut backend, Duration::from_secs(5));
    let waited = started.elapsed();
    let response = if reached {
        client.receive_response(Duration::from_secs(5))
    } else {
        None
    };
    let evicted_silent = query_metric(&mut worker, names::sessions::EVICTED_SILENT);
    let capped = query_metric(&mut worker, names::listener::CONNECTION_CAPPED);
    println!(
        "legitimate request reached the backend: {reached} after {waited:?}, \
         response: {response:?}, sessions.evicted_silent: {evicted_silent:?}, \
         listener.connection_capped: {capped:?}"
    );

    drop(shield);
    drop(silent);
    worker.soft_stop();
    worker.wait_for_server_stop();

    match response {
        Some(response)
            if response.contains("200")
                && evicted_silent.unwrap_or(0) >= 1
                && capped == Some(0) =>
        {
            State::Success
        }
        _ => State::Fail,
    }
}

#[test]
fn test_silent_tls_connections_do_not_shield_a_silent_flood() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "silent TLS connections do not shield the silent HTTP ones that hold the pool",
            try_silent_tls_connections_do_not_shield_a_silent_flood,
        ),
        State::Success,
    );
}

// ══════════════════════════════════════════════════════════════════════
// Pool held by active sessions
// ══════════════════════════════════════════════════════════════════════

/// Fill the pool with sessions that have sent part of a request.
fn hold_the_pool_with_active_sessions(
    worker: &mut Worker,
    front_address: SocketAddr,
) -> Option<Vec<TcpStream>> {
    let active: Vec<TcpStream> = (0..SESSIONS_THE_POOL_BACKS)
        .filter_map(|_| open_active_connection(front_address))
        .collect();
    if active.len() as u64 != SESSIONS_THE_POOL_BACKS {
        println!("only {} active connections opened", active.len());
        return None;
    }
    let held = await_metric(
        worker,
        names::client::CONNECTIONS,
        Duration::from_secs(5),
        |connections| connections == SESSIONS_THE_POOL_BACKS,
    );
    println!("client.connections with the active connections in: {held:?}");
    (held == Some(SESSIONS_THE_POOL_BACKS)).then_some(active)
}

fn try_pool_held_by_active_sessions_refuses() -> State {
    let (mut worker, front_address, mut backend) = start_http_worker("ACTIVE-POOL", false);
    let Some(active) = hold_the_pool_with_active_sessions(&mut worker, front_address) else {
        worker.soft_stop();
        worker.wait_for_server_stop();
        return State::Fail;
    };

    let (_client, reached) =
        legitimate_request_reaches_backend(front_address, &mut backend, Duration::from_millis(600));
    // Refused once, and counted once: no later pass counts it again.
    let capped = await_metric(
        &mut worker,
        names::listener::CONNECTION_CAPPED,
        Duration::from_secs(2),
        |capped| capped >= 1,
    );
    thread::sleep(Duration::from_millis(200));
    let capped_later = query_metric(&mut worker, names::listener::CONNECTION_CAPPED);
    let evicted = query_metric(&mut worker, names::sessions::EVICTED);
    println!(
        "reached: {reached}, listener.connection_capped: {capped:?} then {capped_later:?}, \
         sessions.evicted: {evicted:?}"
    );

    drop(active);
    worker.soft_stop();
    worker.wait_for_server_stop();

    if !reached && capped == Some(1) && capped_later == Some(1) && evicted == Some(0) {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_pool_held_by_active_sessions_refuses_and_counts() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "a pool held by active sessions refuses the new connection and counts it",
            try_pool_held_by_active_sessions_refuses,
        ),
        State::Success,
    );
}

fn try_pool_held_by_active_sessions_evicts_with_the_knob() -> State {
    let (mut worker, front_address, mut backend) = start_http_worker("ACTIVE-POOL-EVICT", true);
    let Some(active) = hold_the_pool_with_active_sessions(&mut worker, front_address) else {
        worker.soft_stop();
        worker.wait_for_server_stop();
        return State::Fail;
    };

    let (mut client, reached) =
        legitimate_request_reaches_backend(front_address, &mut backend, Duration::from_secs(5));
    let response = if reached {
        client.receive_response(Duration::from_secs(5))
    } else {
        None
    };
    let evicted = query_metric(&mut worker, names::sessions::EVICTED);
    let evicted_silent = query_metric(&mut worker, names::sessions::EVICTED_SILENT);
    let capped = query_metric(&mut worker, names::listener::CONNECTION_CAPPED);
    println!(
        "response: {response:?}, sessions.evicted: {evicted:?}, \
         sessions.evicted_silent: {evicted_silent:?}, listener.connection_capped: {capped:?}"
    );

    drop(active);
    worker.soft_stop();
    worker.wait_for_server_stop();

    match response {
        Some(response)
            if response.contains("200")
                && evicted.unwrap_or(0) >= 1
                && evicted_silent == Some(0)
                && capped == Some(0) =>
        {
            State::Success
        }
        _ => State::Fail,
    }
}

#[test]
fn test_pool_held_by_active_sessions_evicts_with_the_knob() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "evict_on_queue_full evicts an active session when the pool runs out",
            try_pool_held_by_active_sessions_evicts_with_the_knob,
        ),
        State::Success,
    );
}

// ══════════════════════════════════════════════════════════════════════
// HTTPS: silent connections at the connection cap
// ══════════════════════════════════════════════════════════════════════

/// The HTTPS cap: TLS sessions hold no pool buffer before their handshake,
/// so only `max_connections` holds silent ones.
const HTTPS_MAX_CONNECTIONS: u64 = 4;

/// Route `localhost` to `cluster_id` on the HTTPS listener at `address`, under
/// the test certificate.
fn serve_localhost_over_tls(worker: &mut Worker, cluster_id: &str, address: SocketAddr) {
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: "localhost".to_owned(),
        ..Worker::default_http_frontend(cluster_id, address)
    }));
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: address.into(),
        certificate: CertificateAndKey {
            certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
            key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
            certificate_chain: vec![],
            versions: vec![],
            names: vec![],
        },
        expired_at: None,
    }));
}

/// A worker with one HTTPS listener serving `localhost` with the test
/// certificate, routing to one backend, under [`HTTPS_MAX_CONNECTIONS`].
fn start_https_worker(name: &str) -> (Worker, SocketAddr, SyncBackend) {
    let front_address = create_local_address();
    let back_address = create_local_address();

    let mut config = Worker::into_config(FileConfig::default());
    config.max_connections = HTTPS_MAX_CONNECTIONS;
    config.evict_on_queue_full = Some(false);
    let mut listeners = Listeners::default();
    attach_reserved_https_listener(&mut listeners, front_address);

    let mut worker = Worker::start_new_worker_owned(name, config, listeners, ConfigState::new());
    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.into())
            .to_tls(None)
            .expect("the test listener config must build"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "silent_tls_cluster",
    )));
    serve_localhost_over_tls(&mut worker, "silent_tls_cluster", front_address);
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "silent_tls_cluster",
        "silent_tls_back_0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = SyncBackend::new(
        "silent_tls_back_0",
        back_address,
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong",
    );
    backend.connect();
    (worker, front_address, backend)
}

/// A TLS client to `front` offering HTTP/1.1, accepting the test
/// certificate. The read timeout bounds the handshake, which runs inside the
/// first write.
fn tls_client(
    front: SocketAddr,
) -> Option<rustls::StreamOwned<rustls::ClientConnection, TcpStream>> {
    let mut tls_config = crate::crypto::client_config_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier))
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let server_name = rustls::pki_types::ServerName::try_from("localhost")
        .ok()?
        .to_owned();
    let connection = rustls::ClientConnection::new(Arc::new(tls_config), server_name).ok()?;
    let tcp = TcpStream::connect(front).ok()?;
    tcp.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    Some(rustls::StreamOwned::new(connection, tcp))
}

/// Read from `stream` until `needle` shows up, the peer closes, or
/// `deadline` elapses.
fn read_until_contains(stream: &mut impl Read, needle: &str, deadline: Duration) -> String {
    let started = Instant::now();
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    while started.elapsed() < deadline {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                received.extend_from_slice(&chunk[..read]);
                if String::from_utf8_lossy(&received).contains(needle) {
                    break;
                }
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&received).into_owned()
}

fn try_silent_flood_at_the_cap_does_not_starve_https() -> State {
    let (mut worker, front_address, mut backend) = start_https_worker("SILENT-HTTPS");

    let silent_count = 2 * HTTPS_MAX_CONNECTIONS as usize;
    let silent = open_silent_connections(front_address, silent_count);
    if silent.len() != silent_count {
        println!("only {} silent connections opened", silent.len());
        return State::Fail;
    }
    let held = await_metric(
        &mut worker,
        names::client::CONNECTIONS,
        Duration::from_secs(5),
        |connections| connections >= HTTPS_MAX_CONNECTIONS,
    );
    println!("client.connections with the silent TLS connections in: {held:?}");

    let mut reached = false;
    let mut response = String::new();
    if let Some(mut client) = tls_client(front_address) {
        let sent = client.write_all(LEGITIMATE_REQUEST.as_bytes()).is_ok();
        let started = Instant::now();
        while sent && started.elapsed() < Duration::from_secs(5) {
            if backend.accept(0) {
                backend.receive(0);
                backend.send(0);
                reached = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if reached {
            response = read_until_contains(&mut client, "pong", Duration::from_secs(5));
        }
    }
    let evicted_silent = query_metric(&mut worker, names::sessions::EVICTED_SILENT);
    println!(
        "TLS request reached the backend: {reached}, response: {response:?}, \
         sessions.evicted_silent: {evicted_silent:?}"
    );

    drop(silent);
    worker.soft_stop();
    worker.wait_for_server_stop();

    if reached && response.contains("200 OK") && evicted_silent.unwrap_or(0) >= 1 {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_silent_flood_at_the_cap_does_not_starve_https() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "silent TLS connections at the connection cap do not starve a TLS request",
            try_silent_flood_at_the_cap_does_not_starve_https,
        ),
        State::Success,
    );
}

// ══════════════════════════════════════════════════════════════════════
// HTTPS: a client admitted before the silent flood took the pool
// ══════════════════════════════════════════════════════════════════════

fn try_a_tls_client_finds_buffers_at_the_end_of_its_handshake() -> State {
    let tls_address = create_local_address();
    let (mut worker, front_address, mut backend) =
        start_http_worker_beside_tls("SILENT-HANDSHAKE", false, Some(tls_address));
    serve_localhost_over_tls(&mut worker, "silent_cluster", tls_address);
    worker.read_to_last();

    // Accepted, with its handshake still to come: `tls_client` only connects.
    let Some(mut client) = tls_client(tls_address) else {
        println!("the TLS client could not connect");
        return State::Fail;
    };
    let admitted = await_metric(
        &mut worker,
        names::client::CONNECTIONS,
        Duration::from_secs(5),
        |connections| connections == 1,
    );
    let silent = open_silent_connections(front_address, SILENT_CONNECTIONS);
    let held = await_metric(
        &mut worker,
        names::client::CONNECTIONS,
        Duration::from_secs(5),
        |connections| connections == 1 + SESSIONS_THE_POOL_BACKS,
    );
    if admitted != Some(1) || held != Some(1 + SESSIONS_THE_POOL_BACKS) {
        println!("client.connections: {admitted:?}, then {held:?} with the silent ones in");
        return State::Fail;
    }

    let sent = client.write_all(LEGITIMATE_REQUEST.as_bytes());
    let started = Instant::now();
    while sent.is_ok() && started.elapsed() < Duration::from_secs(5) {
        if backend.accept(0) {
            backend.receive(0);
            backend.send(0);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let response = read_until_contains(&mut client, "pong", Duration::from_secs(5));
    let evicted_silent = query_metric(&mut worker, names::sessions::EVICTED_SILENT);
    println!(
        "TLS request sent: {sent:?}, response: {response:?}, \
         sessions.evicted_silent: {evicted_silent:?}"
    );

    drop(silent);
    worker.soft_stop();
    worker.wait_for_server_stop();

    if response.contains("200 OK") && response.contains("pong") {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_a_tls_client_finds_buffers_at_the_end_of_its_handshake() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "silent connections do not take the buffers of a client in its TLS handshake",
            try_a_tls_client_finds_buffers_at_the_end_of_its_handshake,
        ),
        State::Success,
    );
}

// ══════════════════════════════════════════════════════════════════════
// A client of two clusters: its second backend speaks HTTP/2
// ══════════════════════════════════════════════════════════════════════

/// TO SEE THIS RED: in `Mux::ready_inner` (`crates/proto/src/protocol/mux/mod.rs`),
/// let no request wait for a buffer (`room_was_made` always true).
fn try_a_request_for_another_backend_finds_a_buffer() -> State {
    let (mut worker, front_address, mut backend) = start_http_worker("SILENT-TWO-CLUSTERS", false);
    let http2_address = create_local_address();
    let mut http2_backend = H2Backend::start("silent_http2_back_0", http2_address, "http2 pong");
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        http2: Some(true),
        ..Worker::default_cluster("silent_http2_cluster")
    }));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(RequestHttpFrontend {
        hostname: "http2.localhost".to_owned(),
        ..Worker::default_http_frontend("silent_http2_cluster", front_address)
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "silent_http2_cluster",
        "silent_http2_back_0",
        http2_address,
        None,
    )));
    worker.read_to_last();

    let request = |host: &str| format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
    let mut client = Client::new("client", front_address, request("localhost"));
    client.connect();
    client.send();
    let started = Instant::now();
    while !backend.accept(0) && started.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(20));
    }
    backend.receive(0);
    backend.send(0);
    let first = client.receive_response(Duration::from_secs(5));

    let silent = open_silent_connections(front_address, SILENT_CONNECTIONS);
    let held = await_metric(
        &mut worker,
        names::client::CONNECTIONS,
        Duration::from_secs(5),
        |connections| connections == SESSIONS_THE_POOL_BACKS,
    );
    if first.is_none() || held != Some(SESSIONS_THE_POOL_BACKS) {
        println!("first response: {first:?}, client.connections: {held:?} behind the silent ones");
        return State::Fail;
    }

    client.set_request(request("http2.localhost"));
    client.send();
    let second = client.receive_response(Duration::from_secs(5));
    let evicted_silent = query_metric(&mut worker, names::sessions::EVICTED_SILENT);
    println!("second response: {second:?}, sessions.evicted_silent: {evicted_silent:?}");

    drop(silent);
    worker.soft_stop();
    worker.wait_for_server_stop();
    http2_backend.stop();

    if second
        .is_some_and(|second| second.starts_with("HTTP/1.1 200 ") && second.contains("http2 pong"))
    {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_a_request_for_another_backend_finds_a_buffer() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "silent connections do not take the buffer of a client's next backend",
            try_a_request_for_another_backend_finds_a_buffer,
        ),
        State::Success,
    );
}

// ══════════════════════════════════════════════════════════════════════
// Plain TCP: a silent client is not a silent session
// ══════════════════════════════════════════════════════════════════════

/// Whether the worker closed `stream`: EOF or a reset within a short wait,
/// rather than a read that times out on a connection still open.
fn closed_by_the_worker(stream: &mut TcpStream) -> bool {
    stream
        .set_read_timeout(Some(Duration::from_millis(300)))
        .expect("the test client must take a read timeout");
    let mut byte = [0u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => true,
        Ok(_) => false,
        Err(error) => !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
    }
}

fn try_silent_plain_tcp_clients_are_not_evicted() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();

    // Two TCP sessions: each takes a frontend and a backend buffer.
    let mut config = Worker::into_config(FileConfig::default());
    config.max_connections = MAX_CONNECTIONS;
    config.max_buffers = 4;
    config.evict_on_queue_full = Some(false);
    let mut listeners = Listeners::default();
    attach_reserved_tcp_listener(&mut listeners, front_address);

    let mut worker =
        Worker::start_new_worker_owned("SILENT-TCP", config, listeners, ConfigState::new());
    worker.send_proxy_request_type(RequestType::AddTcpListener(
        ListenerBuilder::new_tcp(front_address.into())
            .to_tcp(None)
            .expect("the test listener config must build"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Tcp.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "silent_tcp_cluster",
    )));
    worker.send_proxy_request_type(RequestType::AddTcpFrontend(Worker::default_tcp_frontend(
        "silent_tcp_cluster",
        front_address,
    )));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "silent_tcp_cluster",
        "silent_tcp_back_0",
        back_address,
        None,
    )));
    worker.read_to_last();
    let mut backend = SyncBackend::new("silent_tcp_back_0", back_address, "pong");
    backend.connect();

    let mut silent = open_silent_connections(front_address, 2);
    let held = await_metric(
        &mut worker,
        names::client::CONNECTIONS,
        Duration::from_secs(5),
        |connections| connections == 2,
    );
    println!("client.connections with the silent TCP clients in: {held:?}");
    let capped_before = query_metric(&mut worker, names::listener::CONNECTION_CAPPED);

    let mut third = Client::new("third", front_address, "ping");
    third.connect();
    third.send();
    let capped = await_metric(
        &mut worker,
        names::listener::CONNECTION_CAPPED,
        Duration::from_secs(2),
        |capped| capped > capped_before.unwrap_or(0),
    );
    let evicted = query_metric(&mut worker, names::sessions::EVICTED);
    let silent_closed: Vec<bool> = silent.iter_mut().map(closed_by_the_worker).collect();
    println!(
        "listener.connection_capped: {capped_before:?} then {capped:?}, \
         sessions.evicted: {evicted:?}, silent TCP clients closed: {silent_closed:?}"
    );

    drop(silent);
    worker.soft_stop();
    worker.wait_for_server_stop();

    if held == Some(2)
        && capped_before == Some(0)
        && capped == Some(1)
        && evicted == Some(0)
        && silent_closed.iter().all(|closed| !closed)
    {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_silent_plain_tcp_clients_are_not_evicted() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "a plain TCP client's silence is legitimate: it is never evicted for it",
            try_silent_plain_tcp_clients_are_not_evicted,
        ),
        State::Success,
    );
}
