//! End-to-end coverage for the path-rule divergence check
//! (`crates/proto/src/router/canonical_path.rs`).
//!
//! Path rules match the request-target as it arrives. Up to 2.3.8 a
//! non-canonical spelling of a protected path — `/%61dmin/…`, `//admin/…`,
//! `/./admin/…`, `/x/../admin/…` — was routed to the open `/` frontend, and a
//! backend that normalizes served the protected resource without the
//! `required_auth` or deny policy of the `/admin` frontend (reported on
//! 2026-12-06 by Dickson Wu, SEAL & CertiK). The router now refuses with a 400
//! any request one of whose readings — the two canonical forms, and the
//! partial normalizations a backend may apply instead — selects another
//! frontend than its raw target, and any request whose path does not start
//! with `/` (other than an empty path, a bare query and `OPTIONS *`), and
//! forwards every other request exactly as before. The readings follow each
//! of the decodings a backend may apply first: escapes of reserved and
//! non-ASCII bytes, an encoded `/`, and an encoded or raw `\` read as `/`.
//!
//! The configuration is the report's: one cluster, three frontends on one
//! host — `/` open, `/admin` with `required_auth`, `/internal` with
//! `redirect = "unauthorized"`. Every assertion is on the wire: the status the
//! client reads, the `http.path_divergence` counter, and what the backend
//! received. An HTTP/1.1 target holding a `#` is refused by the parser before
//! routing, so the one bypass spelled with a fragment is counted in
//! `http.frontend.request_target_fragment` instead.
//!
//! ## Test list
//! 1. [`test_h1_non_canonical_spellings_of_a_protected_path_are_refused`]
//! 2. [`test_h2_non_canonical_spellings_of_a_protected_path_are_refused`]
//! 3. [`test_a_single_catch_all_frontend_forwards_every_spelling_unchanged`]
//! 4. [`test_h2_a_single_catch_all_frontend_forwards_every_spelling_unchanged`]
//! 5. [`test_h1_encoded_and_backslash_separators_are_refused`]
//! 6. [`test_h2_encoded_and_backslash_separators_are_refused`]
//! 7. [`test_h1_a_bare_query_is_routed_under_the_root`]

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, Cluster, ListenerType, PathRule,
        QueryMetricsOptions, RedirectPolicy, RequestHttpFrontend, ResponseStatus, SocketAddress,
        filtered_metrics, request::RequestType, response_content::ContentType,
    },
};

use super::h2_utils::{
    H2Frame, collect_response_frames, contains_goaway, h2_handshake, log_frames, raw_h2_connection,
    stream_status_matches,
};
use crate::{
    http_utils::http_ok_response,
    mock::{
        aggregator::{Aggregator, SimpleAggregator},
        async_backend::BackendHandle as AsyncBackend,
        client::Client,
        sync_backend::Backend as SyncBackend,
    },
    port_registry::attach_reserved_http_listener,
    sozu::worker::Worker,
    tests::{State, provide_port, repeat_until_error_or, tests::create_local_address},
};

const CLUSTER: &str = "canonical_cluster";
const DIVERGENCE_COUNTER: &str = "http.path_divergence";

/// The request lines of the report, none of which may reach the backend.
const BYPASSES: &[&str] = &[
    "/%61dmin/secret.txt",
    "//admin/secret.txt",
    "/./admin/secret.txt",
    "/x/../admin/secret.txt",
    "/%2e/admin/secret.txt",
    "/%69nternal/data.txt",
    "//internal/data.txt",
    // The two canonical forms disagree: `/admin/secret.txt` merging slashes
    // first, `/x/admin/secret.txt` removing dot segments first.
    "/x//../admin/secret.txt",
    // The reverse direction: the raw target selects `/admin`, its canonical
    // form the open `/`. A backend that does not normalize would serve
    // `/admin/../public/x` literally; it must not be forwarded either.
    "/admin/../public/x",
    // Both canonical forms select `/` like the raw target, but a backend that
    // decodes and dispatches without resolving dot segments reads
    // `/admin/x/../..` and `/admin/../x`, and one that merges slashes only
    // reads `/admin/../x`.
    "/%61dmin/x/../..",
    "/%61dmin/../x",
    "//admin/../x",
];

/// Absolute-form targets: the router reads the path after the authority, so
/// these are checked like `//admin/secret.txt` and `/%61dmin/../x`.
const ABSOLUTE_FORM_BYPASSES: &[&str] = &[
    "http://localhost//admin/secret.txt",
    "http://localhost/%61dmin/../x",
];

/// The same bypass spelled with a fragment. It never reaches the divergence
/// check: RFC 9112 §3.2 has no fragment in a request-target, so the HTTP/1.1
/// parser answers 400 to a target holding a `#` before routing
/// (`HttpContext::on_request_headers`, `crates/proto/src/protocol/kawa_h1/editor.rs`)
/// and counts it in `http.frontend.request_target_fragment`, not in
/// `http.path_divergence`. Without that refusal kawa ends the authority at
/// `#` and the router reads `#/../admin/…`, a path that does not start with
/// `/`, which the divergence check refuses before the lookup; a frontend
/// whose `path` is omitted would serve it.
const FRAGMENT_BYPASSES: &[&str] = &["http://localhost#/../admin/secret.txt"];
const FRAGMENT_COUNTER: &str = "http.frontend.request_target_fragment";

/// The report's cluster: Basic auth for `admin` / `secret`, salted.
fn auth_cluster() -> Cluster {
    Cluster {
        authorized_hashes: vec![
            sozu_command_lib::basic_auth::hash_password("admin", b"secret")
                .expect("a salted entry"),
        ],
        www_authenticate: Some("Basic realm=\"canonical\"".to_owned()),
        ..Worker::default_cluster(CLUSTER)
    }
}

/// `/` open, `/admin` behind Basic auth, `/internal` denied — all `TREE`, one
/// cluster, host `localhost`.
fn report_frontends(front_address: SocketAddr) -> [RequestHttpFrontend; 3] {
    [
        Worker::default_http_frontend(CLUSTER, front_address),
        RequestHttpFrontend {
            path: PathRule::prefix("/admin".to_owned()),
            required_auth: Some(true),
            ..Worker::default_http_frontend(CLUSTER, front_address)
        },
        RequestHttpFrontend {
            path: PathRule::prefix("/internal".to_owned()),
            redirect: Some(RedirectPolicy::Unauthorized as i32),
            ..Worker::default_http_frontend(CLUSTER, front_address)
        },
    ]
}

fn http_worker(name: &str, front_address: SocketAddr) -> Worker {
    let (config, mut listeners, state) = Worker::empty_config();
    attach_reserved_http_listener(&mut listeners, front_address);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddHttpListener(
        ListenerBuilder::new_http(front_address.into())
            .to_http(None)
            .expect("could not build the http listener config"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker
}

/// One HTTP/1.1 request on a fresh connection, sent byte for byte.
/// `Connection: close` ends the answer on EOF.
fn h1_status(front_address: SocketAddr, path: &str, authorization: Option<&str>) -> String {
    let authorization = authorization
        .map(|credentials| {
            let token =
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, credentials);
            format!("Authorization: Basic {token}\r\n")
        })
        .unwrap_or_default();
    let mut client = Client::new(
        "CANONICAL-H1",
        front_address,
        format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\n{authorization}Connection: close\r\n\r\n"
        ),
    );
    client.connect();
    client.send();
    let response = client
        .receive_until_eof(Duration::from_secs(3))
        .unwrap_or_default();
    response
        .split(' ')
        .nth(1)
        .filter(|_| response.starts_with("HTTP/1.1 "))
        .unwrap_or("none")
        .to_owned()
}

/// A counter as the worker reports it; 0 before its first increment.
fn read_counter(worker: &mut Worker, name: &str) -> i64 {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![],
        backend_ids: vec![],
        metric_names: vec![name.to_owned()],
        no_clusters: true,
        workers: false,
    }));
    let response = worker
        .read_proxy_response()
        .expect("worker should respond to metrics query");
    assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
    let Some(ContentType::WorkerMetrics(metrics)) =
        response.content.and_then(|content| content.content_type)
    else {
        return 0;
    };
    match metrics
        .proxy
        .get(name)
        .and_then(|metric| metric.inner.as_ref())
    {
        Some(filtered_metrics::Inner::Count(value)) => *value,
        _ => 0,
    }
}

// =========================================================================
// Test 1: HTTP/1.1
// =========================================================================

/// To SEE THIS RED: in `Router::lookup_with_headers` (`crates/proto/src/router/mod.rs`)
/// replace the condition guarding `refuse_divergent_path` with `false`: every
/// bypass line but the `#` one answers 200 and reaches the backend, as it did
/// in 2.3.8. To see only the partial readings go: in
/// `Router::refuse_divergent_path` (`crates/proto/src/router/canonical_path.rs`)
/// iterate over `Reading::ALL` with `.take(2)`, and the last three bypass
/// lines and `http://localhost/%61dmin/../x` are served. Each counter is held
/// to the check that refuses its lines: delete the request-target clause of
/// `HttpContext::on_request_headers` (`crates/proto/src/protocol/kawa_h1/editor.rs`)
/// and the `#` line is still answered 400, by the `is_routable` refusal in
/// `Router::route_from_request` (`crates/proto/src/protocol/mux/router.rs`), but it is
/// counted as a divergence and no longer as a fragment, so both counter
/// comparisons fail.
fn try_h1_non_canonical_spellings_of_a_protected_path_are_refused() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("CANONICAL-H1", front_address);
    worker.send_proxy_request_type(RequestType::AddCluster(auth_cluster()));
    for frontend in report_frontends(front_address) {
        worker.send_proxy_request_type(RequestType::AddHttpFrontend(frontend));
    }
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    worker.read_to_last();
    let mut backend = AsyncBackend::spawn_detached_backend(
        "CANONICAL_BACKEND",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );

    let mut failed = false;
    for path in BYPASSES
        .iter()
        .chain(ABSOLUTE_FORM_BYPASSES)
        .chain(FRAGMENT_BYPASSES)
    {
        let status = h1_status(front_address, path, None);
        println!("CANONICAL-H1 GET {path} -> {status}");
        failed |= status != "400";
    }
    // Controls: canonical paths, and the double-encoded spelling, unchanged.
    for (path, authorization, expected) in [
        ("/admin/secret.txt", None, "401"),
        ("/admin/secret.txt", Some("admin:wrong"), "401"),
        ("/internal/data.txt", None, "401"),
        ("/admin/secret.txt", Some("admin:secret"), "200"),
        ("/", None, "200"),
        ("/%2561dmin/secret.txt", None, "200"),
    ] {
        let status = h1_status(front_address, path, authorization);
        println!("CANONICAL-H1 GET {path} ({authorization:?}) -> {status}, expected {expected}");
        failed |= status != expected;
    }

    let divergences = read_counter(&mut worker, DIVERGENCE_COUNTER);
    let fragments = read_counter(&mut worker, FRAGMENT_COUNTER);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let forwarded = backend
        .stop_and_get_aggregator()
        .map_or(usize::MAX, |aggregator| aggregator.requests_received);
    println!(
        "CANONICAL-H1: divergences={divergences} fragments={fragments} forwarded={forwarded} stopped={stopped} failed={failed}"
    );
    // Every refusal is counted by the check that made it, and only the three
    // forwarded controls reached the backend.
    let refusals = (BYPASSES.len() + ABSOLUTE_FORM_BYPASSES.len()) as i64;
    if !failed
        && divergences == refusals
        && fragments == FRAGMENT_BYPASSES.len() as i64
        && forwarded == 3
        && stopped
    {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h1_non_canonical_spellings_of_a_protected_path_are_refused() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "path canonicalization: H1 non-canonical spellings of a protected path are refused",
            try_h1_non_canonical_spellings_of_a_protected_path_are_refused,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 2: HTTP/2
// =========================================================================

/// HPACK block for `GET https://localhost{path}`, the path sent as written:
/// `:method GET` and `:scheme https` from the static table, `:path` as a
/// literal without indexing on static name 4, `:authority` as a literal.
fn h2_get_headers_for_path(path: &str) -> Vec<u8> {
    let path_len = u8::try_from(path.len()).expect("test path must fit a 7-bit length");
    assert!(
        path_len < 0x7f,
        "test path must fit a single-octet HPACK length"
    );
    let mut block = vec![0x82, 0x87, 0x04, path_len];
    block.extend_from_slice(path.as_bytes());
    block.extend_from_slice(&[0x41, 0x09]);
    block.extend_from_slice(b"localhost");
    block
}

/// An HTTPS worker on a fresh port serving `cluster` through `frontends`,
/// with the local certificate and one backend at `back_address`.
fn https_worker(
    name: &str,
    cluster: Cluster,
    frontends: &[RequestHttpFrontend],
    front_address: SocketAddress,
    back_address: SocketAddr,
) -> Worker {
    let front_socket: SocketAddr = front_address.clone().into();
    let (config, listeners, state) = Worker::empty_https_config(front_socket);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .expect("could not build the https listener config"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(cluster));
    for frontend in frontends {
        worker.send_proxy_request_type(RequestType::AddHttpsFrontend(frontend.to_owned()));
    }
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: CertificateAndKey {
            certificate: include_str!("../../../../lib/assets/local-certificate.pem").to_owned(),
            key: include_str!("../../../../lib/assets/local-key.pem").to_owned(),
            certificate_chain: vec![],
            versions: vec![],
            names: vec![],
        },
        expired_at: None,
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    worker.read_to_last();
    worker
}

/// Send one HTTP/2 stream per path on one connection, every one a `GET` to
/// `localhost`, and collect the frames sozu answers with.
fn h2_streams(front_socket: SocketAddr, paths: &[&str]) -> Vec<(u8, u8, u32, Vec<u8>)> {
    let mut tls = raw_h2_connection(front_socket);
    h2_handshake(&mut tls);
    for (path, stream_id) in paths.iter().zip((1u32..).step_by(2)) {
        let headers = H2Frame::headers(stream_id, h2_get_headers_for_path(path), true, true);
        tls.write_all(&headers.encode()).expect("send a request");
    }
    tls.flush().expect("flush the requests");
    collect_response_frames(&mut tls, 300, 10, 250)
}

/// The same lines as test 1, as HTTP/2 streams on one connection: each
/// bypass is answered 400 on its own stream, the connection survives, and
/// only the forwarded control reaches the backend.
fn try_h2_non_canonical_spellings_of_a_protected_path_are_refused() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let front_socket: SocketAddr = front_address.clone().into();
    let back_address = create_local_address();
    let mut worker = https_worker(
        "CANONICAL-H2",
        auth_cluster(),
        &report_frontends(front_socket),
        front_address,
        back_address,
    );
    let mut backend = AsyncBackend::spawn_detached_backend(
        "CANONICAL_H2_BACKEND",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );

    let controls = [
        ("/admin/secret.txt", 401),
        ("/internal/data.txt", 401),
        ("/", 200),
    ];
    let requests: Vec<(u32, &str, u16)> = BYPASSES
        .iter()
        .map(|path| (*path, 400))
        .chain(controls)
        .zip((1u32..).step_by(2))
        .map(|((path, status), stream_id)| (stream_id, path, status))
        .collect();

    let paths: Vec<&str> = requests.iter().map(|(_, path, _)| *path).collect();
    let frames = h2_streams(front_socket, &paths);
    log_frames("CANONICAL-H2", &frames);

    let mut failed = contains_goaway(&frames);
    for (stream_id, path, status) in &requests {
        let answered = stream_status_matches(&frames, *stream_id, *status);
        println!("CANONICAL-H2 stream {stream_id} GET {path} -> expected {status}: {answered}");
        failed |= !answered;
    }

    let divergences = read_counter(&mut worker, DIVERGENCE_COUNTER);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let forwarded = backend
        .stop_and_get_aggregator()
        .map_or(usize::MAX, |aggregator| aggregator.requests_received);
    println!(
        "CANONICAL-H2: divergences={divergences} forwarded={forwarded} stopped={stopped} failed={failed}"
    );
    if !failed && divergences == BYPASSES.len() as i64 && forwarded == 1 && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_non_canonical_spellings_of_a_protected_path_are_refused() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "path canonicalization: H2 non-canonical spellings of a protected path are refused",
            try_h2_non_canonical_spellings_of_a_protected_path_are_refused,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 3: a host with one catch-all frontend is untouched
// =========================================================================

/// Wait up to two seconds for sozu's connection to the [`SyncBackend`].
fn accept_within(backend: &mut SyncBackend, client_id: usize) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        if backend.accept(client_id) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// On a host whose only frontend is `/`, every reading selects the same
/// frontend, so a non-canonical target is forwarded, and forwarded byte for
/// byte, encoded and backslash separators included: the router never rewrites
/// the path it checks.
fn try_a_single_catch_all_frontend_forwards_every_spelling_unchanged() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("CANONICAL-ONE", front_address);
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(CLUSTER)));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(Worker::default_http_frontend(
        CLUSTER,
        front_address,
    )));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    let mut backend = SyncBackend::new(
        "CANONICAL_ONE_BACKEND",
        back_address,
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong",
    );
    backend.connect();
    worker.read_to_last();

    let mut failed = false;
    for (client_id, path) in [
        "//a/./b",
        "/%61/x",
        "/a/../../b?c=/../d",
        "/files/a%2Fb.txt",
        "/x%2F..%2F..%2Fy",
        "/a%5Cb",
        "/x\\..\\..\\y",
        "/%40admin/x",
    ]
    .into_iter()
    .enumerate()
    {
        let mut client = Client::new(
            "CANONICAL-ONE",
            front_address,
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
        );
        client.connect();
        client.send();
        let accepted = accept_within(&mut backend, client_id);
        let received = if accepted {
            backend.receive(client_id).unwrap_or_default()
        } else {
            String::new()
        };
        if accepted {
            backend.send(client_id);
        }
        let response = client
            .receive_until_eof(Duration::from_secs(3))
            .unwrap_or_default();
        let forwarded_as_sent = received.starts_with(&format!("GET {path} HTTP/1.1\r\n"));
        let answered = response.starts_with("HTTP/1.1 200");
        println!(
            "CANONICAL-ONE GET {path}: forwarded_as_sent={forwarded_as_sent} answered={answered}"
        );
        failed |= !(forwarded_as_sent && answered);
    }

    let divergences = read_counter(&mut worker, DIVERGENCE_COUNTER);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    backend.disconnect();
    if !failed && divergences == 0 && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_a_single_catch_all_frontend_forwards_every_spelling_unchanged() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "path canonicalization: a single catch-all frontend forwards every spelling unchanged",
            try_a_single_catch_all_frontend_forwards_every_spelling_unchanged,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 4: the same over HTTP/2
// =========================================================================

/// The first line of every request a backend received.
#[derive(Debug, Default)]
struct RequestLines(Vec<String>);

impl Aggregator for RequestLines {}

/// Answers `200 pong` to each request read, and records its request line.
fn recording_handler() -> Box<dyn Fn(&TcpStream, &str, RequestLines) -> RequestLines + Send + Sync>
{
    Box::new(|mut stream, _, mut lines| {
        let mut buffer = [0u8; 4096];
        if let Ok(read @ 1..) = stream.read(&mut buffer) {
            let request = String::from_utf8_lossy(&buffer[..read]);
            lines
                .0
                .extend(request.split("\r\n").next().map(str::to_owned));
            let _ = stream.write_all(http_ok_response("pong").as_bytes());
        }
        lines
    })
}

/// Test 3 over HTTP/2: on a host whose only frontend is `/`, each spelling is
/// answered 200 on its own stream and reaches the backend with its `:path`
/// unchanged.
fn try_h2_a_single_catch_all_frontend_forwards_every_spelling_unchanged() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let front_socket: SocketAddr = front_address.clone().into();
    let back_address = create_local_address();
    let mut worker = https_worker(
        "CANONICAL-H2-ONE",
        Worker::default_cluster(CLUSTER),
        &[Worker::default_http_frontend(CLUSTER, front_socket)],
        front_address,
        back_address,
    );
    let mut backend = AsyncBackend::spawn_detached_backend(
        "CANONICAL_H2_ONE_BACKEND",
        back_address,
        RequestLines::default(),
        recording_handler(),
    );

    let paths = [
        "//a/./b",
        "/%61/x",
        "/a/../../b?c=/../d",
        "/%61dmin/../x",
        "/files/a%2Fb.txt",
        "/x%2F..%2F..%2Fy",
        "/a%5Cb",
        "/x\\..\\..\\y",
        "/%40admin/x",
    ];
    let frames = h2_streams(front_socket, &paths);
    log_frames("CANONICAL-H2-ONE", &frames);
    let mut failed = contains_goaway(&frames);
    for (path, stream_id) in paths.iter().zip((1u32..).step_by(2)) {
        let answered = stream_status_matches(&frames, stream_id, 200);
        println!("CANONICAL-H2-ONE stream {stream_id} GET {path} -> 200: {answered}");
        failed |= !answered;
    }

    let divergences = read_counter(&mut worker, DIVERGENCE_COUNTER);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let mut received = backend
        .stop_and_get_aggregator()
        .map(|lines| lines.0)
        .unwrap_or_default();
    received.sort();
    let mut expected: Vec<String> = paths
        .iter()
        .map(|path| format!("GET {path} HTTP/1.1"))
        .collect();
    expected.sort();
    println!(
        "CANONICAL-H2-ONE: divergences={divergences} received={received:?} stopped={stopped} failed={failed}"
    );
    if !failed && divergences == 0 && received == expected && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_a_single_catch_all_frontend_forwards_every_spelling_unchanged() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "path canonicalization: H2 single catch-all frontend forwards every spelling unchanged",
            try_h2_a_single_catch_all_frontend_forwards_every_spelling_unchanged,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 5: encoded and backslash separators, reserved and non-ASCII escapes
// =========================================================================

/// Spellings a decoding backend reads under a protected frontend: an encoded
/// `/` (Python's `unquote`, Go's `URL.Path`, Node's `decodeURIComponent`), a
/// raw `\` (Node's `URL`), an encoded `\` (IIS, by its documentation), the
/// escape of a reserved or non-ASCII byte (Go's `ParseRequestURI`, Python's
/// `unquote`), in either hex case, and the dot segments Node's `URL` reads
/// before it decodes anything. None of them may reach the backend.
const SEPARATOR_BYPASSES: &[&str] = &[
    "/%2Fadmin/secret.txt",
    "/x%2F..%2Fadmin/secret.txt",
    "/x%2f..%2fadmin/secret.txt",
    "/%5Cadmin/secret.txt",
    "/x%5C..%5Cadmin/secret.txt",
    "/x%5c..%5cadmin/secret.txt",
    "/x\\..\\admin/secret.txt",
    "/\\admin/secret.txt",
    // A WHATWG URL parser reads `\` as `/` and removes the dot segment
    // before anything decodes the escape: `/admin/secret.txt`.
    "/a%2Fa/..\\admin/secret.txt",
    "/a%2Fa\\..\\admin/secret.txt",
    "/a%5Ca/..\\admin/secret.txt",
    "/a%5Ca\\..\\admin/secret.txt",
    // The same parser, then decoding, then normalizing again.
    "/a%2Fa/../x%2F..%2Fadmin/secret.txt",
    "/%2Finternal/data.txt",
    "/x%2F..%2Finternal/data.txt",
    "/x%2f..%2finternal/data.txt",
    "/%5Cinternal/data.txt",
    "/x%5C..%5Cinternal/data.txt",
    "/x\\..\\internal/data.txt",
    // A backend that decodes `%2F` and merges slashes, and dispatches
    // without resolving dot segments, reads `/admin/../x`.
    "/%2Fadmin/../x",
    // From `/api` into `/admin`.
    "/api/a%2F..%2F..%2Fadmin/secret.txt",
    "/%40admin/x",
    "/%40admin/../x",
    "/%C3%A1rea/x",
    "/%c3%a1rea/x",
    "/%C3%a1rea/x",
];

/// The report's frontends, with `/@admin` and `/área` behind Basic auth too,
/// and `/api` open.
fn separator_frontends(front_address: SocketAddr) -> Vec<RequestHttpFrontend> {
    let mut frontends = report_frontends(front_address).to_vec();
    for path in ["/@admin", "/\u{e1}rea"] {
        frontends.push(RequestHttpFrontend {
            path: PathRule::prefix(path.to_owned()),
            required_auth: Some(true),
            ..Worker::default_http_frontend(CLUSTER, front_address)
        });
    }
    frontends.push(RequestHttpFrontend {
        path: PathRule::prefix("/api".to_owned()),
        ..Worker::default_http_frontend(CLUSTER, front_address)
    });
    frontends
}

/// The requests forwarded among the controls of tests 5 and 6, as the
/// backend must receive them: byte for byte.
const FORWARDED_CONTROLS: [&str; 5] = [
    "/files/a%2Fb.txt",
    "/api/items/a%2Fb",
    "/%252Fadmin/secret.txt",
    "/files/a\\b.txt",
    "//cdn/img.png",
];

/// To SEE THIS RED: in `Decoding::writes` (`crates/kawa/src/protocol/path.rs`)
/// return `None` for every byte that is not unreserved, make
/// `Decoding::reads_backslash` return `false`, and make `stage_reads` answer
/// `stage == Stage::AsSent`: every line answers 200 and reaches the backend,
/// as on the parent fix.
fn try_h1_encoded_and_backslash_separators_are_refused() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("SEPARATOR-H1", front_address);
    worker.send_proxy_request_type(RequestType::AddCluster(auth_cluster()));
    for frontend in separator_frontends(front_address) {
        worker.send_proxy_request_type(RequestType::AddHttpFrontend(frontend));
    }
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    worker.read_to_last();
    let mut backend = AsyncBackend::spawn_detached_backend(
        "SEPARATOR_BACKEND",
        back_address,
        RequestLines::default(),
        recording_handler(),
    );

    let mut failed = false;
    for path in SEPARATOR_BYPASSES {
        let status = h1_status(front_address, path, None);
        println!("SEPARATOR-H1 GET {path} -> {status}");
        failed |= status != "400";
    }
    for (path, authorization, expected) in [
        ("/admin/secret.txt", None, "401"),
        ("/internal/data.txt", None, "401"),
        ("/@admin/x", None, "401"),
        ("/admin/secret.txt", Some("admin:secret"), "200"),
    ]
    .into_iter()
    .chain(FORWARDED_CONTROLS.iter().map(|path| (*path, None, "200")))
    {
        let status = h1_status(front_address, path, authorization);
        println!("SEPARATOR-H1 GET {path} ({authorization:?}) -> {status}, expected {expected}");
        failed |= status != expected;
    }

    let divergences = read_counter(&mut worker, DIVERGENCE_COUNTER);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let mut received = backend
        .stop_and_get_aggregator()
        .map(|lines| lines.0)
        .unwrap_or_default();
    received.sort();
    let mut expected: Vec<String> = std::iter::once("/admin/secret.txt")
        .chain(FORWARDED_CONTROLS)
        .map(|path| format!("GET {path} HTTP/1.1"))
        .collect();
    expected.sort();
    println!(
        "SEPARATOR-H1: divergences={divergences} received={received:?} stopped={stopped} failed={failed}"
    );
    if !failed && divergences == SEPARATOR_BYPASSES.len() as i64 && received == expected && stopped
    {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h1_encoded_and_backslash_separators_are_refused() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "path canonicalization: H1 encoded and backslash separators are refused",
            try_h1_encoded_and_backslash_separators_are_refused,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 6: the same over HTTP/2
// =========================================================================

/// Test 5 as HTTP/2 streams on one connection. The HTTP/2 decoder accepts a
/// raw `\` in `:path` (it refuses control bytes only), so the backslash lines
/// reach the router and are refused there, like over HTTP/1.1.
fn try_h2_encoded_and_backslash_separators_are_refused() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let front_socket: SocketAddr = front_address.clone().into();
    let back_address = create_local_address();
    let mut worker = https_worker(
        "SEPARATOR-H2",
        auth_cluster(),
        &separator_frontends(front_socket),
        front_address,
        back_address,
    );
    let mut backend = AsyncBackend::spawn_detached_backend(
        "SEPARATOR_H2_BACKEND",
        back_address,
        RequestLines::default(),
        recording_handler(),
    );

    let controls = [
        ("/admin/secret.txt", 401),
        ("/internal/data.txt", 401),
        ("/@admin/x", 401),
    ]
    .into_iter()
    .chain(FORWARDED_CONTROLS.iter().map(|path| (*path, 200)));
    let requests: Vec<(u32, &str, u16)> = SEPARATOR_BYPASSES
        .iter()
        .map(|path| (*path, 400))
        .chain(controls)
        .zip((1u32..).step_by(2))
        .map(|((path, status), stream_id)| (stream_id, path, status))
        .collect();
    let paths: Vec<&str> = requests.iter().map(|(_, path, _)| *path).collect();
    let frames = h2_streams(front_socket, &paths);
    log_frames("SEPARATOR-H2", &frames);

    let mut failed = contains_goaway(&frames);
    for (stream_id, path, status) in &requests {
        let answered = stream_status_matches(&frames, *stream_id, *status);
        println!("SEPARATOR-H2 stream {stream_id} GET {path} -> expected {status}: {answered}");
        failed |= !answered;
    }

    let divergences = read_counter(&mut worker, DIVERGENCE_COUNTER);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let mut received = backend
        .stop_and_get_aggregator()
        .map(|lines| lines.0)
        .unwrap_or_default();
    received.sort();
    let mut expected: Vec<String> = FORWARDED_CONTROLS
        .iter()
        .map(|path| format!("GET {path} HTTP/1.1"))
        .collect();
    expected.sort();
    println!(
        "SEPARATOR-H2: divergences={divergences} received={received:?} stopped={stopped} failed={failed}"
    );
    if !failed && divergences == SEPARATOR_BYPASSES.len() as i64 && received == expected && stopped
    {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_encoded_and_backslash_separators_are_refused() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "path canonicalization: H2 encoded and backslash separators are refused",
            try_h2_encoded_and_backslash_separators_are_refused,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 7: an absolute-form target with an empty path and a query
// =========================================================================

/// kawa hands the router `?x` for `GET http://localhost?x`, and forwards the
/// target as sent. With a frontend whose `path` is omitted beside a protected
/// `path = "/"`, the router now looks the request up as `/?x`: it gets the
/// protected frontend's 401 and never reaches the backend.
///
/// To SEE THIS RED: in `Router::lookup_with_headers` (`crates/proto/src/router/mod.rs`)
/// make the `rooted` condition `false`: the request is served by the
/// path-less frontend, 200, without credentials.
fn try_h1_a_bare_query_is_routed_under_the_root() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("BARE-QUERY-H1", front_address);
    worker.send_proxy_request_type(RequestType::AddCluster(auth_cluster()));
    for frontend in [
        RequestHttpFrontend {
            required_auth: Some(true),
            ..Worker::default_http_frontend(CLUSTER, front_address)
        },
        RequestHttpFrontend {
            path: PathRule::prefix(String::new()),
            ..Worker::default_http_frontend(CLUSTER, front_address)
        },
    ] {
        worker.send_proxy_request_type(RequestType::AddHttpFrontend(frontend));
    }
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    worker.read_to_last();
    let mut backend = AsyncBackend::spawn_detached_backend(
        "BARE_QUERY_BACKEND",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );

    let mut failed = false;
    for (path, authorization, expected) in [
        ("http://localhost?x", None, "401"),
        ("http://localhost?/../admin/secret.txt", None, "401"),
        ("/", None, "401"),
        ("http://localhost?x", Some("admin:secret"), "200"),
    ] {
        let status = h1_status(front_address, path, authorization);
        println!("BARE-QUERY-H1 GET {path} ({authorization:?}) -> {status}, expected {expected}");
        failed |= status != expected;
    }

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let forwarded = backend
        .stop_and_get_aggregator()
        .map_or(usize::MAX, |aggregator| aggregator.requests_received);
    println!("BARE-QUERY-H1: forwarded={forwarded} stopped={stopped} failed={failed}");
    if !failed && forwarded == 1 && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h1_a_bare_query_is_routed_under_the_root() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "path canonicalization: H1 a bare query is routed under the root",
            try_h1_a_bare_query_is_routed_under_the_root,
        ),
        State::Success,
    );
}
