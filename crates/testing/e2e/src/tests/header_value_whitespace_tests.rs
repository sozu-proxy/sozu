//! End-to-end coverage for leading and trailing whitespace around an HTTP/2
//! field value (RFC 9113 §8.2.1).
//!
//! The HTTP/2 decoder used to store such a value raw: `x-debug: 1 `, ` 1`,
//! `\t1` or `1\t` missed a deny frontend whose predicate is
//! `exact X-Debug=1`, fell through to the open frontend of the same host, and
//! reached the backend, which trims the optional whitespace (RFC 9112 §5) and
//! reads `1`. kawa's HTTP/1.1 parser trims it before the predicate runs, so
//! the same request was denied over HTTP/1.1. The HTTP/2 value is now stored
//! trimmed (`write_regular_header`, `crates/proto/src/protocol/mux/pkawa.rs`), and both
//! protocols select the same frontend. The same untrimmed value made an
//! HTTP/2 `authorization: Basic <token> ` fail where HTTP/1.1 authenticates.
//!
//! Unit coverage of the stored value lives beside `write_regular_header`;
//! this test proves the router (exact and anchored `regex` predicates), the
//! deny policy, Basic auth (on a frontend selected by its path and on one
//! selected by a header predicate) and the backend all see it.
//!
//! ## Test list
//! 1. [`test_h2_padded_header_value_selects_the_same_frontend_as_h1`]

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use sozu_command_lib::{
    basic_auth::hash_password,
    proto::command::{
        Cluster, HeaderMatchKind, HeaderPredicate, PathRule, RedirectPolicy, RequestHttpFrontend,
        RulePosition, request::RequestType,
    },
};

use crate::{
    mock::{aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend},
    sozu::worker::Worker,
    tests::{
        State,
        h2_utils::{
            H2Frame, collect_response_frames, contains_goaway, h2_handshake, log_frames,
            raw_h2_connection, setup_h2_test, stream_status_matches,
        },
        repeat_until_error_or,
        tests::create_local_address,
    },
};

/// The predicate of the deny frontend: `exact X-Debug=1`.
const DEBUG_HEADER: &str = "x-debug";
const DEBUG_VALUE: &str = "1";

/// Every way of padding `1` with SP / HTAB that RFC 9113 §8.2.1 calls
/// malformed, after the exact value itself.
const DENIED_VALUES: [&[u8]; 6] = [b"1", b" 1", b"1 ", b"\t1", b"1\t", b" 1 "];

/// Path of the `required_auth` frontend.
const ADMIN_PATH: &str = "/admin";

/// Path of the deny frontend selected by the anchored `regex X-Debug=1|true`.
const REGEX_PATH: &str = "/hr";
const REGEX_VALUE: &str = "1|true";

/// Path of the `required_auth` frontend selected by `exact X-Tenant=internal`
/// rather than by its path: without the header, the open `/` frontend answers.
const TENANT_PATH: &str = "/private";
const TENANT_HEADER: &str = "x-tenant";
const TENANT_VALUE: &str = "internal";

/// Budget for the head of an HTTP/1.1 answer over TLS.
const H1_DEADLINE_MS: u64 = 2000;

/// HPACK block for `GET https://localhost<path>` plus one optional header,
/// every field but the static ones a literal without Huffman coding
/// (RFC 7541 §6.2), so the value reaches Sōzu byte for byte.
fn h2_get_headers(path: &str, header: Option<(&str, &[u8])>) -> Vec<u8> {
    // :method GET, :scheme https, :authority localhost (literal, indexed name).
    let mut block = vec![0x82, 0x87, 0x41, 0x09];
    block.extend_from_slice(b"localhost");
    // :path, literal without indexing, indexed name 4.
    assert!(path.len() < 0x7f, "single-octet length");
    block.extend_from_slice(&[0x04, path.len() as u8]);
    block.extend_from_slice(path.as_bytes());
    if let Some((name, value)) = header {
        assert!(
            name.len() < 0x7f && value.len() < 0x7f,
            "single-octet lengths"
        );
        // Literal without indexing, new name.
        block.extend_from_slice(&[0x00, name.len() as u8]);
        block.extend_from_slice(name.as_bytes());
        block.push(value.len() as u8);
        block.extend_from_slice(value);
    }
    block
}

/// The status of one HTTP/1.1 request over TLS (ALPN `http/1.1`), sent as
/// raw bytes on a fresh connection so the header line is exactly `name: value`.
fn h1_status(front_address: SocketAddr, path: &str, header: Option<(&str, &[u8])>) -> Option<u16> {
    let mut tls_config = crate::crypto::client_config_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(crate::mock::https_client::Verifier))
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let server_name = rustls::pki_types::ServerName::try_from("localhost")
        .expect("SNI must parse")
        .to_owned();
    let connection = rustls::ClientConnection::new(Arc::new(tls_config), server_name)
        .expect("client TLS state must build");
    let tcp = TcpStream::connect(front_address).expect("connect to the H1 frontend");
    tcp.set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");
    let mut tls = rustls::StreamOwned::new(connection, tcp);
    super::h2_utils::finish_tls_handshake(&mut tls).expect("the TLS handshake with sozu completes");
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n").into_bytes();
    if let Some((name, value)) = header {
        request.extend_from_slice(name.as_bytes());
        request.extend_from_slice(b": ");
        request.extend_from_slice(value);
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"Connection: close\r\n\r\n");
    tls.write_all(&request).ok()?;
    tls.flush().ok()?;
    let deadline = Instant::now() + Duration::from_millis(H1_DEADLINE_MS);
    let mut received = Vec::new();
    // The status line is all this reads; the head being complete is enough.
    while Instant::now() < deadline && !received.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut buf = [0u8; 4096];
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    let status_line = received.split(|&b| b == b'\n').next()?;
    std::str::from_utf8(status_line.get(9..12)?)
        .ok()?
        .parse()
        .ok()
}

/// To SEE THIS RED: in `write_regular_header`
/// (`crates/kawa/src/protocol/h2/headers.rs`), store `value` instead of
/// `trim_ows(value)`; every padded HTTP/2 value then misses the deny
/// frontend and is answered 200 by the backend, and the padded HTTP/2
/// credentials are refused 401.
fn try_h2_padded_header_value_selects_the_same_frontend_as_h1() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-PADDED-VALUE", 1);
    let front_address: SocketAddr = format!("127.0.0.1:{front_port}")
        .parse()
        .expect("front address must parse");
    // `setup_h2_test` installed the open `localhost` `/` frontend; the deny
    // frontend shares its hostname and path and is selected by the predicate.
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        header_predicates: vec![HeaderPredicate {
            name: DEBUG_HEADER.to_owned(),
            kind: HeaderMatchKind::Exact as i32,
            value: Some(DEBUG_VALUE.to_owned()),
        }],
        redirect: Some(RedirectPolicy::Unauthorized as i32),
        position: RulePosition::Tree.into(),
        ..Worker::default_http_frontend("cluster_0", front_address)
    }));
    // A deny frontend under `/hr` selected by an anchored regex predicate.
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        path: PathRule::prefix(REGEX_PATH),
        header_predicates: vec![HeaderPredicate {
            name: DEBUG_HEADER.to_owned(),
            kind: HeaderMatchKind::Regex as i32,
            value: Some(REGEX_VALUE.to_owned()),
        }],
        redirect: Some(RedirectPolicy::Unauthorized as i32),
        position: RulePosition::Tree.into(),
        ..Worker::default_http_frontend("cluster_0", front_address)
    }));
    // A `required_auth` frontend for `admin:secret`, with its own backend.
    let auth_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        authorized_hashes: vec![
            hash_password("admin", b"secret").expect("a salted credential entry must build"),
        ],
        ..Worker::default_cluster("auth_cluster")
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "auth_cluster",
        "auth_cluster-0",
        auth_address,
        None,
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        path: PathRule::prefix(ADMIN_PATH),
        required_auth: Some(true),
        position: RulePosition::Tree.into(),
        ..Worker::default_http_frontend("auth_cluster", front_address)
    }));
    // A `required_auth` frontend selected by a header predicate, not a path.
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        path: PathRule::prefix(TENANT_PATH),
        header_predicates: vec![HeaderPredicate {
            name: TENANT_HEADER.to_owned(),
            kind: HeaderMatchKind::Exact as i32,
            value: Some(TENANT_VALUE.to_owned()),
        }],
        required_auth: Some(true),
        position: RulePosition::Tree.into(),
        ..Worker::default_http_frontend("auth_cluster", front_address)
    }));
    let mut auth_backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_AUTH",
        auth_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("admin"),
    );
    worker.read_to_last();

    let token = STANDARD.encode(b"admin:secret");
    let padded_token = format!("Basic {token} ");
    let tab_token = format!("\tBasic {token}");

    // HTTP/2, one connection: odd stream ids in send order.
    let mut h2_cases: Vec<(&str, Option<(&str, &[u8])>, u16)> = DENIED_VALUES
        .iter()
        .map(|value| ("/", Some((DEBUG_HEADER, *value)), 401))
        .collect();
    h2_cases.extend([
        ("/", Some((DEBUG_HEADER, &b"0"[..])), 200),
        ("/", Some((DEBUG_HEADER, &b" 0\t"[..])), 200),
        ("/", None, 200),
        (ADMIN_PATH, None, 401),
        (
            ADMIN_PATH,
            Some(("authorization", padded_token.as_bytes())),
            200,
        ),
        (
            ADMIN_PATH,
            Some(("authorization", tab_token.as_bytes())),
            200,
        ),
        // The anchored regex deny frontend: padded or not, `true` is denied.
        (REGEX_PATH, Some((DEBUG_HEADER, &b"true"[..])), 401),
        (REGEX_PATH, Some((DEBUG_HEADER, &b" true"[..])), 401),
        (REGEX_PATH, Some((DEBUG_HEADER, &b"true\t"[..])), 401),
        (REGEX_PATH, Some((DEBUG_HEADER, &b"0"[..])), 200),
        // The predicate-selected `required_auth` frontend: no credentials, so
        // selecting it answers 401; missing it falls to the open frontend.
        (
            TENANT_PATH,
            Some((TENANT_HEADER, TENANT_VALUE.as_bytes())),
            401,
        ),
        (TENANT_PATH, Some((TENANT_HEADER, &b"internal "[..])), 401),
        (TENANT_PATH, Some((TENANT_HEADER, &b"\tinternal"[..])), 401),
        (TENANT_PATH, None, 200),
    ]);
    let mut h2 = raw_h2_connection(front_address);
    h2_handshake(&mut h2);
    for (index, (path, header, _)) in h2_cases.iter().enumerate() {
        let stream_id = 1 + 2 * index as u32;
        h2.write_all(
            &H2Frame::headers(stream_id, h2_get_headers(path, *header), true, true).encode(),
        )
        .expect("send the H2 request");
    }
    h2.flush().expect("flush the H2 requests");
    let frames = collect_response_frames(&mut h2, 200, 10, 250);
    log_frames("H2 padded header values", &frames);
    let mut h2_ok = !contains_goaway(&frames);
    for (index, (path, header, expected)) in h2_cases.iter().enumerate() {
        let stream_id = 1 + 2 * index as u32;
        if !stream_status_matches(&frames, stream_id, *expected) {
            println!(
                "H2-PADDED-VALUE: h2 stream {stream_id} {path} {header:?}: expected {expected}"
            );
            h2_ok = false;
        }
    }
    drop(h2);

    // HTTP/1.1: kawa trims the value, so every padded variant is denied, as
    // before the fix; the padded credential authenticates.
    let mut h1_cases: Vec<(&str, Option<(&str, &[u8])>, u16)> = DENIED_VALUES
        .iter()
        .map(|value| ("/", Some((DEBUG_HEADER, *value)), 401))
        .collect();
    h1_cases.extend([
        ("/", Some((DEBUG_HEADER, &b"0"[..])), 200),
        (
            ADMIN_PATH,
            Some(("authorization", padded_token.as_bytes())),
            200,
        ),
        (REGEX_PATH, Some((DEBUG_HEADER, &b" true"[..])), 401),
        (TENANT_PATH, Some((TENANT_HEADER, &b"internal "[..])), 401),
    ]);
    let mut h1_ok = true;
    for (path, header, expected) in &h1_cases {
        let status = h1_status(front_address, path, *header);
        if status != Some(*expected) {
            println!("H2-PADDED-VALUE: h1 {path} {header:?}: expected {expected}, got {status:?}");
            h1_ok = false;
        }
    }

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    // Only the served requests reach a backend: three H2 and one H1 on `/`,
    // two H2 and one H1 on `/admin`. A denied one reaching it is the bypass.
    let open_received = backends
        .iter_mut()
        .filter_map(|backend| backend.stop_and_get_aggregator())
        .map(|aggregator| aggregator.requests_received)
        .sum::<usize>();
    let auth_received = auth_backend
        .stop_and_get_aggregator()
        .map(|aggregator| aggregator.requests_received)
        .unwrap_or(0);

    println!(
        "H2-PADDED-VALUE: h2_ok={h2_ok} h1_ok={h1_ok} open_received={open_received} \
         auth_received={auth_received} stopped={stopped}"
    );
    if h2_ok && h1_ok && open_received == 6 && auth_received == 3 && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_padded_header_value_selects_the_same_frontend_as_h1() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2: a header value padded with SP / HTAB selects the deny and Basic-auth frontends as over H1",
            try_h2_padded_header_value_selects_the_same_frontend_as_h1,
        ),
        State::Success,
    );
}
