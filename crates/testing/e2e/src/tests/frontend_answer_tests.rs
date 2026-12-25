//! End-to-end coverage for the `redirect = answer` frontend policy
//! (sozu-proxy/sozu#1962): a frontend answers a fixed status (403, 404, 500
//! or 503) itself and never contacts a backend, while a broader frontend of
//! the same hostname keeps forwarding.
//!
//! ## Test list
//! 1. [`test_answer_h1_methods_and_bodies`] — HTTP/1.1: GET, HEAD, a
//!    `Content-Length` body, a chunked body and `Expect: 100-continue` are all
//!    answered 500 by the more specific frontend, a request to the broader one
//!    is forwarded, the backend sees that request only, and `http.500.errors`
//!    counts every answer.
//! 2. [`test_answer_statuses_clusterless_and_listener_template`] — every
//!    supported status, bound or clusterless (never a 401), rendered from the
//!    listener's `answers` template and never from the cluster's.
//! 3. [`test_answer_h2c_with_and_without_data`] — cleartext HTTP/2 by prior
//!    knowledge: a GET without DATA and a POST with DATA are answered 500 on
//!    the same connection that then forwards a third request.
//! 4. [`test_answer_https_h2_multiplexed`] — HTTPS HTTP/2 raw frames: two
//!    answered streams, one with DATA, and a forwarded one share a connection
//!    that never sees a GOAWAY.
//! 5. [`test_answer_https_keeps_hsts_drops_frontend_header_edits`] — HTTPS
//!    over HTTP/1.1 and HTTP/2: the answer carries the frontend's HSTS header
//!    and none of its ordinary response header edits.
//! 6. [`test_answer_to_head_has_no_body`] — a HEAD request is answered with
//!    the head alone, over HTTP/1.1 on a connection that then answers a GET,
//!    and over HTTP/2.
//! 7. [`test_answers_go_on_past_the_size_of_the_buffer`] — HTTP/1.1, with a
//!    template that keeps the connection open: a connection carries more
//!    requests than the buffer holds, one at a time or all at once.
//! 8. [`test_answer_without_a_length_ends_with_the_connection`] — HTTP/1.1,
//!    with a template that states neither a length nor `close`: a GET is
//!    answered with the page as it is written and then the close, a HEAD with
//!    the head alone on a connection that stays open.

use std::{
    collections::BTreeMap,
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use http_body_util::{BodyExt, Full};
use hyper::{Method, StatusCode, body::Bytes};
use hyper_util::rt::{TokioExecutor, TokioIo};
use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, Cluster, Header, HeaderPosition, HstsConfig, ListenerType, PathRule,
        RedirectPolicy, RequestHttpFrontend, RulePosition, request::RequestType,
    },
};

use crate::{
    mock::{aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend},
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, tests::create_local_address},
};

use super::h2_security_sni::read_counter;

/// Budget for one answered or forwarded exchange to complete.
const EXCHANGE_DEADLINE: Duration = Duration::from_secs(5);

/// The cluster every bound frontend of these tests belongs to.
const CLUSTER_ID: &str = "answer_cluster";

/// The body the forwarding backend answers with.
const BACKEND_BODY: &str = "pong-answer";

/// Path prefix of the answering frontend. The broader `/` frontend of the
/// same hostname forwards.
const ANSWER_PATH: &str = "/broken";

/// The metric the 500 answer increments (`names::http::ERR_500`,
/// `crates/lib/src/metrics/names.rs`).
const ERR_500_METRIC: &str = "http.500.errors";

/// The answering frontend: `localhost` + [`ANSWER_PATH`], bound to
/// [`CLUSTER_ID`], answering `status`.
fn answer_frontend(front_address: SocketAddr, status: u32) -> RequestHttpFrontend {
    RequestHttpFrontend {
        path: PathRule::prefix(ANSWER_PATH.to_owned()),
        redirect: Some(RedirectPolicy::Answer as i32),
        answer_status: Some(status),
        ..Worker::default_http_frontend(CLUSTER_ID, front_address)
    }
}

/// A clusterless frontend for `hostname` answering `status`.
fn clusterless_answer_frontend(
    front_address: SocketAddr,
    hostname: &str,
    status: u32,
) -> RequestHttpFrontend {
    RequestHttpFrontend {
        cluster_id: None,
        address: front_address.into(),
        hostname: hostname.to_owned(),
        path: PathRule::prefix("/".to_owned()),
        position: RulePosition::Tree.into(),
        redirect: Some(RedirectPolicy::Answer as i32),
        answer_status: Some(status),
        ..Default::default()
    }
}

/// An HTTP listener at a fresh address, [`CLUSTER_ID`] with one HTTP/1.1
/// backend, a forwarding `localhost` `/` frontend and an answering
/// `localhost` [`ANSWER_PATH`] frontend answering 500.
///
/// `listener_answers` are added to the listener's `answers` templates and
/// `cluster_answers` to the cluster's.
fn setup_http(
    name: &str,
    h2c_prior_knowledge: bool,
    listener_answers: BTreeMap<String, String>,
    cluster_answers: BTreeMap<String, String>,
) -> (Worker, AsyncBackend<SimpleAggregator>, SocketAddr) {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_http_config(front_address);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    let mut builder = ListenerBuilder::new_http(front_address.into());
    if h2c_prior_knowledge {
        builder.with_h2c_prior_knowledge(true);
    }
    let mut listener = builder.to_http(None).expect("valid HTTP listener");
    listener.answers.extend(listener_answers);
    worker.send_proxy_request_type(RequestType::AddHttpListener(listener));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        answers: cluster_answers,
        ..Worker::default_cluster(CLUSTER_ID)
    }));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(Worker::default_http_frontend(
        CLUSTER_ID,
        front_address,
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(answer_frontend(
        front_address,
        500,
    )));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER_ID,
        format!("{CLUSTER_ID}-0"),
        back_address,
        None,
    )));
    let backend = AsyncBackend::spawn_detached_backend(
        format!("{name}-BACKEND"),
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler(BACKEND_BODY),
    );
    worker.read_to_last();
    (worker, backend, front_address)
}

/// Stop the worker and the backend; return how many requests the backend
/// received and whether the worker stopped.
fn teardown(mut worker: Worker, mut backend: AsyncBackend<SimpleAggregator>) -> (usize, bool) {
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let requests_received = backend
        .stop_and_get_aggregator()
        .map(|aggregator| aggregator.requests_received)
        .unwrap_or_default();
    (requests_received, stopped)
}

/// Send `request` on a fresh connection and read until sozu closes it, the
/// response is complete, or [`EXCHANGE_DEADLINE`] elapses, across as many
/// reads as the response takes.
///
/// A response is complete once its head and `Content-Length` bytes arrived;
/// `head_only` (a HEAD request) completes it at the end of its head.
fn h1_exchange(front_address: SocketAddr, request: &[u8], head_only: bool) -> String {
    let mut stream = TcpStream::connect(front_address).expect("connect to the HTTP frontend");
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");
    stream.write_all(request).expect("send the request");

    let started = Instant::now();
    let mut received = Vec::new();
    let mut buf = [0u8; 4096];
    while started.elapsed() < EXCHANGE_DEADLINE {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
        if h1_response_complete(&received, head_only) {
            break;
        }
    }
    String::from_utf8_lossy(&received).into_owned()
}

/// Whether `received` holds a whole response: its head, then
/// `Content-Length` body bytes unless `head_only`.
fn h1_response_complete(received: &[u8], head_only: bool) -> bool {
    let Some(head_end) = received.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    if head_only {
        return true;
    }
    let head = String::from_utf8_lossy(&received[..head_end]).to_ascii_lowercase();
    head.lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .is_some_and(|body_len| received.len() >= head_end + 4 + body_len)
}

fn h1_request(method: &str, path: &str, extra_headers: &str, body: &str) -> Vec<u8> {
    format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n{extra_headers}\r\n{body}").into_bytes()
}

// ═════════════════════════════════════════════════════════════════════
// 1. HTTP/1.1 — every request shape answered, the broader route forwarded
// ═════════════════════════════════════════════════════════════════════

fn try_answer_h1_methods_and_bodies() -> State {
    let (mut worker, backend, front_address) =
        setup_http("ANSWER-H1", false, BTreeMap::new(), BTreeMap::new());
    let before = read_counter(&mut worker, ERR_500_METRIC);

    let cases: [(&str, Vec<u8>, bool); 5] = [
        ("GET", h1_request("GET", "/broken/page", "", ""), false),
        ("HEAD", h1_request("HEAD", "/broken", "", ""), true),
        (
            "POST with a Content-Length body",
            h1_request("POST", "/broken", "Content-Length: 4\r\n", "ping"),
            false,
        ),
        (
            "POST with a chunked body",
            h1_request(
                "POST",
                "/broken",
                "Transfer-Encoding: chunked\r\n",
                "4\r\nping\r\n0\r\n\r\n",
            ),
            false,
        ),
        // The client waits for a `100 Continue` before it sends the body. The
        // answer must come first, and must be the 500 (sozu never emits a 100
        // itself: a forwarded request gets it from the backend).
        (
            "POST with Expect: 100-continue",
            h1_request(
                "POST",
                "/broken",
                "Content-Length: 4\r\nExpect: 100-continue\r\n",
                "",
            ),
            false,
        ),
    ];
    let mut answered = 0;
    for (label, request, head_only) in &cases {
        let response = h1_exchange(front_address, request, *head_only);
        let status_ok = response.starts_with("HTTP/1.1 500 ");
        let body_ok = *head_only || response.contains("<h1>500 Internal Server Error</h1>");
        if status_ok && body_ok {
            answered += 1;
        } else {
            eprintln!("{label}: expected the built-in 500 answer, got:\n{response}");
        }
    }

    let forwarded = h1_exchange(front_address, &h1_request("GET", "/", "", ""), false);
    let forwarded_ok = forwarded.starts_with("HTTP/1.1 200 ") && forwarded.contains(BACKEND_BODY);
    if !forwarded_ok {
        eprintln!("GET / must reach the backend, got:\n{forwarded}");
    }

    let delta = read_counter(&mut worker, ERR_500_METRIC) - before;
    let (requests_received, stopped) = teardown(worker, backend);

    if answered == cases.len()
        && forwarded_ok
        && requests_received == 1
        && delta == cases.len() as i64
        && stopped
    {
        State::Success
    } else {
        eprintln!(
            "answered={answered}/{} forwarded_ok={forwarded_ok} \
             requests_received={requests_received} {ERR_500_METRIC} delta={delta} \
             stopped={stopped}",
            cases.len()
        );
        State::Fail
    }
}

#[test]
fn test_answer_h1_methods_and_bodies() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "answer frontend H1 methods and bodies",
            try_answer_h1_methods_and_bodies
        ),
        State::Success
    );
}

// ═════════════════════════════════════════════════════════════════════
// 2. Every status, bound or clusterless, from the listener's template
// ═════════════════════════════════════════════════════════════════════

/// The marker of the listener's 500 template.
const LISTENER_500_TAG: &str = "listener-500-tag";

/// The marker of the cluster's 500 template, which an answer never uses.
const CLUSTER_500_TAG: &str = "cluster-500-tag";

fn try_answer_statuses_clusterless_and_listener_template() -> State {
    let listener_answers = BTreeMap::from([(
        "500".to_owned(),
        format!(
            "HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n\r\n{LISTENER_500_TAG}"
        ),
    )]);
    let cluster_answers = BTreeMap::from([(
        "500".to_owned(),
        format!("HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n\r\n{CLUSTER_500_TAG}"),
    )]);
    let (mut worker, backend, front_address) =
        setup_http("ANSWER-STATUSES", false, listener_answers, cluster_answers);
    for (hostname, status) in [
        ("closed.example.com", 403),
        ("gone.example.com", 404),
        ("maintenance.example.com", 503),
    ] {
        worker.send_proxy_request_type(RequestType::AddHttpFrontend(clusterless_answer_frontend(
            front_address,
            hostname,
            status,
        )));
    }
    worker.read_to_last();

    let mut failures = Vec::new();

    // Bound to a cluster that overrides "500": the listener's template wins.
    let bound = h1_exchange(front_address, &h1_request("GET", "/broken", "", ""), false);
    if !(bound.starts_with("HTTP/1.1 500 ")
        && bound.contains(LISTENER_500_TAG)
        && !bound.contains(CLUSTER_500_TAG))
    {
        failures.push(format!(
            "bound 500 must render the listener template, got:\n{bound}"
        ));
    }

    // Clusterless: the configured status, never the clusterless 401.
    for (hostname, status_line) in [
        ("closed.example.com", "HTTP/1.1 403 "),
        ("gone.example.com", "HTTP/1.1 404 "),
        ("maintenance.example.com", "HTTP/1.1 503 "),
    ] {
        let request = format!("GET /any HTTP/1.1\r\nHost: {hostname}\r\n\r\n");
        let response = h1_exchange(front_address, request.as_bytes(), false);
        if !response.starts_with(status_line) {
            failures.push(format!(
                "{hostname} must answer {status_line:?}, got:\n{response}"
            ));
        }
    }

    let (requests_received, stopped) = teardown(worker, backend);
    if requests_received != 0 {
        failures.push(format!(
            "no answered request may reach the backend, it saw {requests_received}"
        ));
    }

    if failures.is_empty() && stopped {
        State::Success
    } else {
        eprintln!("stopped={stopped}\n{}", failures.join("\n"));
        State::Fail
    }
}

#[test]
fn test_answer_statuses_clusterless_and_listener_template() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "answer frontend statuses, clusterless, listener template",
            try_answer_statuses_clusterless_and_listener_template
        ),
        State::Success
    );
}

// ═════════════════════════════════════════════════════════════════════
// 3. Cleartext HTTP/2 by prior knowledge, with and without DATA
// ═════════════════════════════════════════════════════════════════════

/// Send `requests` in order on ONE cleartext HTTP/2 connection opened by
/// prior knowledge; return each status and body.
fn h2c_exchanges(
    front_address: SocketAddr,
    requests: &[(Method, &str, &'static str)],
) -> Result<Vec<(StatusCode, String)>, String> {
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let exchange = async {
            let stream = tokio::net::TcpStream::connect(front_address)
                .await
                .map_err(|e| format!("connect: {e}"))?;
            let (mut sender, connection) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                    .await
                    .map_err(|e| format!("h2c handshake: {e}"))?;
            tokio::spawn(connection);

            let mut responses = Vec::new();
            for (method, path, body) in requests {
                // An empty `Full` is the end of the stream at once: the
                // HEADERS frame carries END_STREAM and no DATA follows.
                let request = hyper::Request::builder()
                    .method(method.clone())
                    .uri(format!("http://localhost:{}{path}", front_address.port()))
                    .body(Full::new(Bytes::from_static(body.as_bytes())))
                    .map_err(|e| format!("request: {e}"))?;
                let response = sender
                    .send_request(request)
                    .await
                    .map_err(|e| format!("{method} {path}: {e}"))?;
                let status = response.status();
                let body = response
                    .into_body()
                    .collect()
                    .await
                    .map_err(|e| format!("{method} {path} body: {e}"))?
                    .to_bytes();
                responses.push((status, String::from_utf8_lossy(&body).into_owned()));
            }
            Ok(responses)
        };
        tokio::time::timeout(EXCHANGE_DEADLINE, exchange)
            .await
            .map_err(|_| format!("h2c exchanges timed out after {EXCHANGE_DEADLINE:?}"))?
    })
}

fn try_answer_h2c_with_and_without_data() -> State {
    let (mut worker, backend, front_address) =
        setup_http("ANSWER-H2C", true, BTreeMap::new(), BTreeMap::new());
    let before = read_counter(&mut worker, ERR_500_METRIC);

    let result = h2c_exchanges(
        front_address,
        &[
            (Method::GET, "/broken", ""),
            (Method::POST, "/broken", "ping"),
            (Method::GET, "/", ""),
        ],
    );
    println!("h2c answer: {result:?}");
    let served = match &result {
        Ok(responses) => {
            matches!(
                responses.as_slice(),
                [
                    (StatusCode::INTERNAL_SERVER_ERROR, without_data),
                    (StatusCode::INTERNAL_SERVER_ERROR, with_data),
                    (StatusCode::OK, forwarded),
                ] if without_data.contains("<h1>500 Internal Server Error</h1>")
                    && with_data.contains("<h1>500 Internal Server Error</h1>")
                    && forwarded == BACKEND_BODY
            )
        }
        Err(_) => false,
    };

    let delta = read_counter(&mut worker, ERR_500_METRIC) - before;
    let (requests_received, stopped) = teardown(worker, backend);
    if served && delta == 2 && requests_received == 1 && stopped {
        State::Success
    } else {
        eprintln!(
            "served={served} {ERR_500_METRIC} delta={delta} \
             requests_received={requests_received} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_answer_h2c_with_and_without_data() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "answer frontend h2c with and without DATA",
            try_answer_h2c_with_and_without_data
        ),
        State::Success
    );
}

// ═════════════════════════════════════════════════════════════════════
// 4. HTTPS HTTP/2 — answered and forwarded streams share a connection
// ═════════════════════════════════════════════════════════════════════

/// HPACK block for `{method} https://localhost{path}`: `:method` (GET 0x82,
/// POST 0x83) and `:scheme https` from the static table, `:path` as a literal
/// without indexing on static name 4, `:authority localhost` as a literal.
fn h2_headers_block(post: bool, path: &str) -> Vec<u8> {
    let path_len = u8::try_from(path.len()).expect("test path must fit a 7-bit length");
    assert!(
        path_len < 0x7f,
        "test path must fit a single-octet HPACK length"
    );
    let mut block = vec![if post { 0x83 } else { 0x82 }, 0x87, 0x04, path_len];
    block.extend_from_slice(path.as_bytes());
    block.extend_from_slice(&[0x41, 0x09]);
    block.extend_from_slice(b"localhost");
    block
}

fn try_answer_https_h2_multiplexed() -> State {
    use super::h2_utils::{
        H2Frame, collect_response_frames, contains_goaway, h2_handshake, log_frames,
        raw_h2_connection, setup_h2_test, stream_status_matches,
    };

    let (mut worker, mut backends, front_port) = setup_h2_test("ANSWER-H2-TLS", 1);
    let front_address: SocketAddr = format!("127.0.0.1:{front_port}")
        .parse()
        .expect("front address must parse");
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        path: PathRule::prefix(ANSWER_PATH.to_owned()),
        redirect: Some(RedirectPolicy::Answer as i32),
        answer_status: Some(503),
        ..Worker::default_http_frontend("cluster_0", front_address)
    }));
    worker.read_to_last();

    let mut tls = raw_h2_connection(front_address);
    h2_handshake(&mut tls);
    let frames_out = [
        H2Frame::headers(1, h2_headers_block(false, "/broken"), true, true),
        H2Frame::headers(3, h2_headers_block(true, "/broken"), true, false),
        H2Frame::data(3, b"ping".to_vec(), true),
        H2Frame::headers(5, h2_headers_block(false, "/"), true, true),
    ];
    for frame in &frames_out {
        tls.write_all(&frame.encode())
            .expect("send a request frame");
    }
    tls.flush().expect("flush the requests");

    let frames = collect_response_frames(&mut tls, 200, 8, 250);
    log_frames("answer H2", &frames);
    let without_data = stream_status_matches(&frames, 1, 503);
    let with_data = stream_status_matches(&frames, 3, 503);
    let forwarded = stream_status_matches(&frames, 5, 200);
    let goaway = contains_goaway(&frames);

    drop(tls);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let requests_received = backends
        .iter_mut()
        .filter_map(|backend| backend.stop_and_get_aggregator())
        .map(|aggregator| aggregator.requests_received)
        .sum::<usize>();

    if without_data && with_data && forwarded && !goaway && requests_received == 1 && stopped {
        State::Success
    } else {
        eprintln!(
            "expected 503 on 1 and 3, 200 on 5, no GOAWAY and one backend request; \
             without_data={without_data} with_data={with_data} forwarded={forwarded} \
             goaway={goaway} requests_received={requests_received} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_answer_https_h2_multiplexed() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "answer frontend HTTPS H2 multiplexed",
            try_answer_https_h2_multiplexed
        ),
        State::Success
    );
}

// ═════════════════════════════════════════════════════════════════════
// 5. HTTPS — the answer keeps HSTS, drops the frontend's header edits
// ═════════════════════════════════════════════════════════════════════

/// The rendered value of [`hsts_one_year`].
const EXPECTED_HSTS_VALUE: &str = "max-age=31536000; includeSubDomains";

fn hsts_one_year() -> HstsConfig {
    HstsConfig {
        enabled: Some(true),
        max_age: Some(31_536_000),
        include_subdomains: Some(true),
        preload: None,
        force_replace_backend: None,
    }
}

fn try_answer_https_keeps_hsts_drops_frontend_header_edits() -> State {
    use super::h2_utils::setup_h2_test;
    use crate::mock::https_client::{
        build_h2_client, build_https_client, resolve_request_with_headers,
    };

    let (mut worker, mut backends, front_port) = setup_h2_test("ANSWER-HSTS", 1);
    let front_address: SocketAddr = format!("127.0.0.1:{front_port}")
        .parse()
        .expect("front address must parse");
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        path: PathRule::prefix(ANSWER_PATH.to_owned()),
        redirect: Some(RedirectPolicy::Answer as i32),
        answer_status: Some(403),
        hsts: Some(hsts_one_year()),
        headers: vec![Header {
            position: HeaderPosition::Response as i32,
            key: "X-Frontend-Edit".to_owned(),
            val: "applied".to_owned(),
        }],
        ..Worker::default_http_frontend("cluster_0", front_address)
    }));
    worker.read_to_last();

    let uri: hyper::Uri = format!("https://localhost:{front_port}/broken")
        .parse()
        .expect("valid uri");
    let mut failures = Vec::new();
    for (label, client) in [("H1", build_https_client()), ("H2", build_h2_client())] {
        match resolve_request_with_headers(&client, uri.to_owned()) {
            Some((status, headers, _body)) => {
                let sts = headers.get("strict-transport-security");
                let edit = headers.get("x-frontend-edit");
                if status.as_u16() != 403
                    || !sts.is_some_and(|v| v.as_bytes() == EXPECTED_HSTS_VALUE.as_bytes())
                    || edit.is_some()
                {
                    failures.push(format!(
                        "{label}: expected 403 + STS {EXPECTED_HSTS_VALUE:?} and no \
                         X-Frontend-Edit, got status={status} sts={sts:?} edit={edit:?}"
                    ));
                }
            }
            None => failures.push(format!("{label}: the HTTPS request failed entirely")),
        }
    }

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let requests_received = backends
        .iter_mut()
        .filter_map(|backend| backend.stop_and_get_aggregator())
        .map(|aggregator| aggregator.requests_received)
        .sum::<usize>();
    if requests_received != 0 {
        failures.push(format!(
            "no answered request may reach the backend, it saw {requests_received}"
        ));
    }

    if failures.is_empty() && stopped {
        State::Success
    } else {
        eprintln!("stopped={stopped}\n{}", failures.join("\n"));
        State::Fail
    }
}

#[test]
fn test_answer_https_keeps_hsts_drops_frontend_header_edits() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "answer frontend HTTPS keeps HSTS, drops header edits",
            try_answer_https_keeps_hsts_drops_frontend_header_edits
        ),
        State::Success
    );
}

// ═════════════════════════════════════════════════════════════════════
// 6. HEAD — the head of the answer, without its body
// ═════════════════════════════════════════════════════════════════════

/// An answer page that keeps the connection open: the bytes that follow the
/// head of the answer to a HEAD request are read as the next response.
fn try_answer_to_head_has_no_body_h1() -> State {
    let length = format!("Content-Length: {}\r\n", LISTENER_500_TAG.len());
    let page = format!("HTTP/1.1 500 Internal Server Error\r\n{length}\r\n{LISTENER_500_TAG}");
    let (worker, backend, front_address) = setup_http(
        "ANSWER-HEAD",
        false,
        BTreeMap::from([("500".to_owned(), page)]),
        BTreeMap::new(),
    );

    let mut stream = TcpStream::connect(front_address).expect("connect to the HTTP frontend");
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");
    let mut exchange = |method: &str| {
        stream
            .write_all(&h1_request(method, "/broken", "", ""))
            .expect("send the request");
        let started = Instant::now();
        let mut received = Vec::new();
        let mut buf = [0u8; 4096];
        while started.elapsed() < EXCHANGE_DEADLINE {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => received.extend_from_slice(&buf[..n]),
                // Nothing more within the read timeout: whatever follows the
                // head has arrived with it.
                Err(_) if h1_response_complete(&received, method == "HEAD") => break,
                Err(_) => {}
            }
        }
        String::from_utf8_lossy(&received).into_owned()
    };
    let head = exchange("HEAD");
    let get = exchange("GET");
    let (_, stopped) = teardown(worker, backend);

    let head_ok = head.starts_with("HTTP/1.1 500 ")
        && head.contains(&length)
        && head.find("\r\n\r\n") == Some(head.len() - 4);
    let get_ok = get.starts_with("HTTP/1.1 500 ")
        && get.contains(&length)
        && get.ends_with(&format!("\r\n\r\n{LISTENER_500_TAG}"));
    if head_ok && get_ok && stopped {
        State::Success
    } else {
        eprintln!("HEAD: {head:?}\nGET: {get:?}\nstopped={stopped}");
        State::Fail
    }
}

fn try_answer_to_head_has_no_body_h2() -> State {
    use super::h2_utils::{
        H2_FLAG_END_STREAM, H2_FRAME_DATA, H2_FRAME_HEADERS, H2Frame, collect_response_frames,
        h2_handshake, raw_h2_connection, setup_h2_test, stream_status_matches,
    };

    let (mut worker, _backends, front_port) = setup_h2_test("ANSWER-HEAD-H2", 1);
    let front_address: SocketAddr = ([127, 0, 0, 1], front_port).into();
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        path: PathRule::prefix(ANSWER_PATH.to_owned()),
        redirect: Some(RedirectPolicy::Answer as i32),
        answer_status: Some(503),
        ..Worker::default_http_frontend("cluster_0", front_address)
    }));
    worker.read_to_last();

    let mut tls = raw_h2_connection(front_address);
    h2_handshake(&mut tls);
    // `:method HEAD`, a literal on the static name 2, in place of the indexed
    // `:method GET`.
    let mut block = b"\x02\x04HEAD".to_vec();
    block.extend_from_slice(&h2_headers_block(false, "/broken")[1..]);
    tls.write_all(&H2Frame::headers(1, block, true, true).encode())
        .expect("send the request");
    tls.flush().expect("flush the request");
    let frames = collect_response_frames(&mut tls, 200, 1, 250);

    drop(tls);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let answered = stream_status_matches(&frames, 1, 503);
    let ended = frames.iter().any(|(kind, flags, id, _)| {
        *id == 1
            && matches!(*kind, H2_FRAME_HEADERS | H2_FRAME_DATA)
            && flags & H2_FLAG_END_STREAM != 0
    });
    let body = frames
        .iter()
        .filter(|(kind, _, id, _)| *kind == H2_FRAME_DATA && *id == 1)
        .map(|(_, _, _, payload)| payload.len())
        .sum::<usize>();
    if answered && ended && body == 0 && stopped {
        State::Success
    } else {
        eprintln!("answered={answered} ended={ended} body={body} stopped={stopped}");
        State::Fail
    }
}

#[test]
fn test_answer_to_head_has_no_body() {
    for (protocol, attempt) in [
        (
            "HTTP/1.1",
            try_answer_to_head_has_no_body_h1 as fn() -> State,
        ),
        ("HTTP/2", try_answer_to_head_has_no_body_h2),
    ] {
        assert_eq!(
            repeat_until_error_or(2, "the answer to a HEAD request has no body", attempt),
            State::Success,
            "{protocol}"
        );
    }
}

// ═════════════════════════════════════════════════════════════════════
// 7. One connection, more requests than its buffer holds
// ═════════════════════════════════════════════════════════════════════

/// Sozu writes none of the requests it answers itself, and their bytes used to
/// stay in the buffer of the connection. Once 16 393 of them had come, the
/// next request could not be read whole and was answered 408 at the frontend
/// timeout.
///
/// TO SEE THIS RED, drop `stream.front.consume(0)` from the keep-alive arm of
/// `ConnectionH1::handle_write` (`crates/lib/src/protocol/mux/h1.rs`).
fn try_answers_go_on_past_the_size_of_the_buffer() -> State {
    const REQUESTS: usize = 40;
    // No `Connection: close`, so the connection is kept.
    const ANSWER: &str = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 8\r\n\r\nanswered";
    let answers = BTreeMap::from([("500".to_owned(), ANSWER.to_owned())]);
    let (worker, backend, front_address) =
        setup_http("ANSWER-KEEP-ALIVE", false, answers, BTreeMap::new());
    let fill = format!("X-Fill: {}\r\n", "f".repeat(1_000));
    let request = h1_request("GET", "/broken", &fill, "");

    let mut failures = Vec::new();
    for at_once in [1, REQUESTS] {
        let mut stream = TcpStream::connect(front_address).expect("connect to the HTTP frontend");
        stream
            .set_read_timeout(Some(EXCHANGE_DEADLINE))
            .expect("set read timeout");
        for sent in (0..REQUESTS).step_by(at_once) {
            stream
                .write_all(&request.repeat(at_once))
                .expect("send the requests");
            let expected = ANSWER.repeat(at_once);
            let mut received = vec![0; expected.len()];
            let read = stream.read_exact(&mut received);
            if read.is_err() || received != expected.as_bytes() {
                failures.push(format!(
                    "{at_once} at once, after {sent} of them: {read:?}, {:?}",
                    String::from_utf8_lossy(&received)
                ));
                break;
            }
        }
    }

    let (requests_received, stopped) = teardown(worker, backend);
    if failures.is_empty() && requests_received == 0 && stopped {
        State::Success
    } else {
        eprintln!(
            "requests_received={requests_received} stopped={stopped}\n{}",
            failures.join("\n")
        );
        State::Fail
    }
}

#[test]
fn test_answers_go_on_past_the_size_of_the_buffer() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "answer frontend: a connection carries more requests than its buffer holds",
            try_answers_go_on_past_the_size_of_the_buffer
        ),
        State::Success
    );
}

// ═════════════════════════════════════════════════════════════════════
// 8. A page that states no length — its end is the close
// ═════════════════════════════════════════════════════════════════════

/// An HTTP/1.1 client reads an answer without a length until the connection
/// closes (RFC 9112 §6.3 rule 8). Sozu used to keep the connection open behind
/// such a page: the client waited for the frontend timeout, 60 seconds by
/// default, and read the answer to a request sent behind as more of the page.
///
/// TO SEE THIS RED, replace `states_its_length(&rendered)` with `true` in
/// `set_default_answer_with_retry_after`
/// (`crates/lib/src/protocol/mux/answers.rs`).
fn try_answer_without_a_length_ends_with_the_connection() -> State {
    const HEAD: &str = "HTTP/1.1 500 Internal Server Error\r\nX-Page: unframed\r\n\r\n";
    let page = format!("{HEAD}{LISTENER_500_TAG}");
    let (worker, backend, front_address) = setup_http(
        "ANSWER-UNFRAMED",
        false,
        BTreeMap::from([("500".to_owned(), page.to_owned())]),
        BTreeMap::new(),
    );
    let connect = || {
        let stream = TcpStream::connect(front_address).expect("connect to the HTTP frontend");
        stream
            .set_read_timeout(Some(EXCHANGE_DEADLINE))
            .expect("set read timeout");
        stream
    };
    let get = h1_request("GET", "/broken", "", "");
    let mut failures = Vec::new();

    // Alone, then with another request behind it, which a new connection has
    // to carry again (RFC 9112 §9.3.2).
    for at_once in [1, 2] {
        let mut stream = connect();
        stream
            .write_all(&get.repeat(at_once))
            .expect("send the requests");
        let mut received = Vec::new();
        let read = stream.read_to_end(&mut received);
        if read.is_err() || received != page.as_bytes() {
            failures.push(format!(
                "GET, {at_once} at once: {read:?}, {:?}",
                String::from_utf8_lossy(&received)
            ));
        }
    }

    // The end of its head is the end of the answer to a HEAD (rule 1).
    let mut stream = connect();
    for sent in 0..2 {
        stream
            .write_all(&h1_request("HEAD", "/broken", "", ""))
            .expect("send the request");
        let mut received = vec![0; HEAD.len()];
        let read = stream.read_exact(&mut received);
        if read.is_err() || received != HEAD.as_bytes() {
            failures.push(format!(
                "HEAD, after {sent} of them: {read:?}, {:?}",
                String::from_utf8_lossy(&received)
            ));
            break;
        }
    }
    drop(stream);

    let (requests_received, stopped) = teardown(worker, backend);
    if failures.is_empty() && requests_received == 0 && stopped {
        State::Success
    } else {
        eprintln!(
            "requests_received={requests_received} stopped={stopped}\n{}",
            failures.join("\n")
        );
        State::Fail
    }
}

#[test]
fn test_answer_without_a_length_ends_with_the_connection() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "answer frontend: a page without a length ends with the connection",
            try_answer_without_a_length_ends_with_the_connection
        ),
        State::Success
    );
}
