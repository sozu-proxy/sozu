//! A backend's `101 Switching Protocols` that the request never asked for.
//!
//! `ConnectionH1::handle_write` (`crates/lib/src/protocol/mux/h1.rs`) turns the session
//! into a `Pipe` on the backend's status code alone (`MuxResult::Upgrade`,
//! then `HttpSession::upgrade_mux` / `HttpsSession::upgrade_mux`). RFC 9110
//! §7.8 forbids a server to switch to a protocol the client did not list in
//! its `Upgrade` field, and §7.6.1 makes `Upgrade` meaningful only when the
//! `Connection` field nominates it. A 101 answering a plain request is
//! therefore an invalid response, and a proxy that honours it hands the rest
//! of the client connection to that backend: every request the client sends
//! afterwards — whatever its `Host`, path or `Cookie` — is piped to the
//! backend that answered 101 instead of being routed.
//!
//! Every test here runs two clusters, A and B, on one listener. Backend A
//! answers a bare `HTTP/1.1 101 Switching Protocols` to the client's first
//! request; the client's second request is routed to cluster B and carries a
//! `victim-secret` cookie. The correct behaviour is that the 101 is refused
//! (a 502 to the client) and that backend A never sees the second request.
//!
//! The guard tests at the bottom send a request that does ask for the
//! upgrade, through the same harness, and must keep tunnelling: they are the
//! positive control proving the harness can observe a tunnel at all. Existing
//! coverage of the legitimate path: `test_websocket_upgrade`,
//! `test_websocket_server_speaks_first_after_upgrade`,
//! `test_websocket_backend_frame_in_same_read_as_101` and
//! `test_proxy_protocol_websocket_upgrade` (`mux_tests.rs`),
//! `test_wss_server_speaks_first_after_upgrade`,
//! `test_wss_client_frame_after_upgrade_receives_pusher_pong` and
//! `test_wss_backend_close_sends_tls_close_notify` (`tls_tests.rs`).

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::Arc,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, Header, HeaderPosition, ListenerType,
        PathRule, RequestHttpFrontend, request::RequestType,
    },
};
use sozu_lib::metrics::names;

use super::{
    h2_tests::query_proxy_count,
    h2_utils::{
        H2_FLAG_END_STREAM, H2_FRAME_DATA, H2_FRAME_GOAWAY, H2_FRAME_HEADERS, H2_FRAME_RST_STREAM,
        H2Frame, decode_status, h2_handshake, parse_h2_frames, raw_h2_connection,
        read_all_available, read_until_header_end, setup_h2_listener_only, stream_status_matches,
    },
    tests::create_local_address,
};
use crate::{
    mock::{https_client::Verifier, sync_backend::Backend as SyncBackend},
    sozu::worker::Worker,
};

/// The bare 101 backend A answers with: no `Upgrade`, no `Connection`, like a
/// backend that switches on its own initiative.
pub(super) const BARE_101: &str = "HTTP/1.1 101 Switching Protocols\r\n\r\n";

/// The 101 a WebSocket server answers a real upgrade request with.
pub(super) const WEBSOCKET_101: &str =
    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";

/// Backend B's answer, so a request that reached B is recognisable.
const B_RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nfrom-b";

/// The secret the second request carries. Lowercase and dashed, so the
/// upper-case Crockford ULID of a `Sozu-Id` can never produce it.
pub(super) const MARKER: &str = "victim-secret";

/// How long to wait for something that must happen.
pub(super) const ARRIVAL: Duration = Duration::from_secs(2);

/// How long to watch for something that must NOT happen. The full window is
/// always drained (or until EOF): stopping early would let a late segment
/// carry the forbidden bytes past the assertion.
pub(super) const WINDOW: Duration = Duration::from_millis(700);

#[derive(Clone, Copy, Debug)]
pub(super) enum Front {
    Http,
    Https,
}

/// One cluster: a frontend on `hostname` + `path` prefix, with its request
/// header edits, and one backend.
#[derive(Clone, Copy, Debug)]
pub(super) struct Route {
    pub(super) cluster: &'static str,
    pub(super) hostname: &'static str,
    pub(super) path: &'static str,
    pub(super) back: SocketAddr,
    /// Operator request-header edits on this route's frontend, as
    /// `(name, value)`; an empty value deletes the field.
    pub(super) request_edits: &'static [(&'static str, &'static str)],
}

/// A worker with one listener of `front` kind on `front_address` and one
/// cluster, frontend and backend per route.
pub(super) fn spawn_worker(
    label: &str,
    front: Front,
    front_address: SocketAddr,
    routes: &[Route],
) -> Worker {
    let mut worker = match front {
        Front::Http => {
            let (config, listeners, state) = Worker::empty_http_config(front_address);
            let mut worker = Worker::start_new_worker_owned(label, config, listeners, state);
            worker.send_proxy_request_type(RequestType::AddHttpListener(
                ListenerBuilder::new_http(front_address.into())
                    .to_http(None)
                    .expect("the HTTP listener config builds"),
            ));
            worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
                interface: None,
                address: front_address.into(),
                proxy: ListenerType::Http.into(),
                from_scm: false,
            }));
            worker
        }
        Front::Https => {
            let (config, listeners, state) = Worker::empty_https_config(front_address);
            let mut worker = Worker::start_new_worker_owned(label, config, listeners, state);
            worker.send_proxy_request_type(RequestType::AddHttpsListener(
                ListenerBuilder::new_https(front_address.into())
                    .to_tls(None)
                    .expect("the HTTPS listener config builds"),
            ));
            worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
                interface: None,
                address: front_address.into(),
                proxy: ListenerType::Https.into(),
                from_scm: false,
            }));
            worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
                address: front_address.into(),
                certificate: CertificateAndKey {
                    certificate: String::from(include_str!(
                        "../../../../lib/assets/local-certificate.pem"
                    )),
                    key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
                    certificate_chain: vec![],
                    versions: vec![],
                    names: vec![],
                },
                expired_at: None,
            }));
            worker
        }
    };
    for route in routes {
        worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
            route.cluster,
        )));
        let frontend = RequestHttpFrontend {
            hostname: route.hostname.to_owned(),
            path: PathRule::prefix(route.path.to_owned()),
            headers: route
                .request_edits
                .iter()
                .map(|(key, val)| Header {
                    position: HeaderPosition::Request as i32,
                    key: (*key).to_owned(),
                    val: (*val).to_owned(),
                })
                .collect(),
            ..Worker::default_http_frontend(route.cluster, front_address)
        };
        worker.send_proxy_request_type(match front {
            Front::Http => RequestType::AddHttpFrontend(frontend),
            Front::Https => RequestType::AddHttpsFrontend(frontend),
        });
        worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
            route.cluster,
            format!("{}-0", route.cluster),
            route.back,
            None,
        )));
    }
    worker.read_to_last();
    worker
}

pub(super) trait Duplex: Read + Write {}
impl<T: Read + Write> Duplex for T {}

/// A client connection to `front_address`, cleartext or TLS with ALPN
/// `http/1.1` and SNI `localhost` (the test certificate's only name). Reads
/// time out after 100 ms so the bounded read loops pace themselves.
pub(super) fn connect_client(front: Front, front_address: SocketAddr) -> Box<dyn Duplex> {
    let tcp = TcpStream::connect(front_address).expect("could not connect to sozu");
    tcp.set_write_timeout(Some(ARRIVAL))
        .expect("set write timeout");
    match front {
        Front::Http => {
            tcp.set_read_timeout(Some(Duration::from_millis(100)))
                .expect("set read timeout");
            Box::new(tcp)
        }
        Front::Https => {
            tcp.set_read_timeout(Some(ARRIVAL))
                .expect("set read timeout");
            let mut config = crate::crypto::client_config_builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Verifier))
                .with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            let server_name = rustls::pki_types::ServerName::try_from("localhost")
                .expect("localhost is a valid server name");
            let conn = rustls::ClientConnection::new(Arc::new(config), server_name)
                .expect("the TLS client builds");
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            while tls.conn.is_handshaking() {
                tls.conn
                    .complete_io(&mut tls.sock)
                    .expect("the TLS handshake with sozu completes");
            }
            tls.sock
                .set_read_timeout(Some(Duration::from_millis(100)))
                .expect("set read timeout");
            Box::new(tls)
        }
    }
}

/// Accept one connection on `backend` as `client_id` before `within` elapses.
/// Each `accept` blocks at most the listener's `SO_RCVTIMEO`, `EVENT_BUDGET`.
pub(super) fn accept_within(backend: &mut SyncBackend, client_id: usize, within: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < within {
        if backend.accept(client_id) {
            return true;
        }
    }
    false
}

pub(super) fn backend_stream(backend: &mut SyncBackend, client_id: usize) -> &mut TcpStream {
    backend
        .clients
        .get_mut(&client_id)
        .expect("the backend accepted this connection")
}

pub(super) fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Read `stream` until its end or until `window` elapses, and say which:
/// `true` when the peer closed the connection (EOF or reset), `false` when
/// the window ran out with the connection still open. `read_all_available`
/// cannot tell the two apart. The stream's own read timeout paces the loop.
pub(super) fn read_to_eof(stream: &mut impl Read, window: Duration) -> (Vec<u8>, bool) {
    let start = Instant::now();
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return (data, true),
            Ok(n) => data.extend_from_slice(&buffer[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return (data, true),
        }
        if start.elapsed() >= window {
            return (data, false);
        }
    }
}

/// Read `stream` until `done` holds for what was read, EOF, or `within`.
pub(super) fn read_until(
    stream: &mut impl Read,
    within: Duration,
    done: impl Fn(&str) -> bool,
) -> String {
    let start = Instant::now();
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    while !done(&text(&data)) && start.elapsed() < within {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buffer[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    text(&data)
}

/// What one probe saw, gathered before any assertion so a red test reports
/// every fact, and the worker is always stopped.
#[derive(Debug)]
pub(super) struct Observation {
    /// The head of the first request as backend A received it.
    pub(super) a_first_request: String,
    /// The client's first read after A answered: the status line to check.
    pub(super) client_first: String,
    /// Everything A received on that connection after it answered.
    pub(super) a_after_answer: String,
    /// Whether A read the end of that connection: Sōzu closed it rather
    /// than return it to the keep-alive pool.
    pub(super) a_closed: bool,
    /// What A received on any further connection.
    pub(super) a_other_connection: String,
    /// What backend B received, if anything.
    pub(super) b_received: String,
    /// Everything else the client read.
    pub(super) client_rest: String,
    /// `http.backend.unsolicited_upgrade`, sampled once the client has read
    /// its answer (the increment happens in the pass that answers it).
    pub(super) refusals: i64,
    /// Whether the worker stopped cleanly.
    pub(super) stopped: bool,
}

impl Observation {
    /// Every byte backend A received, first request head included, so a
    /// second request forwarded before the answer counts too.
    pub(super) fn a_all(&self) -> String {
        format!(
            "{}{}{}",
            self.a_first_request, self.a_after_answer, self.a_other_connection
        )
    }
}

/// Send `first` (routed to A); A answers `a_answer`; then send `second` (in
/// the same write when `single_write`). Records what each side saw.
pub(super) fn probe(
    label: &str,
    front: Front,
    routes: [Route; 2],
    first: &str,
    second: &str,
    single_write: bool,
    a_answer: &str,
) -> Observation {
    let front_address = create_local_address();
    let mut worker = spawn_worker(label, front, front_address, &routes);
    let mut backend_a = SyncBackend::new(format!("{label}-A"), routes[0].back, a_answer);
    backend_a.connect();
    let mut backend_b = SyncBackend::new(format!("{label}-B"), routes[1].back, B_RESPONSE);
    backend_b.connect();

    let mut client = connect_client(front, front_address);
    let opening = if single_write {
        format!("{first}{second}")
    } else {
        first.to_owned()
    };
    client
        .write_all(opening.as_bytes())
        .and_then(|()| client.flush())
        .expect("write the first request");

    assert!(
        accept_within(&mut backend_a, 0, ARRIVAL),
        "{label}: premise failed — backend A never received a connection for the first request"
    );
    let a_first_request = text(&read_until_header_end(
        backend_stream(&mut backend_a, 0),
        ARRIVAL,
    ));
    let first_line = first.lines().next().unwrap_or_default();
    assert!(
        a_first_request.starts_with(first_line),
        "{label}: premise failed — backend A did not receive the first request: {a_first_request:?}"
    );

    backend_stream(&mut backend_a, 0)
        .write_all(a_answer.as_bytes())
        .expect("backend A answers");
    let client_first = text(&read_until_header_end(&mut client, ARRIVAL));

    if !single_write {
        // After a refused 101 sozu may close the connection: a failed write
        // is an outcome, not a harness error.
        let written = client
            .write_all(second.as_bytes())
            .and_then(|()| client.flush());
        println!("{label}: second request written: {written:?}");
    }

    let (a_after_answer, a_closed) = read_to_eof(backend_stream(&mut backend_a, 0), WINDOW);
    let a_after_answer = text(&a_after_answer);
    let a_other_connection = if backend_a.accept(1) {
        text(&read_all_available(
            backend_stream(&mut backend_a, 1),
            WINDOW,
        ))
    } else {
        String::new()
    };
    let b_received = if accept_within(&mut backend_b, 0, WINDOW) {
        let received = text(&read_until_header_end(
            backend_stream(&mut backend_b, 0),
            ARRIVAL,
        ));
        backend_b.send(0);
        received
    } else {
        String::new()
    };
    let client_rest = text(&read_all_available(&mut client, WINDOW));
    let refusals = query_proxy_count(&mut worker, names::http::BACKEND_UNSOLICITED_UPGRADE);

    // Close every socket before stopping, so a live tunnel cannot hold the
    // soft stop.
    drop(client);
    drop(backend_a);
    drop(backend_b);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let observation = Observation {
        a_first_request,
        client_first,
        a_after_answer,
        a_closed,
        a_other_connection,
        b_received,
        client_rest,
        refusals,
        stopped,
    };
    println!("{label}: {observation:#?}");
    observation
}

/// The assertions every unsolicited-101 probe shares: backend A never sees
/// the second request, the client is never switched, the 101 is answered as
/// the invalid response it is, the refusal is counted exactly once, and the
/// connection to A, whose protocol state is now unknown, is closed rather
/// than pooled.
pub(super) fn assert_refused(label: &str, observation: &Observation) {
    assert!(
        !observation.a_all().contains(MARKER),
        "{label}: HIJACK — backend A, which answered a 101 nobody asked for, received the \
         client's next request: {:?}",
        observation.a_all()
    );
    assert!(
        !observation.client_first.starts_with("HTTP/1.1 101"),
        "{label}: the client was switched to a tunnel by a 101 it never asked for: {:?}",
        observation.client_first
    );
    assert!(
        observation.client_first.starts_with("HTTP/1.1 502 "),
        "{label}: an unsolicited 101 is an invalid response, expected a 502, got {:?}",
        observation.client_first
    );
    assert_eq!(
        observation.refusals,
        1,
        "{label}: the refusal must be counted once in {}",
        names::http::BACKEND_UNSOLICITED_UPGRADE
    );
    assert!(
        observation.a_closed,
        "{label}: the backend connection that answered the unsolicited 101 must be closed, \
         not pooled"
    );
    assert!(
        observation.stopped,
        "{label}: the worker did not stop cleanly"
    );
}

/// Two clusters on two hostnames of one listener.
pub(super) fn cross_host_routes() -> [Route; 2] {
    [
        Route {
            cluster: "cluster_a",
            hostname: "a.test",
            path: "/",
            back: create_local_address(),
            request_edits: &[],
        },
        Route {
            cluster: "cluster_b",
            hostname: "b.test",
            path: "/",
            back: create_local_address(),
            request_edits: &[],
        },
    ]
}

const CROSS_HOST_FIRST: &str = "GET /plain HTTP/1.1\r\nHost: a.test\r\n\r\n";
pub(super) const CROSS_HOST_SECOND: &str =
    "GET /victim-path HTTP/1.1\r\nHost: b.test\r\nCookie: session=victim-secret\r\n\r\n";

/// A plain GET to a.test, answered 101 by backend A, must not capture the
/// connection: the next request, for b.test, must not reach A.
#[test]
fn test_unsolicited_101_cross_host_does_not_capture_the_connection() {
    let label = "UNSOLICITED-101-CROSS-HOST";
    let observation = probe(
        label,
        Front::Http,
        cross_host_routes(),
        CROSS_HOST_FIRST,
        CROSS_HOST_SECOND,
        false,
        BARE_101,
    );
    assert_refused(label, &observation);
}

/// The same hijack with both requests in one client write: the second
/// request already sits in the frontend buffer when the 101 arrives, and
/// `HttpSession::upgrade_mux` hands that buffer to the `Pipe`.
#[test]
fn test_unsolicited_101_cross_host_single_write_does_not_capture_the_connection() {
    let label = "UNSOLICITED-101-CROSS-HOST-ONE-WRITE";
    let observation = probe(
        label,
        Front::Http,
        cross_host_routes(),
        CROSS_HOST_FIRST,
        CROSS_HOST_SECOND,
        true,
        BARE_101,
    );
    assert_refused(label, &observation);
}

/// Two clusters on two path prefixes of one hostname.
pub(super) fn path_routes(hostname: &'static str) -> [Route; 2] {
    [
        Route {
            cluster: "cluster_x",
            hostname,
            path: "/x",
            back: create_local_address(),
            request_edits: &[],
        },
        Route {
            cluster: "cluster_y",
            hostname,
            path: "/y",
            back: create_local_address(),
            request_edits: &[],
        },
    ]
}

const PATH_FIRST: &str = "GET /x/plain HTTP/1.1\r\nHost: a.test\r\n\r\n";
const PATH_SECOND: &str =
    "GET /y/victim-path HTTP/1.1\r\nHost: a.test\r\nCookie: session=victim-secret\r\n\r\n";

/// Same hostname, path-routed clusters: a.test/x answers 101 to a plain GET,
/// and the next request, for a.test/y, must not reach the /x backend.
#[test]
fn test_unsolicited_101_path_routed_does_not_capture_the_connection() {
    let label = "UNSOLICITED-101-PATH";
    let observation = probe(
        label,
        Front::Http,
        path_routes("a.test"),
        PATH_FIRST,
        PATH_SECOND,
        false,
        BARE_101,
    );
    assert_refused(label, &observation);
}

#[test]
fn test_unsolicited_101_path_routed_single_write_does_not_capture_the_connection() {
    let label = "UNSOLICITED-101-PATH-ONE-WRITE";
    let observation = probe(
        label,
        Front::Http,
        path_routes("a.test"),
        PATH_FIRST,
        PATH_SECOND,
        true,
        BARE_101,
    );
    assert_refused(label, &observation);
}

const TLS_FIRST: &str = "GET /x/plain HTTP/1.1\r\nHost: localhost\r\n\r\n";
pub(super) const TLS_SECOND: &str =
    "GET /y/victim-path HTTP/1.1\r\nHost: localhost\r\nCookie: session=victim-secret\r\n\r\n";

/// The HTTPS listener (`HttpsSession::upgrade_mux`). SNI and `Host` are both
/// `localhost` — the test certificate's only name, and `strict_sni_binding`
/// defaults to true — so the two clusters are path-routed.
#[test]
fn test_unsolicited_101_over_tls_does_not_capture_the_connection() {
    let label = "UNSOLICITED-101-TLS";
    let observation = probe(
        label,
        Front::Https,
        path_routes("localhost"),
        TLS_FIRST,
        TLS_SECOND,
        false,
        BARE_101,
    );
    assert_refused(label, &observation);
}

#[test]
fn test_unsolicited_101_over_tls_single_write_does_not_capture_the_connection() {
    let label = "UNSOLICITED-101-TLS-ONE-WRITE";
    let observation = probe(
        label,
        Front::Https,
        path_routes("localhost"),
        TLS_FIRST,
        TLS_SECOND,
        true,
        BARE_101,
    );
    assert_refused(label, &observation);
}

/// `Upgrade: websocket` without the `upgrade` option in `Connection` asks for
/// nothing (RFC 9110 §7.6.1, §7.8): a WebSocket-shaped 101 to it must be
/// refused like any other unsolicited one.
#[test]
fn test_101_to_an_upgrade_field_not_nominated_by_connection_is_refused() {
    let label = "UNSOLICITED-101-UPGRADE-WITHOUT-CONNECTION-TOKEN";
    let observation = probe(
        label,
        Front::Http,
        cross_host_routes(),
        "GET /plain HTTP/1.1\r\nHost: a.test\r\nUpgrade: websocket\r\nConnection: keep-alive\r\n\r\n",
        CROSS_HOST_SECOND,
        false,
        WEBSOCKET_101,
    );
    assert_refused(label, &observation);
}

/// `Connection: Upgrade` without an `Upgrade` field names no protocol to
/// switch to: a 101 to it is unsolicited too.
#[test]
fn test_101_to_a_connection_upgrade_without_upgrade_field_is_refused() {
    let label = "UNSOLICITED-101-CONNECTION-TOKEN-WITHOUT-UPGRADE";
    let observation = probe(
        label,
        Front::Http,
        cross_host_routes(),
        "GET /plain HTTP/1.1\r\nHost: a.test\r\nConnection: Upgrade\r\n\r\n",
        CROSS_HOST_SECOND,
        false,
        WEBSOCKET_101,
    );
    assert_refused(label, &observation);
}

// =========================================================================
// Guards: a requested upgrade still tunnels (green before and after a fix)
// =========================================================================

/// Bytes the client sends once tunnelled; they must reach backend A.
pub(super) const TUNNEL_PAYLOAD: &str = "tunnel-payload-from-client";

/// A WebSocket upgrade whose `Connection` field nominates `upgrade` in
/// `connection` form, through the two-cluster harness: the client gets the
/// 101 and its next bytes reach backend A raw.
fn assert_requested_upgrade_tunnels(label: &str, front: Front, connection: &str) {
    let (routes, host) = match front {
        Front::Http => (cross_host_routes(), "a.test"),
        Front::Https => (path_routes("localhost"), "localhost"),
    };
    let path = match front {
        Front::Http => "/ws",
        Front::Https => "/x/ws",
    };
    let first = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: {connection}\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    let observation = probe(
        label,
        front,
        routes,
        &first,
        TUNNEL_PAYLOAD,
        false,
        WEBSOCKET_101,
    );
    assert!(
        observation
            .a_first_request
            .to_ascii_lowercase()
            .contains("upgrade: websocket"),
        "{label}: the Upgrade field was not forwarded to the backend: {:?}",
        observation.a_first_request
    );
    assert!(
        observation
            .client_first
            .starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{label}: a requested upgrade must reach the client, got {:?}",
        observation.client_first
    );
    assert!(
        observation.a_after_answer.contains(TUNNEL_PAYLOAD),
        "{label}: the tunnel must carry the client's bytes to backend A, got {:?}",
        observation.a_after_answer
    );
    assert!(
        observation.b_received.is_empty(),
        "{label}: tunnelled bytes must never be routed to backend B, got {:?}",
        observation.b_received
    );
    assert_eq!(
        observation.refusals, 0,
        "{label}: a requested upgrade is never counted as unsolicited"
    );
    assert!(
        observation.stopped,
        "{label}: the worker did not stop cleanly"
    );
}

#[test]
fn test_requested_upgrade_still_tunnels() {
    for (label, connection) in [
        ("REQUESTED-UPGRADE-PLAIN", "Upgrade"),
        ("REQUESTED-UPGRADE-TOKEN-LIST", "keep-alive, Upgrade"),
        ("REQUESTED-UPGRADE-CASE-AND-OWS", "KEEP-ALIVE ,  upgrade"),
    ] {
        assert_requested_upgrade_tunnels(label, Front::Http, connection);
    }
}

#[test]
fn test_requested_upgrade_over_tls_still_tunnels() {
    assert_requested_upgrade_tunnels("REQUESTED-UPGRADE-TLS", Front::Https, "keep-alive, Upgrade");
}

// =========================================================================
// A 101 head that reaches Sōzu in pieces
// =========================================================================

/// A 101 head cut inside its fields: the status line and one field, without
/// the blank line that ends the head.
const PARTIAL_101: &str = "HTTP/1.1 101 Switching Protocols\r\nX-A: 1\r\n";

/// A complete interim response a backend may send before its final one.
const EARLY_HINTS_103: &str = "HTTP/1.1 103 Early Hints\r\nLink: </style.css>; rel=preload\r\n\r\n";

/// What backend A does after its first write.
#[derive(Clone, Copy, Debug)]
enum Then {
    /// Writes these bytes, which complete the head it began.
    Writes(&'static str),
    /// Closes the connection with the 101 head still incomplete.
    Closes,
    /// Nothing: the first write held a complete head already.
    Nothing,
}

/// What one split-head probe saw.
#[derive(Debug)]
struct SplitObservation {
    /// `back_bytes_in` once Sōzu had read the first write, and the value the
    /// sequencing gate waited for.
    back_bytes_in: i64,
    expected_back_bytes_in: i64,
    /// Everything the client read, until EOF or the window elapsed.
    client: String,
    /// `http.backend.unsolicited_upgrade` once the client read its answer.
    refusals: i64,
    /// Whether backend A read the end of its connection.
    a_closed: bool,
    stopped: bool,
}

/// `request` to backend A, which answers `first_write`, waits until Sōzu
/// has read exactly those bytes, then does `then`.
///
/// The wait is what makes the probe discriminate. `ConnectionH1::handle_read`
/// (`crates/lib/src/protocol/mux/h1.rs`) counts every backend socket read in
/// `back_bytes_in` as it happens, partial heads included, so reaching
/// `baseline + first_write.len()` proves Sōzu parsed the head it holds while
/// that head was still incomplete. Writing the rest without that gate lets
/// the kernel deliver both writes to one read, where the head is complete
/// and the probe passes whatever Sōzu does with a partial one. An overshoot
/// fails the probe: something else would be feeding the counter.
fn split_head_probe(label: &str, request: &str, first_write: &str, then: Then) -> SplitObservation {
    let routes = cross_host_routes();
    let front_address = create_local_address();
    let mut worker = spawn_worker(label, Front::Http, front_address, &routes[..1]);
    let mut backend_a = SyncBackend::new(format!("{label}-A"), routes[0].back, BARE_101);
    backend_a.connect();

    let mut client = connect_client(Front::Http, front_address);
    client
        .write_all(request.as_bytes())
        .and_then(|()| client.flush())
        .expect("write the request");
    assert!(
        accept_within(&mut backend_a, 0, ARRIVAL),
        "{label}: premise failed — backend A never received a connection"
    );
    let forwarded = text(&read_until_header_end(
        backend_stream(&mut backend_a, 0),
        ARRIVAL,
    ));
    let request_line = request.lines().next().unwrap_or_default();
    assert!(
        forwarded.starts_with(request_line),
        "{label}: premise failed — backend A did not receive the request: {forwarded:?}"
    );

    let baseline = query_proxy_count(&mut worker, names::backend::BACK_BYTES_IN);
    let expected_back_bytes_in = baseline + first_write.len() as i64;
    backend_stream(&mut backend_a, 0)
        .write_all(first_write.as_bytes())
        .expect("backend A writes the first part");
    let start = Instant::now();
    let mut back_bytes_in = query_proxy_count(&mut worker, names::backend::BACK_BYTES_IN);
    while back_bytes_in < expected_back_bytes_in && start.elapsed() < ARRIVAL {
        // Polling interval of the gate above, not the sequencing itself.
        std::thread::sleep(Duration::from_millis(10));
        back_bytes_in = query_proxy_count(&mut worker, names::backend::BACK_BYTES_IN);
    }

    match then {
        Then::Writes(rest) => backend_stream(&mut backend_a, 0)
            .write_all(rest.as_bytes())
            .expect("backend A completes the head"),
        Then::Closes => {
            backend_a.close(0);
        }
        Then::Nothing => {}
    }
    let (client_bytes, _) = read_to_eof(&mut client, WINDOW);
    let refusals = query_proxy_count(&mut worker, names::http::BACKEND_UNSOLICITED_UPGRADE);
    let (_, a_closed) = read_to_eof(backend_stream(&mut backend_a, 0), WINDOW);

    drop(client);
    drop(backend_a);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let observation = SplitObservation {
        back_bytes_in,
        expected_back_bytes_in,
        client: text(&client_bytes),
        refusals,
        a_closed,
        stopped,
    };
    println!("{label}: {observation:#?}");
    observation
}

/// The client must read `interim` (possibly empty) and then a clean 502,
/// with no byte of the 101 head anywhere: not its status line, not the
/// field that preceded the cut.
fn assert_clean_502_after(label: &str, observation: &SplitObservation, interim: &str) {
    assert_eq!(
        observation.back_bytes_in, observation.expected_back_bytes_in,
        "{label}: sequencing gate — Sōzu must have read exactly the first write before the \
         rest, or the probe proves nothing"
    );
    assert!(
        !observation.client.contains("Switching Protocols") && !observation.client.contains("X-A"),
        "{label}: part of the refused 101 head reached the client: {:?}",
        observation.client
    );
    let Some(after_interim) = observation.client.strip_prefix(interim) else {
        panic!(
            "{label}: the client must first read {interim:?}, got {:?}",
            observation.client
        );
    };
    assert!(
        after_interim.starts_with("HTTP/1.1 502 "),
        "{label}: the client must read a clean 502 status line, got {:?}",
        observation.client
    );
    assert_eq!(
        after_interim.matches("HTTP/1.").count(),
        1,
        "{label}: exactly one final response after the interim ones, got {:?}",
        observation.client
    );
    assert!(
        observation.stopped,
        "{label}: the worker did not stop cleanly"
    );
}

/// A 101 head whose blank line arrives in a later backend write. Sōzu must
/// not hand the client the head it holds before the head is complete: the
/// head is judged only once complete (`HttpContext::on_response_headers`,
/// `crates/lib/src/protocol/kawa_h1/editor.rs`), and a refused 101 whose first
/// bytes already left could not become a 502. The client read the bare
/// partial head and then the end of the connection.
///
/// TO SEE THIS RED: drop the incomplete-head hold of `ConnectionH1::poll_write_target`
/// (`crates/lib/src/protocol/mux/h1.rs`); the early 1xx wake of
/// `ConnectionH1::handle_read` then writes the partial head. The three
/// split-head tests below turn red with it.
#[test]
fn test_a_101_head_split_across_two_backend_writes_never_reaches_the_client() {
    let label = "UNSOLICITED-101-SPLIT-HEAD";
    let observation = split_head_probe(label, CROSS_HOST_FIRST, PARTIAL_101, Then::Writes("\r\n"));
    assert_clean_502_after(label, &observation, "");
    assert_eq!(
        observation.refusals, 1,
        "{label}: the completed head is refused, once"
    );
    assert!(
        observation.a_closed,
        "{label}: the backend connection must be closed, not pooled"
    );
}

/// The same partial head, then the backend closes. The head never
/// completes, so it is never judged and never counted as a refusal; the
/// stream ends with a dead backend, which is a 502 because no byte of the
/// response reached the client.
#[test]
fn test_a_101_head_cut_by_a_backend_close_never_reaches_the_client() {
    let label = "UNSOLICITED-101-HEAD-THEN-CLOSE";
    let observation = split_head_probe(label, CROSS_HOST_FIRST, PARTIAL_101, Then::Closes);
    assert_clean_502_after(label, &observation, "");
    assert_eq!(
        observation.refusals, 0,
        "{label}: an incomplete head is never judged as a 101"
    );
}

/// An interim response, then a partial 101 in the same backend write. The
/// 103 is forwarded and cleared (`ConnectionH1::handle_write`), the partial 101
/// left behind it is parsed from the buffer, and must still wait for its
/// blank line.
#[test]
fn test_a_101_head_split_behind_an_interim_response_never_reaches_the_client() {
    let label = "UNSOLICITED-101-SPLIT-HEAD-AFTER-103";
    let observation = split_head_probe(
        label,
        CROSS_HOST_FIRST,
        &format!("{EARLY_HINTS_103}{PARTIAL_101}"),
        Then::Writes("\r\n"),
    );
    let interim = observation
        .client
        .split_inclusive("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .to_owned();
    assert!(
        interim.starts_with("HTTP/1.1 103 Early Hints\r\n"),
        "{label}: the interim response must be forwarded, got {:?}",
        observation.client
    );
    assert_clean_502_after(label, &observation, &interim);
    assert_eq!(
        observation.refusals, 1,
        "{label}: the completed head is refused, once"
    );
}

/// An interim response already forwarded, then a complete unsolicited 101.
/// The 101 is refused with a 502 that follows the 103 as the final response:
/// clearing the forwarded 103 (`kawa::Kawa::clear`) also clears what the
/// stream had consumed of it, so the refusal is a fresh answer, not a cut.
#[test]
fn test_an_unsolicited_101_after_an_interim_response_is_answered_502() {
    let label = "UNSOLICITED-101-AFTER-103";
    let observation = split_head_probe(
        label,
        CROSS_HOST_FIRST,
        &format!("{EARLY_HINTS_103}{BARE_101}"),
        Then::Nothing,
    );
    let interim = observation
        .client
        .split_inclusive("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .to_owned();
    assert!(
        interim.starts_with("HTTP/1.1 103 Early Hints\r\n"),
        "{label}: the interim response must be forwarded, got {:?}",
        observation.client
    );
    assert_clean_502_after(label, &observation, &interim);
    assert_eq!(observation.refusals, 1, "{label}: refused once");
    assert!(
        observation.a_closed,
        "{label}: the backend connection must be closed, not pooled"
    );
}

/// The positive space of the split-head gate: a head held back while
/// incomplete is released whole once it completes. An interim response,
/// then a final 200 whose head is cut after one field, then the rest of it
/// and its body: the client reads the 103 and the whole 200.
#[test]
fn test_a_split_final_head_behind_an_interim_response_is_released_whole() {
    let label = "SPLIT-200-HEAD-AFTER-103";
    let observation = split_head_probe(
        label,
        CROSS_HOST_FIRST,
        &format!("{EARLY_HINTS_103}HTTP/1.1 200 OK\r\nContent-Length: 2\r\n"),
        Then::Writes("X-B: 2\r\n\r\nok"),
    );
    assert_eq!(
        observation.back_bytes_in, observation.expected_back_bytes_in,
        "{label}: sequencing gate — Sōzu must have read exactly the first write before the rest"
    );
    let mut responses = observation.client.split_inclusive("\r\n\r\n");
    let interim = responses.next().unwrap_or_default();
    let final_head = responses.next().unwrap_or_default();
    assert!(
        interim.starts_with("HTTP/1.1 103 Early Hints\r\n"),
        "{label}: the interim response must be forwarded, got {:?}",
        observation.client
    );
    assert!(
        final_head.starts_with("HTTP/1.1 200 OK\r\n") && final_head.contains("X-B: 2\r\n"),
        "{label}: the final head must be forwarded whole once complete, got {:?}",
        observation.client
    );
    assert!(
        observation.client.ends_with("\r\n\r\nok"),
        "{label}: the body must follow the head, got {:?}",
        observation.client
    );
    assert_eq!(observation.refusals, 0, "{label}: nothing is refused");
    assert!(
        observation.stopped,
        "{label}: the worker did not stop cleanly"
    );
}

/// A requested upgrade whose 101 head arrives in two backend writes is
/// released whole and still switches the connection: the client reads the
/// complete 101, and nothing is refused.
#[test]
fn test_a_split_101_head_to_an_upgrade_request_is_released_whole() {
    let label = "SPLIT-REQUESTED-101-HEAD";
    let observation = split_head_probe(
        label,
        UPGRADE_REQUEST,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n",
        Then::Writes("Connection: Upgrade\r\n\r\n"),
    );
    assert_eq!(
        observation.back_bytes_in, observation.expected_back_bytes_in,
        "{label}: sequencing gate — Sōzu must have read exactly the first write before the rest"
    );
    assert!(
        observation
            .client
            .starts_with("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n")
            && observation.client.ends_with("\r\n\r\n")
            && observation.client.matches("HTTP/1.").count() == 1,
        "{label}: the requested 101 must reach the client whole, got {:?}",
        observation.client
    );
    assert_eq!(
        observation.refusals, 0,
        "{label}: a requested upgrade is not refused"
    );
    assert!(
        observation.stopped,
        "{label}: the worker did not stop cleanly"
    );
}

// =========================================================================
// One request's upgrade never licenses another's 101
// =========================================================================

const OK_RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
const PLAIN_REQUEST: &str = "GET /plain HTTP/1.1\r\nHost: a.test\r\n\r\n";
const UPGRADE_REQUEST: &str = "GET /ws HTTP/1.1\r\nHost: a.test\r\nUpgrade: websocket\r\n\
     Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
     Sec-WebSocket-Version: 13\r\n\r\n";

/// Wait for the next request head on `backend`, on the kept-alive
/// connection 0 or on a new connection `next_id`, whichever Sōzu uses.
fn await_next_request(
    backend: &mut SyncBackend,
    next_id: usize,
    within: Duration,
) -> Option<(usize, String)> {
    let start = Instant::now();
    let mut pooled = Vec::new();
    let mut buffer = [0u8; 4096];
    while start.elapsed() < within {
        // Connection 0 reads for at most `EVENT_BUDGET`, `accept` waits as long.
        if let Ok(n) = backend_stream(backend, 0).read(&mut buffer)
            && n > 0
        {
            pooled.extend_from_slice(&buffer[..n]);
            if text(&pooled).contains("\r\n\r\n") {
                return Some((0, text(&pooled)));
            }
            continue;
        }
        if backend.accept(next_id) {
            let head = read_until_header_end(backend_stream(backend, next_id), ARRIVAL);
            return Some((next_id, text(&head)));
        }
    }
    None
}

/// An upgrade request answered 200, then a plain request on the same client
/// connection answered 101. The second request asked for nothing, so its
/// 101 is refused: `HttpContext::reset` clears `upgrade_requested` between
/// the two requests (`crates/lib/src/protocol/kawa_h1/editor.rs`).
#[test]
fn test_a_101_to_a_plain_request_after_an_upgrade_request_answered_200_is_refused() {
    let label = "UNSOLICITED-101-AFTER-UPGRADE-REQUEST-ANSWERED-200";
    let routes = cross_host_routes();
    let front_address = create_local_address();
    let mut worker = spawn_worker(label, Front::Http, front_address, &routes[..1]);
    let mut backend = SyncBackend::new(format!("{label}-A"), routes[0].back, OK_RESPONSE);
    backend.connect();

    let mut client = connect_client(Front::Http, front_address);
    client
        .write_all(UPGRADE_REQUEST.as_bytes())
        .and_then(|()| client.flush())
        .expect("write the upgrade request");
    assert!(
        accept_within(&mut backend, 0, ARRIVAL),
        "{label}: premise failed — the backend never received a connection"
    );
    let first_request = text(&read_until_header_end(
        backend_stream(&mut backend, 0),
        ARRIVAL,
    ));
    backend_stream(&mut backend, 0)
        .write_all(OK_RESPONSE.as_bytes())
        .expect("the backend answers 200");
    let first_answer = read_until(&mut client, ARRIVAL, |t| t.ends_with("\r\n\r\nok"));

    client
        .write_all(PLAIN_REQUEST.as_bytes())
        .and_then(|()| client.flush())
        .expect("write the plain request");
    let second_request = await_next_request(&mut backend, 1, ARRIVAL);
    if let Some((id, _)) = &second_request {
        backend_stream(&mut backend, *id)
            .write_all(BARE_101.as_bytes())
            .expect("the backend answers 101");
    }
    let second_answer = read_until(&mut client, ARRIVAL, |t| t.contains("\r\n\r\n"));
    let refusals = query_proxy_count(&mut worker, names::http::BACKEND_UNSOLICITED_UPGRADE);

    drop(client);
    drop(backend);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!(
        "{label}: first_request={first_request:?} first_answer={first_answer:?} \
         second_request={second_request:?} second_answer={second_answer:?} refusals={refusals}"
    );

    assert!(
        first_request
            .to_ascii_lowercase()
            .contains("upgrade: websocket"),
        "{label}: premise failed — the first request must ask for the upgrade: {first_request:?}"
    );
    assert!(
        first_answer.starts_with("HTTP/1.1 200 "),
        "{label}: premise failed — the first request must be answered 200: {first_answer:?}"
    );
    let Some((_, second_request)) = second_request else {
        panic!("{label}: premise failed — the plain request never reached the backend");
    };
    assert!(
        second_request.starts_with("GET /plain HTTP/1.1\r\n"),
        "{label}: premise failed — the backend did not receive the plain request: \
         {second_request:?}"
    );
    assert!(
        second_answer.starts_with("HTTP/1.1 502 "),
        "{label}: the plain request asked for no upgrade, its 101 must be refused, got \
         {second_answer:?}"
    );
    assert_eq!(refusals, 1, "{label}: refused once");
    assert!(stopped, "{label}: the worker did not stop cleanly");
}

/// A plain request and a WebSocket upgrade pipelined in one client write:
/// the second request's own upgrade still tunnels once the first is
/// answered, and the tunnel carries the client's next bytes.
#[test]
fn test_a_websocket_upgrade_pipelined_behind_a_plain_request_still_tunnels() {
    let label = "REQUESTED-UPGRADE-PIPELINED-BEHIND-PLAIN";
    let routes = cross_host_routes();
    let front_address = create_local_address();
    let mut worker = spawn_worker(label, Front::Http, front_address, &routes[..1]);
    let mut backend = SyncBackend::new(format!("{label}-A"), routes[0].back, OK_RESPONSE);
    backend.connect();

    let mut client = connect_client(Front::Http, front_address);
    client
        .write_all(format!("{PLAIN_REQUEST}{UPGRADE_REQUEST}").as_bytes())
        .and_then(|()| client.flush())
        .expect("write both requests");
    assert!(
        accept_within(&mut backend, 0, ARRIVAL),
        "{label}: premise failed — the backend never received a connection"
    );
    let first_request = text(&read_until_header_end(
        backend_stream(&mut backend, 0),
        ARRIVAL,
    ));
    backend_stream(&mut backend, 0)
        .write_all(OK_RESPONSE.as_bytes())
        .expect("the backend answers 200");
    let first_answer = read_until(&mut client, ARRIVAL, |t| t.ends_with("\r\n\r\nok"));

    let second_request = await_next_request(&mut backend, 1, ARRIVAL);
    let mut tunnelled = String::new();
    let mut second_answer = String::new();
    if let Some((id, _)) = &second_request {
        backend_stream(&mut backend, *id)
            .write_all(WEBSOCKET_101.as_bytes())
            .expect("the backend answers 101");
        second_answer = read_until(&mut client, ARRIVAL, |t| t.contains("\r\n\r\n"));
        let written = client
            .write_all(TUNNEL_PAYLOAD.as_bytes())
            .and_then(|()| client.flush());
        println!("{label}: tunnel payload written: {written:?}");
        tunnelled = read_until(backend_stream(&mut backend, *id), ARRIVAL, |t| {
            t.contains(TUNNEL_PAYLOAD)
        });
    }
    let refusals = query_proxy_count(&mut worker, names::http::BACKEND_UNSOLICITED_UPGRADE);

    drop(client);
    drop(backend);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!(
        "{label}: first_request={first_request:?} first_answer={first_answer:?} \
         second_request={second_request:?} second_answer={second_answer:?} \
         tunnelled={tunnelled:?} refusals={refusals}"
    );

    assert!(
        first_request.starts_with("GET /plain HTTP/1.1\r\n"),
        "{label}: premise failed — the plain request must be forwarded first: {first_request:?}"
    );
    assert!(
        first_answer.starts_with("HTTP/1.1 200 "),
        "{label}: premise failed — the plain request must be answered 200: {first_answer:?}"
    );
    let Some((_, second_request)) = second_request else {
        panic!("{label}: premise failed — the upgrade request never reached the backend");
    };
    assert!(
        second_request.starts_with("GET /ws HTTP/1.1\r\n")
            && second_request
                .to_ascii_lowercase()
                .contains("upgrade: websocket"),
        "{label}: premise failed — the backend did not receive the upgrade request: \
         {second_request:?}"
    );
    assert!(
        second_answer.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{label}: the pipelined upgrade request asked for the switch, got {second_answer:?}"
    );
    assert!(
        tunnelled.contains(TUNNEL_PAYLOAD),
        "{label}: the tunnel must carry the client's bytes to the backend, got {tunnelled:?}"
    );
    assert_eq!(
        refusals, 0,
        "{label}: a requested upgrade is never counted as unsolicited"
    );
    assert!(stopped, "{label}: the worker did not stop cleanly");
}

// =========================================================================
// H2 client, H1 backend
// =========================================================================

/// Read the frames sozu sends until stream 1 ends, is reset, the session is
/// torn down, or `timeout` elapses.
fn read_h2_frames_until_stream_1_settles(
    tls: &mut rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    timeout: Duration,
) -> Vec<(u8, u8, u32, Vec<u8>)> {
    tls.sock
        .set_read_timeout(Some(Duration::from_millis(50)))
        .expect("set read timeout");
    let start = Instant::now();
    let mut raw = Vec::new();
    let mut buffer = vec![0u8; 16_384];
    loop {
        let frames = parse_h2_frames(&raw);
        let settled = frames.iter().any(|(kind, flags, id, _)| {
            *kind == H2_FRAME_GOAWAY
                || (*id == 1 && *kind == H2_FRAME_RST_STREAM)
                || (*id == 1
                    && (*kind == H2_FRAME_HEADERS || *kind == H2_FRAME_DATA)
                    && flags & H2_FLAG_END_STREAM != 0)
        });
        if settled || start.elapsed() >= timeout {
            return frames;
        }
        match tls.read(&mut buffer) {
            Ok(0) => return parse_h2_frames(&raw),
            Ok(n) => raw.extend_from_slice(&buffer[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return parse_h2_frames(&raw),
        }
    }
}

/// Bytes the H1 backend writes after its 101, as it would in a tunnel.
const H2_TUNNEL_BYTES: &str = "tunnel-bytes-from-backend";

/// An H2 client's GET reaches an H1 backend that answers 101. HTTP/2 has no
/// 101 (RFC 9113 §8.6), and an H2 request cannot carry `Upgrade` (§8.2.2),
/// so the client must never see `:status 101` on its stream. The 101 fails
/// the backend parse (`HttpContext::on_response_headers`,
/// `crates/lib/src/protocol/kawa_h1/editor.rs`) before any byte of it is converted,
/// so the request is answered 502.
#[test]
fn test_h2_client_never_receives_a_101_from_an_h1_backend() {
    let label = "UNSOLICITED-101-H2-CLIENT";
    let (mut worker, front_port, _) = setup_h2_listener_only(label);
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();
    let mut backend = SyncBackend::new(format!("{label}-A"), back_address, BARE_101);
    backend.connect();

    let front: SocketAddr = format!("127.0.0.1:{front_port}")
        .parse()
        .expect("a front address parses");
    let mut tls = raw_h2_connection(front);
    h2_handshake(&mut tls);
    let block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, len 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    tls.write_all(&H2Frame::headers(1, block, true, true).encode())
        .and_then(|()| tls.flush())
        .expect("send the request HEADERS");

    assert!(
        accept_within(&mut backend, 0, ARRIVAL),
        "{label}: premise failed — the H1 backend never received the request"
    );
    let forwarded = text(&read_until_header_end(
        backend_stream(&mut backend, 0),
        ARRIVAL,
    ));
    assert!(
        forwarded.starts_with("GET / HTTP/1.1\r\n"),
        "{label}: premise failed — the backend did not receive the request: {forwarded:?}"
    );
    backend_stream(&mut backend, 0)
        .write_all(BARE_101.as_bytes())
        .expect("the backend answers");
    // Raw bytes the backend would speak in a tunnel.
    backend_stream(&mut backend, 0)
        .write_all(H2_TUNNEL_BYTES.as_bytes())
        .expect("the backend writes tunnel bytes");

    let frames = read_h2_frames_until_stream_1_settles(&mut tls, ARRIVAL);
    let got_101 = stream_status_matches(&frames, 1, 101);
    let got_502 = stream_status_matches(&frames, 1, 502);
    let reset = frames
        .iter()
        .any(|(kind, _, id, _)| *kind == H2_FRAME_RST_STREAM && *id == 1);
    let goaway = frames
        .iter()
        .any(|(kind, _, _, _)| *kind == H2_FRAME_GOAWAY);
    let statuses: Vec<Option<u16>> = frames
        .iter()
        .filter(|(kind, _, id, _)| *kind == H2_FRAME_HEADERS && *id == 1)
        .map(|(_, _, _, payload)| decode_status(payload))
        .collect();
    let data: Vec<u8> = frames
        .iter()
        .filter(|(kind, _, id, _)| *kind == H2_FRAME_DATA && *id == 1)
        .flat_map(|(_, _, _, payload)| payload.iter().copied())
        .collect();
    let tunnel_leaked = text(&data).contains(H2_TUNNEL_BYTES);
    let summary: Vec<(u8, u8, u32, usize)> = frames
        .iter()
        .map(|(kind, flags, id, payload)| (*kind, *flags, *id, payload.len()))
        .collect();
    drop(tls);
    drop(backend);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!(
        "{label}: stopped={stopped} frames (type, flags, stream, len) = {summary:?}, got_101={got_101} \
         got_502={got_502} reset={reset} goaway={goaway} statuses={statuses:?} \
         tunnel_leaked={tunnel_leaked} data={:?}",
        text(&data)
    );

    assert!(
        !got_101,
        "{label}: an H2 client received :status 101, which HTTP/2 does not have (RFC 9113 §8.6)"
    );
    assert!(
        !tunnel_leaked,
        "{label}: the backend's post-101 bytes reached the H2 client as response data"
    );
    assert!(
        got_502,
        "{label}: the request must be answered 502, got {summary:?} (reset={reset}, \
         goaway={goaway})"
    );
    assert!(stopped, "{label}: the worker did not stop cleanly");
}
