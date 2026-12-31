//! A peer's `Connection` options must not let the next hop delete what Sōzu
//! adds.
//!
//! RFC 9110 §7.6.1: an intermediary removes every field a `Connection`
//! option names and removes or replaces `Connection` itself. Forwarded
//! verbatim, a client's `Connection: keep-alive, X-Forwarded-For, Forwarded,
//! X-Real-IP, X-Edge-Verified` reads as Sōzu's own to a compliant next hop
//! (Go's `httputil.ReverseProxy`, Apache `mod_proxy_http`), which deletes
//! those fields as hop-by-hop and rebuilds `X-Forwarded-For` from Sōzu's
//! address alone: the application loses the client address Sōzu attested
//! and every header an operator edit added. A backend's `Connection` does
//! the same to `Sozu-Id` and the response edits for a proxy between Sōzu
//! and the client (measured through Go's `httputil.ReverseProxy`), and
//! would to HSTS.
//!
//! `strip_connection_nominated_fields` (`crates/proto/src/protocol/kawa_h1/editor.rs`)
//! now removes the nominated fields before routing and forwards only the
//! options Sōzu acts on itself. Every test here reads the raw head a
//! backend received, or what the client received, on a plain HTTP listener
//! or an HTTPS one, both with `send_x_real_ip`; the HTTPS frontend also
//! sends HSTS. Unit coverage lives beside the strip.
//!
//! ## Test list
//! 1. [`test_h1_client_connection_cannot_nominate_sozus_forwarding_headers`]
//! 2. [`test_h1_backend_connection_cannot_nominate_sozus_response_headers`]
//! 3. [`test_h1_header_predicate_sees_the_fields_the_backend_receives`]
//! 4. [`test_h1_websocket_upgrade_survives_a_dropped_connection_option`]
//! 5. [`test_https_client_connection_cannot_nominate_sozus_forwarding_headers`]
//! 6. [`test_https_backend_connection_cannot_nominate_hsts_or_sozus_headers`]
//! 7. [`test_h2_client_never_receives_a_field_the_backend_connection_nominates`]

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::Arc,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, Header, HeaderMatchKind,
        HeaderPosition, HeaderPredicate, HstsConfig, ListenerType, RequestHttpFrontend,
        request::RequestType,
    },
};

use super::{
    h1_unsolicited_upgrade_tests::WEBSOCKET_101,
    h2_utils::{read_all_available, read_until_header_end},
    tests::create_local_address,
};
use crate::{
    mock::{
        aggregator::SimpleAggregator,
        async_backend::BackendHandle as AsyncBackend,
        https_client::{Verifier, build_h2_client, resolve_request_with_headers},
        sync_backend::Backend as SyncBackend,
    },
    sozu::worker::Worker,
};

/// How long to wait for something that must happen.
const ARRIVAL: Duration = Duration::from_secs(2);

/// The operator's edits on the `edge` frontend: a request header the
/// application trusts and a response header the browser enforces.
const EDGE_EDITS: &[(HeaderPosition, &str, &str)] = &[
    (HeaderPosition::Request, "X-Edge-Verified", "sozu-edge"),
    (HeaderPosition::Response, "X-Frame-Options", "DENY"),
];

/// A plain answer from a backend.
const OK_ANSWER: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

/// A backend answer whose `Connection` names the operator's response edit,
/// HSTS, `Sozu-Id` and a hop-by-hop field of its own.
const NOMINATING_ANSWER: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\
     Connection: keep-alive, X-Frame-Options, Strict-Transport-Security, Sozu-Id, X-Hop\r\n\
     X-Hop: 1\r\n\r\nok";

/// The `Strict-Transport-Security` value of [`hsts`].
const HSTS_VALUE: &str = "max-age=31536000; includeSubDomains";

/// The HSTS policy of every HTTPS frontend here.
fn hsts() -> HstsConfig {
    HstsConfig {
        enabled: Some(true),
        max_age: Some(31_536_000),
        include_subdomains: Some(true),
        preload: None,
        force_replace_backend: None,
    }
}

/// One cluster: a frontend on `hostname`, path prefix `/`, with its header
/// edits and an optional exact header predicate, and one backend.
struct Cluster {
    id: &'static str,
    hostname: &'static str,
    back: SocketAddr,
    predicate: Option<(&'static str, &'static str)>,
    edits: &'static [(HeaderPosition, &'static str, &'static str)],
}

/// A worker with one plain HTTP listener on `front`, `send_x_real_ip` on,
/// and one frontend and backend per cluster.
fn spawn_worker(label: &str, front: SocketAddr, clusters: &[Cluster]) -> Worker {
    let (config, listeners, state) = Worker::empty_http_config(front);
    let mut worker = Worker::start_new_worker_owned(label, config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddHttpListener(
        ListenerBuilder::new_http(front.into())
            .with_send_x_real_ip(true)
            .to_http(None)
            .expect("the HTTP listener config builds"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    add_clusters(&mut worker, front, clusters, false);
    worker
}

/// A worker with one HTTPS listener on `front`, `send_x_real_ip` on, the
/// `localhost` certificate of `crates/lib/assets/`, and one frontend sending HSTS
/// and one backend per cluster.
fn spawn_https_worker(label: &str, front: SocketAddr, clusters: &[Cluster]) -> Worker {
    let (config, listeners, state) = Worker::empty_https_config(front);
    let mut worker = Worker::start_new_worker_owned(label, config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front.into())
            .with_send_x_real_ip(true)
            .to_tls(None)
            .expect("the HTTPS listener config builds"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front.into(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front.into(),
        certificate: CertificateAndKey {
            certificate: include_str!("../../../../lib/assets/local-certificate.pem").to_owned(),
            key: include_str!("../../../../lib/assets/local-key.pem").to_owned(),
            certificate_chain: vec![],
            versions: vec![],
            names: vec![],
        },
        expired_at: None,
    }));
    add_clusters(&mut worker, front, clusters, true);
    worker
}

/// One frontend and backend per cluster, on an HTTPS listener when
/// `https`, whose frontends then also send HSTS.
fn add_clusters(worker: &mut Worker, front: SocketAddr, clusters: &[Cluster], https: bool) {
    for cluster in clusters {
        worker
            .send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(cluster.id)));
        let frontend = RequestHttpFrontend {
            hostname: cluster.hostname.to_owned(),
            headers: cluster
                .edits
                .iter()
                .map(|(position, key, val)| Header {
                    position: *position as i32,
                    key: (*key).to_owned(),
                    val: (*val).to_owned(),
                })
                .collect(),
            header_predicates: cluster
                .predicate
                .iter()
                .map(|(name, value)| HeaderPredicate {
                    name: (*name).to_owned(),
                    kind: HeaderMatchKind::Exact as i32,
                    value: Some((*value).to_owned()),
                })
                .collect(),
            hsts: https.then(hsts),
            ..Worker::default_http_frontend(cluster.id, front)
        };
        worker.send_proxy_request_type(if https {
            RequestType::AddHttpsFrontend(frontend)
        } else {
            RequestType::AddHttpFrontend(frontend)
        });
        worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
            cluster.id,
            format!("{}-0", cluster.id),
            cluster.back,
            None,
        )));
    }
    worker.read_to_last();
}

/// A client connection to `front` over TLS, offering HTTP/1.1 alone and
/// accepting the test certificate.
fn tls_client(front: SocketAddr) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let mut tls_config = crate::crypto::client_config_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier))
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let server_name = rustls::pki_types::ServerName::try_from("localhost")
        .expect("SNI must parse")
        .to_owned();
    let connection = rustls::ClientConnection::new(Arc::new(tls_config), server_name)
        .expect("client TLS state must build");
    let tcp = TcpStream::connect(front).expect("could not connect to sozu");
    tcp.set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");
    let mut tls = rustls::StreamOwned::new(connection, tcp);
    super::h2_utils::finish_tls_handshake(&mut tls).expect("the TLS handshake with sozu completes");
    tls
}

/// A backend that records the raw head of every request it accepts and
/// answers each with `answer`.
struct Back {
    cluster: &'static str,
    backend: SyncBackend,
    answer: &'static str,
    accepted: usize,
}

impl Back {
    fn new(label: &str, cluster: &'static str, address: SocketAddr, answer: &'static str) -> Self {
        let mut backend = SyncBackend::new(format!("{label}-{cluster}"), address, answer);
        backend.connect();
        Self {
            cluster,
            backend,
            answer,
            accepted: 0,
        }
    }
}

/// What one request did, gathered before any assertion so a red test
/// reports every fact.
#[derive(Debug)]
struct Exchange {
    /// The cluster whose backend received the request, if any.
    reached: Option<&'static str>,
    /// The head that backend received.
    backend_head: String,
    /// What the client read back.
    client_answer: String,
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Read `stream` until `done` holds for what was read, EOF, or `within`.
fn read_until(stream: &mut impl Read, within: Duration, done: impl Fn(&str) -> bool) -> String {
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

/// Send `request` on a new client connection; whichever backend of `backs`
/// receives it reads its head and answers. Returns the client connection
/// too, still open, and where the backend side of it is.
fn exchange(
    front: SocketAddr,
    backs: &mut [Back],
    request: &str,
) -> (Exchange, TcpStream, Option<(usize, usize)>) {
    let mut client = TcpStream::connect(front).expect("could not connect to sozu");
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");
    let (exchange, backend_side) = exchange_on(&mut client, backs, request);
    (exchange, client, backend_side)
}

/// [`exchange`] on a client connection the caller opened, plain or TLS.
fn exchange_on(
    client: &mut (impl Read + Write),
    backs: &mut [Back],
    request: &str,
) -> (Exchange, Option<(usize, usize)>) {
    client
        .write_all(request.as_bytes())
        .and_then(|()| client.flush())
        .expect("write the request");

    let start = Instant::now();
    let mut accepted = None;
    'wait: while start.elapsed() < ARRIVAL {
        for (index, back) in backs.iter_mut().enumerate() {
            // Each `accept` blocks at most the listener's `EVENT_BUDGET`.
            if back.backend.accept(back.accepted) {
                accepted = Some((index, back.accepted));
                back.accepted += 1;
                break 'wait;
            }
        }
    }
    let Some((index, client_id)) = accepted else {
        let client_answer = text(&read_all_available(client, ARRIVAL));
        return (
            Exchange {
                reached: None,
                backend_head: String::new(),
                client_answer,
            },
            None,
        );
    };
    let back = &mut backs[index];
    let stream = back
        .backend
        .clients
        .get_mut(&client_id)
        .expect("the backend accepted this connection");
    let backend_head = text(&read_until_header_end(stream, ARRIVAL));
    stream
        .write_all(back.answer.as_bytes())
        .expect("the backend answers");
    let body = back
        .answer
        .split_once("\r\n\r\n")
        .map_or("", |(_, body)| body);
    let client_answer = read_until(client, ARRIVAL, |seen| {
        seen.contains("\r\n\r\n") && seen.ends_with(body)
    });
    (
        Exchange {
            reached: Some(back.cluster),
            backend_head,
            client_answer,
        },
        Some((index, client_id)),
    )
}

/// The values of every `name` line of a raw head, in order, the name
/// compared without case.
fn values(head: &str, name: &str) -> Vec<String> {
    head.split("\r\n")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim().to_owned())
        .collect()
}

/// The attack: the client names every forwarding header Sōzu adds and the
/// operator's request edit. The backend must still receive Sōzu's own
/// `X-Forwarded-For` (the client address alone, the client's claim gone
/// with its nomination), `Forwarded`, `X-Real-IP`, `X-Forwarded-Proto`,
/// `X-Forwarded-Port` and the edit, and a `Connection` that names none of
/// them. The control without a nomination is extended as before.
///
/// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call from
/// `HttpContext::on_request_headers` (`crates/proto/src/protocol/kawa_h1/editor.rs`):
/// the client's list reaches the backend, `6.6.6.6` heads the chain and the
/// forged `X-Edge-Verified` sits beside the edit.
#[test]
fn test_h1_client_connection_cannot_nominate_sozus_forwarding_headers() {
    let label = "H1-NOMINATION-REQUEST";
    let front = create_local_address();
    let back_address = create_local_address();
    let mut worker = spawn_worker(
        label,
        front,
        &[Cluster {
            id: "edge",
            hostname: "edge.test",
            back: back_address,
            predicate: None,
            edits: EDGE_EDITS,
        }],
    );
    let mut backs = [Back::new(label, "edge", back_address, OK_ANSWER)];

    let (attack, attack_client, _) = exchange(
        front,
        &mut backs,
        &format!("GET /attack HTTP/1.1\r\nHost: edge.test\r\n{ATTACK}\r\n"),
    );
    let (control, control_client, _) = exchange(
        front,
        &mut backs,
        "GET /control HTTP/1.1\r\nHost: edge.test\r\nX-Forwarded-For: 6.6.6.6\r\n\r\n",
    );
    drop((attack_client, control_client, backs));
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!("{label}: attack {attack:#?}\n{label}: control {control:#?}");

    assert_sozus_forwarding(&attack, &control, "http", front.port());
    assert!(stopped, "{label}: the worker did not stop cleanly");
}

/// The attack request of the request-side tests: the client names every
/// forwarding header Sōzu adds and the operator's request edit, and sends
/// a forged value of two of them.
const ATTACK: &str = "Connection: keep-alive, X-Forwarded-For, Forwarded, X-Forwarded-Proto, \
     X-Forwarded-Port, X-Real-IP, X-Edge-Verified\r\n\
     X-Forwarded-For: 6.6.6.6\r\nX-Edge-Verified: forged\r\n";

/// What the backend must receive of [`ATTACK`] and of its control through a
/// listener speaking `proto` on `port`: Sōzu's own forwarding headers with
/// the client address, the operator's edit alone, and a `Connection` naming
/// nothing for the attack; the client chain extended for the control.
fn assert_sozus_forwarding(attack: &Exchange, control: &Exchange, proto: &str, port: u16) {
    let head = &attack.backend_head;
    assert_eq!(
        attack.reached,
        Some("edge"),
        "premise: the request is routed"
    );
    assert!(
        attack.client_answer.starts_with("HTTP/1.1 200 "),
        "premise: the client is answered, got {:?}",
        attack.client_answer
    );
    assert_eq!(
        values(head, "Connection"),
        ["keep-alive"],
        "the forwarded Connection names no field, got {head:?}"
    );
    assert_eq!(
        values(head, "X-Forwarded-For"),
        ["127.0.0.1"],
        "Sōzu's own X-Forwarded-For carries the client address, got {head:?}"
    );
    let forwarded = values(head, "Forwarded");
    assert!(
        forwarded.len() == 1 && forwarded[0].contains("for=\"127.0.0.1:"),
        "Sōzu's own Forwarded carries the client address, got {head:?}"
    );
    assert_eq!(values(head, "X-Real-IP"), ["127.0.0.1"], "got {head:?}");
    assert_eq!(values(head, "X-Forwarded-Proto"), [proto], "got {head:?}");
    assert_eq!(
        values(head, "X-Forwarded-Port"),
        [port.to_string()],
        "got {head:?}"
    );
    assert_eq!(
        values(head, "X-Edge-Verified"),
        ["sozu-edge"],
        "the operator's edit is forwarded alone, got {head:?}"
    );
    assert!(
        !head.contains("6.6.6.6") && !head.contains("forged"),
        "no client claim survives its nomination, got {head:?}"
    );

    let head = &control.backend_head;
    assert_eq!(
        values(head, "X-Forwarded-For"),
        ["6.6.6.6, 127.0.0.1"],
        "control: an un-named client chain is extended, got {head:?}"
    );
    assert_eq!(values(head, "X-Edge-Verified"), ["sozu-edge"], "control");
    assert!(values(head, "Connection").is_empty(), "control: {head:?}");
}

/// The mirror: a backend names `Sozu-Id`, the header the operator's
/// response edit sets, HSTS (which this plain HTTP frontend does not send)
/// and a hop-by-hop field of its own. The client must still receive
/// `Sozu-Id` and the edit, and a `Connection` that names none of them, so a
/// proxy between Sōzu and the client cannot delete them.
///
/// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call from
/// `HttpContext::on_response_headers`: the backend's list and `X-Hop` reach
/// the client.
#[test]
fn test_h1_backend_connection_cannot_nominate_sozus_response_headers() {
    let label = "H1-NOMINATION-RESPONSE";
    let front = create_local_address();
    let back_address = create_local_address();
    let mut worker = spawn_worker(
        label,
        front,
        &[Cluster {
            id: "edge",
            hostname: "edge.test",
            back: back_address,
            predicate: None,
            edits: EDGE_EDITS,
        }],
    );
    let mut backs = [Back::new(label, "edge", back_address, NOMINATING_ANSWER)];

    let (answer, client, _) = exchange(
        front,
        &mut backs,
        "GET / HTTP/1.1\r\nHost: edge.test\r\n\r\n",
    );
    drop((client, backs));
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!("{label}: {answer:#?}");

    assert_sozus_response(&answer.client_answer);
    assert!(stopped, "{label}: the worker did not stop cleanly");
}

/// What an HTTP/1.1 client must receive of [`NOMINATING_ANSWER`]: the
/// operator's response edit, `Sozu-Id`, and a `Connection` naming nothing,
/// without the field the backend nominated.
fn assert_sozus_response(head: &str) {
    assert!(
        head.starts_with("HTTP/1.1 200 ") && head.ends_with("\r\n\r\nok"),
        "premise: the client is answered, got {head:?}"
    );
    assert_eq!(
        values(head, "Connection"),
        ["keep-alive"],
        "the forwarded Connection names no field, got {head:?}"
    );
    assert_eq!(
        values(head, "X-Frame-Options"),
        ["DENY"],
        "the operator's response edit is forwarded, got {head:?}"
    );
    assert_eq!(
        values(head, "Sozu-Id").len(),
        1,
        "Sōzu's own id is forwarded, got {head:?}"
    );
    assert!(
        values(head, "X-Hop").is_empty(),
        "the field the backend nominated is not forwarded, got {head:?}"
    );
}

/// A frontend's header predicate and the backend read the same fields: a
/// client that nominates `X-Canary` neither reaches the canary frontend nor
/// shows `X-Canary` to the backend it does reach, while the control that
/// does not nominate it reaches the canary with the header.
///
/// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call from
/// `HttpContext::on_request_headers`: the nominated request reaches the
/// canary, carrying a field the next hop would delete.
#[test]
fn test_h1_header_predicate_sees_the_fields_the_backend_receives() {
    let label = "H1-NOMINATION-PREDICATE";
    let front = create_local_address();
    let stable_address = create_local_address();
    let canary_address = create_local_address();
    let mut worker = spawn_worker(
        label,
        front,
        &[
            Cluster {
                id: "stable",
                hostname: "canary.test",
                back: stable_address,
                predicate: None,
                edits: &[],
            },
            Cluster {
                id: "canary",
                hostname: "canary.test",
                back: canary_address,
                predicate: Some(("X-Canary", "1")),
                edits: &[],
            },
        ],
    );
    let mut backs = [
        Back::new(label, "stable", stable_address, OK_ANSWER),
        Back::new(label, "canary", canary_address, OK_ANSWER),
    ];

    let (nominated, nominated_client, _) = exchange(
        front,
        &mut backs,
        "GET / HTTP/1.1\r\nHost: canary.test\r\nConnection: X-Canary\r\nX-Canary: 1\r\n\r\n",
    );
    let (control, control_client, _) = exchange(
        front,
        &mut backs,
        "GET / HTTP/1.1\r\nHost: canary.test\r\nX-Canary: 1\r\n\r\n",
    );
    drop((nominated_client, control_client, backs));
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!("{label}: nominated {nominated:#?}\n{label}: control {control:#?}");

    for (case, seen, want) in [
        (
            "nominated",
            &nominated,
            (Some("stable"), Vec::<String>::new()),
        ),
        ("control", &control, (Some("canary"), vec!["1".to_owned()])),
    ] {
        let x_canary = values(&seen.backend_head, "X-Canary");
        assert_eq!(
            (seen.reached, x_canary.clone()),
            want,
            "{case}: where the request went and the X-Canary its backend received"
        );
        assert_eq!(
            seen.reached == Some("canary"),
            x_canary == ["1"],
            "{case}: the router saw X-Canary exactly when the backend did"
        );
    }
    assert!(stopped, "{label}: the worker did not stop cleanly");
}

/// The upgrade survives: a WebSocket handshake whose `Connection` also
/// names a hop-by-hop field reaches the backend with `Connection: Upgrade`
/// and `Upgrade: websocket` only, the client gets its 101, and the tunnel
/// carries bytes both ways.
///
/// TO SEE THIS RED, drop `upgrade` from `is_own_connection_option`
/// (`crates/proto/src/protocol/kawa_h1/editor.rs`): the upgrade is no longer asked,
/// and the 101 is refused.
#[test]
fn test_h1_websocket_upgrade_survives_a_dropped_connection_option() {
    let label = "H1-NOMINATION-WEBSOCKET";
    let front = create_local_address();
    let back_address = create_local_address();
    let mut worker = spawn_worker(
        label,
        front,
        &[Cluster {
            id: "edge",
            hostname: "edge.test",
            back: back_address,
            predicate: None,
            edits: &[],
        }],
    );
    let mut backs = [Back::new(label, "edge", back_address, WEBSOCKET_101)];

    let (handshake, mut client, backend_side) = exchange(
        front,
        &mut backs,
        "GET /ws HTTP/1.1\r\nHost: edge.test\r\nConnection: Upgrade, X-Hop\r\nUpgrade: websocket\r\n\
         X-Hop: 1\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
    );
    let (upstream, downstream) = match backend_side {
        Some((index, client_id)) => {
            let stream = backs[index]
                .backend
                .clients
                .get_mut(&client_id)
                .expect("the backend accepted this connection");
            let written = client
                .write_all(b"client-frame")
                .and_then(|()| client.flush());
            let upstream = read_until(stream, ARRIVAL, |seen| seen.contains("client-frame"));
            let _ = stream.write_all(b"server-frame");
            let downstream = read_until(&mut client, ARRIVAL, |seen| seen.contains("server-frame"));
            println!("{label}: client write {written:?}");
            (upstream, downstream)
        }
        None => (String::new(), String::new()),
    };
    drop((client, backs));
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!("{label}: {handshake:#?}\nupstream {upstream:?}\ndownstream {downstream:?}");

    let head = &handshake.backend_head;
    assert_eq!(values(head, "Connection"), ["Upgrade"], "got {head:?}");
    assert_eq!(values(head, "Upgrade"), ["websocket"], "got {head:?}");
    assert!(
        values(head, "X-Hop").is_empty(),
        "the nominated field is not forwarded, got {head:?}"
    );
    assert!(
        handshake
            .client_answer
            .starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "the client gets its 101, got {:?}",
        handshake.client_answer
    );
    assert!(
        upstream.contains("client-frame"),
        "the tunnel carries client bytes"
    );
    assert!(
        downstream.contains("server-frame"),
        "the tunnel carries backend bytes"
    );
    assert!(stopped, "{label}: the worker did not stop cleanly");
}

/// [`test_h1_client_connection_cannot_nominate_sozus_forwarding_headers`]
/// over TLS: an HTTPS listener strips the client's nomination the same way,
/// and its own `X-Forwarded-Proto` says `https`.
///
/// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call from
/// `HttpContext::on_request_headers` (`crates/proto/src/protocol/kawa_h1/editor.rs`):
/// the client's list reaches the backend, `6.6.6.6` heads the chain and the
/// forged `X-Edge-Verified` sits beside the edit.
#[test]
fn test_https_client_connection_cannot_nominate_sozus_forwarding_headers() {
    let label = "HTTPS-NOMINATION-REQUEST";
    let front = create_local_address();
    let back_address = create_local_address();
    let mut worker = spawn_https_worker(
        label,
        front,
        &[Cluster {
            id: "edge",
            hostname: "localhost",
            back: back_address,
            predicate: None,
            edits: EDGE_EDITS,
        }],
    );
    let mut backs = [Back::new(label, "edge", back_address, OK_ANSWER)];

    let mut attack_client = tls_client(front);
    let (attack, _) = exchange_on(
        &mut attack_client,
        &mut backs,
        &format!("GET /attack HTTP/1.1\r\nHost: localhost\r\n{ATTACK}\r\n"),
    );
    let mut control_client = tls_client(front);
    let (control, _) = exchange_on(
        &mut control_client,
        &mut backs,
        "GET /control HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 6.6.6.6\r\n\r\n",
    );
    drop((attack_client, control_client, backs));
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!("{label}: attack {attack:#?}\n{label}: control {control:#?}");

    assert_sozus_forwarding(&attack, &control, "https", front.port());
    assert!(stopped, "{label}: the worker did not stop cleanly");
}

/// [`test_h1_backend_connection_cannot_nominate_sozus_response_headers`]
/// over TLS, where the frontend also sends HSTS: a backend that names
/// `Strict-Transport-Security` cannot have a proxy in front of Sōzu delete
/// it, nor `Sozu-Id` or the operator's response edit.
///
/// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call from
/// `HttpContext::on_response_headers`: the backend's list, naming HSTS, and
/// `X-Hop` reach the client.
#[test]
fn test_https_backend_connection_cannot_nominate_hsts_or_sozus_headers() {
    let label = "HTTPS-NOMINATION-RESPONSE";
    let front = create_local_address();
    let back_address = create_local_address();
    let mut worker = spawn_https_worker(
        label,
        front,
        &[Cluster {
            id: "edge",
            hostname: "localhost",
            back: back_address,
            predicate: None,
            edits: EDGE_EDITS,
        }],
    );
    let mut backs = [Back::new(label, "edge", back_address, NOMINATING_ANSWER)];

    let mut client = tls_client(front);
    let (answer, _) = exchange_on(
        &mut client,
        &mut backs,
        "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    drop((client, backs));
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!("{label}: {answer:#?}");

    let head = &answer.client_answer;
    assert_sozus_response(head);
    assert_eq!(
        values(head, "Strict-Transport-Security"),
        [HSTS_VALUE],
        "the frontend's HSTS is forwarded, got {head:?}"
    );
    assert!(stopped, "{label}: the worker did not stop cleanly");
}

/// An HTTP/2 client of an HTTP/1.1 backend that names fields in its
/// `Connection`: the client receives Sōzu's `Sozu-Id`, the operator's
/// response edit and HSTS, and never the field the backend nominated. The
/// HTTP/2 converter always dropped `connection` itself, which the absence
/// of that field only confirms; the nominated `x-hop` is what the strip
/// removes.
///
/// TO SEE THIS RED, drop the `strip_connection_nominated_fields` call from
/// `HttpContext::on_response_headers`: `x-hop` reaches the HTTP/2 client.
#[test]
fn test_h2_client_never_receives_a_field_the_backend_connection_nominates() {
    let label = "H2-NOMINATION-RESPONSE";
    let front = create_local_address();
    let back_address = create_local_address();
    let mut worker = spawn_https_worker(
        label,
        front,
        &[Cluster {
            id: "edge",
            hostname: "localhost",
            back: back_address,
            predicate: None,
            edits: EDGE_EDITS,
        }],
    );
    let mut backend = AsyncBackend::spawn_detached_backend(
        format!("{label}-edge"),
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::tcp_handler(NOMINATING_ANSWER),
    );

    let uri: hyper::Uri = format!("https://localhost:{}/", front.port())
        .parse()
        .expect("valid uri");
    let answer = resolve_request_with_headers(&build_h2_client(), uri);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let _ = backend.stop_and_get_aggregator();
    println!("{label}: {answer:#?}");

    let (status, headers, body) = answer.expect("premise: the HTTP/2 client is answered");
    assert!(
        status.is_success() && body == "ok",
        "premise: the backend's answer reaches the client, got {status} {body:?}"
    );
    let value = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    assert_eq!(value("x-frame-options"), Some("DENY"), "got {headers:?}");
    assert_eq!(
        value("strict-transport-security"),
        Some(HSTS_VALUE),
        "got {headers:?}"
    );
    assert!(value("sozu-id").is_some(), "got {headers:?}");
    assert!(
        value("x-hop").is_none(),
        "the field the backend nominated is not forwarded, got {headers:?}"
    );
    assert!(
        value("connection").is_none(),
        "control: no connection-specific field reaches HTTP/2, got {headers:?}"
    );
    assert!(stopped, "{label}: the worker did not stop cleanly");
}
