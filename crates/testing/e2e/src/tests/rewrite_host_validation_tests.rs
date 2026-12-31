//! End-to-end coverage for the shape check on the host a frontend's
//! `rewrite_host` produces, over HTTP/1.1 and HTTP/2.
//!
//! A `$PATH[n]` capture copies request bytes into the host raw, and that host
//! is used twice: as the authority sent to the backend (`Host` on an HTTP/1.1
//! backend) and as the authority of a redirect `Location`. Before the check,
//! `rewrite_host = "$PATH[1].internal"` on `path = "/t/(.*)"` answered
//! `GET /t/a@evil.example/x` with
//! `Location: http://a@evil.example/x.internal/t/a@evil.example/x`, an open
//! redirect to `evil.example`; a forwarding frontend of the same shape sent
//! the backend `Host: a@evil.example/x.internal` for
//! `GET /t/a@evil.example/x`, and the prefix rule `/p/` sent
//! `Host: evil.example?.internal` for `GET /p/evil.example?`.
//!
//! Every such request is now answered 400 by `Router::route_from_request`
//! (`crates/proto/src/protocol/mux/router.rs`), counted in
//! `http.rewritten_host_refused`, and reaches neither the backend nor a
//! `Location`. A `#` or SP the request carries never reaches the rewrite: the
//! HTTP/1.1 parser answers 400 to a target holding a `#`, counted in
//! `http.frontend.request_target_fragment`, and the HTTP/2 `:path` check
//! resets a stream whose `:path` holds SP, counted in
//! `h2.headers.rejected.invalid_path`, so the one such line of each test is
//! counted there. Each test sends every refused spelling its protocol can
//! carry and a set of control requests through one worker carrying ten
//! frontends on `localhost`:
//!
//! * (a) regex `/t/(.*)` as a permanent redirect and (b) regex `/f/(.*)`
//!   forwarding, both `$PATH[1].internal`: an unanchored capture;
//! * (c) prefix `/p/` forwarding and (d) prefix `/rp/` as a permanent
//!   redirect, both `$PATH[1].internal`: the tail of a prefix rule, which the
//!   operator cannot constrain;
//! * (e) regex `/ta/([a-z0-9-]+)/.*` as a permanent redirect and (f) regex
//!   `/fa/([a-z0-9-]+)/.*` forwarding: the anchored capture the documentation
//!   advises;
//! * (g) `$HOST[1].internal` on the regex host `/(local)host/`, `Pre`;
//! * (h) prefix `/n/` without `rewrite_host`;
//! * (i) prefix `/l/` forwarding with the literal `rewrite_host = "a b"`, which
//!   is not a host, beside (j) prefix `/` without `rewrite_host`. The literal
//!   is accepted when the frontend is added, so (i) keeps `/l/` and answers
//!   every request 400; refusing it there would let (j) serve `/l/` with a 200.
//!
//! The backend records the request line and the `Host` of every request it
//! receives, so the final assertion proves both halves at once: the controls
//! arrived with the expected host, and nothing else arrived.
//!
//! ## Test list
//! 1. [`test_rewritten_host_is_validated_h1`]
//! 2. [`test_rewritten_host_is_validated_h2`]

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, ListenerType, PathRule, RedirectPolicy, RequestHttpFrontend,
        RulePosition, request::RequestType,
    },
};

use super::{
    h2_security_sni::read_counter,
    h2_utils::{
        H2_ERROR_PROTOCOL_ERROR, H2Frame, contains_goaway, extract_rst_streams, h2_handshake,
        log_frames, raw_h2_connection, setup_h2_listener_only,
    },
    redirect_rewrite_auth_tests::h2_get_headers_for_path,
    rewrite_path_validation_tests::{
        carries_literal, collect_until_ended, contains, stream_headers, stream_status,
    },
    tests::create_local_address,
};
use crate::{
    http_utils::http_ok_response,
    mock::{aggregator::Aggregator, async_backend::BackendHandle as AsyncBackend, client::Client},
    port_registry::attach_reserved_http_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

/// The counter `Router::route_from_request` bumps on every refusal.
const REFUSED_COUNTER: &str = "http.rewritten_host_refused";

/// The counter the HTTP/1.1 parser bumps on every request-target holding a
/// `#`.
const FRAGMENT_COUNTER: &str = "http.frontend.request_target_fragment";

/// The counter the HTTP/2 `:path` check bumps on every `:path` holding a `#`
/// or SP.
const INVALID_PATH_COUNTER: &str = "h2.headers.rejected.invalid_path";

/// Request paths whose rewritten host must be refused with a 400. Frontend (a)
/// turns the first four into the hosts `a@evil.example/x.internal`,
/// `evil.example/.internal`, `evil.example?.internal` and
/// `tenant1/x.internal`, which would redirect to `evil.example` (userinfo),
/// to `evil.example` (the rest pushed into the path or the query) and to
/// `tenant1`; frontend (d) does the same from a prefix rule. Frontends (b) and
/// (c) would send the same kind of host to the backend, with a port, a
/// percent-encoding, a backslash, an empty label or a leading dot. Frontend (i)
/// would send its literal `a b`.
const REFUSED: &[&str] = &[
    "/l/x",
    "/t/a@evil.example/x",
    "/t/evil.example/",
    "/t/evil.example?",
    "/t/tenant1/x",
    "/rp/evil.example?",
    "/rp/a@evil.example/x",
    "/f/a@evil.example/x",
    "/f/evil.example?",
    "/f/evil.example:443",
    "/f/a%2Fb",
    "/f/a\\b",
    "/f/a..b",
    "/f/.a",
    "/p/evil.example?",
    "/p/a@evil.example/x",
];

/// Refused over HTTP/1.1 before routing: RFC 9112 §3.2 has no fragment in a
/// request-target, so the parser answers 400 to a target holding a `#`
/// (`HttpContext::on_request_headers`, `crates/proto/src/protocol/kawa_h1/editor.rs`)
/// and counts it in [`FRAGMENT_COUNTER`], not in [`REFUSED_COUNTER`]. Without
/// that refusal frontend (a) turns it into `evil.example#.internal`, which
/// would redirect to `evil.example`, and the rewritten-host check refuses it.
/// An HTTP/2 `:path` holding `#` is refused before routing too, so the HTTP/2
/// test does not send it.
const FRAGMENT_REFUSED: &[&str] = &["/t/evil.example#"];

/// Refused over HTTP/2 only: an HTTP/2 `:path` carries `<` `>` and UTF-8 to
/// routing, which an HTTP/1.1 request line does not.
const REFUSED_H2_ONLY: &[&str] = &["/f/<x>", "/f/\u{e9}"];

/// Refused over HTTP/2 before routing: RFC 9113 §8.3.1 makes `:path` an
/// RFC 3986 `path-absolute [ "?" query ]`, which holds no SP, so the `:path`
/// check of `pkawa::handle_header` (`crates/proto/src/protocol/mux/pkawa.rs`) resets the
/// stream with `PROTOCOL_ERROR` and counts it in [`INVALID_PATH_COUNTER`], not
/// in [`REFUSED_COUNTER`]: it gets no status and reaches no backend. Without
/// that reset frontend (b) turns it into `a b.internal`, which the
/// rewritten-host check refuses. An HTTP/1.1 request line does not carry a raw
/// space in its target, so the HTTP/1.1 test does not send it.
const INVALID_PATH_REFUSED: &[&str] = &["/f/a b"];

/// Control requests that must still be forwarded, with the `Host` the backend
/// must receive: a one-label capture on (b) and (c), the anchored capture of
/// (f), the host capture of (g), and (h) and (j) without a rewrite.
const FORWARDED: &[(&str, &str)] = &[
    ("/f/tenant1", "tenant1.internal"),
    ("/p/tenant1", "tenant1.internal"),
    ("/fa/tenant1/x", "tenant1.internal"),
    ("/h/x", "local.internal"),
    ("/n/x", "localhost"),
    ("/x", "localhost"),
];

/// The control redirects: request path and what its `Location` carries after
/// the scheme.
const REDIRECTED: &[(&str, &str)] = &[
    ("/t/tenant1", "tenant1.internal/t/tenant1"),
    ("/rp/tenant1", "tenant1.internal/rp/tenant1"),
    ("/ta/tenant1/x", "tenant1.internal/ta/tenant1/x"),
];

/// How long a client waits for a whole H1 answer.
const H1_ANSWER_BUDGET: Duration = Duration::from_secs(3);

/// The H2 client's socket read timeout while it collects answers.
const H2_READ_TIMEOUT: Duration = Duration::from_millis(100);

/// The ten frontends (a) to (j).
fn rewriting_frontends(cluster_id: &str, address: SocketAddr) -> [RequestHttpFrontend; 10] {
    let frontend = |path: PathRule, redirect: RedirectPolicy, rewrite_host: Option<&str>| {
        RequestHttpFrontend {
            path,
            position: RulePosition::Tree.into(),
            redirect: Some(redirect as i32),
            rewrite_host: rewrite_host.map(ToOwned::to_owned),
            ..Worker::default_http_frontend(cluster_id, address)
        }
    };
    let capture = Some("$PATH[1].internal");
    [
        frontend(
            PathRule::regex("/t/(.*)".to_owned()),
            RedirectPolicy::Permanent,
            capture,
        ),
        frontend(
            PathRule::regex("/f/(.*)".to_owned()),
            RedirectPolicy::Forward,
            capture,
        ),
        frontend(
            PathRule::prefix("/p/".to_owned()),
            RedirectPolicy::Forward,
            capture,
        ),
        frontend(
            PathRule::prefix("/rp/".to_owned()),
            RedirectPolicy::Permanent,
            capture,
        ),
        frontend(
            PathRule::regex("/ta/([a-z0-9-]+)/.*".to_owned()),
            RedirectPolicy::Permanent,
            capture,
        ),
        frontend(
            PathRule::regex("/fa/([a-z0-9-]+)/.*".to_owned()),
            RedirectPolicy::Forward,
            capture,
        ),
        RequestHttpFrontend {
            hostname: "/(local)host/".to_owned(),
            position: RulePosition::Pre.into(),
            ..frontend(
                PathRule::prefix("/h/".to_owned()),
                RedirectPolicy::Forward,
                Some("$HOST[1].internal"),
            )
        },
        frontend(
            PathRule::prefix("/n/".to_owned()),
            RedirectPolicy::Forward,
            None,
        ),
        frontend(
            PathRule::prefix("/l/".to_owned()),
            RedirectPolicy::Forward,
            Some("a b"),
        ),
        frontend(
            PathRule::prefix("/".to_owned()),
            RedirectPolicy::Forward,
            None,
        ),
    ]
}

/// The `<request line> | <Host>` of every request a backend received, in
/// arrival order.
#[derive(Debug, Default)]
struct RequestHosts(Vec<String>);
impl Aggregator for RequestHosts {}

/// A backend that records the request line and the `Host` value of every
/// request it reads and answers 200 `pong`.
fn recording_backend(name: &str, address: SocketAddr) -> AsyncBackend<RequestHosts> {
    AsyncBackend::spawn_detached_backend(
        name,
        address,
        RequestHosts::default(),
        Box::new(
            |mut stream: &TcpStream, _name: &str, mut seen: RequestHosts| {
                let mut buf = [0u8; 4096];
                let n = match stream.read(&mut buf) {
                    Ok(0) | Err(_) => return seen,
                    Ok(n) => n,
                };
                let head = String::from_utf8_lossy(&buf[..n]);
                let mut lines = head.split("\r\n");
                let request_line = lines.next().unwrap_or_default();
                let hosts: Vec<&str> = lines
                    .take_while(|line| !line.is_empty())
                    .filter_map(|line| line.split_once(':'))
                    .filter(|(name, _)| name.trim().eq_ignore_ascii_case("host"))
                    .map(|(_, value)| value.trim())
                    .collect();
                seen.0.push(format!("{request_line} | {}", hosts.join(" ")));
                let _ = stream.write_all(http_ok_response("pong").as_bytes());
                seen
            },
        ),
    )
}

/// What the backend must have received, sorted: one line per [`FORWARDED`]
/// control and nothing else.
fn expected_backend_lines() -> Vec<String> {
    let mut lines: Vec<String> = FORWARDED
        .iter()
        .map(|(path, host)| format!("GET {path} HTTP/1.1 | {host}"))
        .collect();
    lines.sort();
    lines
}

/// One HTTP/1.1 request on a fresh connection; `Connection: close` ends the
/// answer on EOF.
fn h1_request(front_address: SocketAddr, path: &str) -> String {
    let mut client = Client::new(
        "REWRITE-HOST-H1",
        front_address,
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
    );
    client.connect();
    client.send();
    client
        .receive_until_eof(H1_ANSWER_BUDGET)
        .unwrap_or_default()
}

// =========================================================================
// Test 1: HTTP/1.1
// =========================================================================

/// To SEE THIS RED: delete the rewritten-host check that follows the
/// rewritten-path check in `Router::route_from_request`
/// (`crates/proto/src/protocol/mux/router.rs`). Every (a) and (d) line then answers
/// 301 with a `Location` whose authority is not `<label>.internal`, every (b)
/// and (c) line answers 200 and the backend receives its client-chosen
/// `Host`, and the counter stays at zero. Or make `Frontend::new`
/// (`crates/proto/src/router/mod.rs`) refuse the literal of (i): `/l/x` then reaches
/// (j) and answers 200. Each counter is held to the check that refuses its
/// lines: delete the request-target clause of `HttpContext::on_request_headers`
/// (`crates/proto/src/protocol/kawa_h1/editor.rs`) and the [`FRAGMENT_REFUSED`] line is
/// still answered 400, by the rewritten-host check, but it is counted in
/// [`REFUSED_COUNTER`] and no longer in [`FRAGMENT_COUNTER`], so both counter
/// comparisons fail.
fn try_rewritten_host_is_validated_h1() -> State {
    const CLUSTER: &str = "rewrite_host_h1_cluster";
    let front_address = create_local_address();
    let back_address = create_local_address();

    let (config, mut listeners, state) = Worker::empty_config();
    attach_reserved_http_listener(&mut listeners, front_address);
    let mut worker = Worker::start_new_worker_owned("REWRITE-HOST-H1", config, listeners, state);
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
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(CLUSTER)));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    for frontend in rewriting_frontends(CLUSTER, front_address) {
        worker.send_proxy_request_type(RequestType::AddHttpFrontend(frontend));
    }
    worker.read_to_last();
    let mut backend = recording_backend("REWRITE-HOST-H1-BACKEND", back_address);

    let refused_before = read_counter(&mut worker, REFUSED_COUNTER);
    let fragments_before = read_counter(&mut worker, FRAGMENT_COUNTER);
    let mut answers_ok = true;
    for path in REFUSED.iter().chain(FRAGMENT_REFUSED) {
        let response = h1_request(front_address, path);
        let ok = response.starts_with("HTTP/1.1 400 ")
            && !response.to_ascii_lowercase().contains("\r\nlocation:");
        println!("REWRITE-HOST-H1 refused {path:?}: ok={ok} {response:?}");
        answers_ok &= ok;
    }
    for (path, _) in FORWARDED {
        let response = h1_request(front_address, path);
        let ok = response.starts_with("HTTP/1.1 200 ");
        println!("REWRITE-HOST-H1 forwarded {path:?}: ok={ok} {response:?}");
        answers_ok &= ok;
    }
    for (path, location) in REDIRECTED {
        let response = h1_request(front_address, path);
        let ok = response.starts_with("HTTP/1.1 301 ")
            && response
                .to_ascii_lowercase()
                .contains(&format!("\r\nlocation: http://{location}\r\n"));
        println!("REWRITE-HOST-H1 redirected {path:?}: ok={ok} {response:?}");
        answers_ok &= ok;
    }
    let refused = read_counter(&mut worker, REFUSED_COUNTER) - refused_before;
    let fragments = read_counter(&mut worker, FRAGMENT_COUNTER) - fragments_before;

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let mut received = backend
        .stop_and_get_aggregator()
        .map(|seen| seen.0)
        .unwrap_or_default();
    received.sort();
    let backend_ok = received == expected_backend_lines();
    // Every refusal is counted by the check that made it.
    let counted = refused == REFUSED.len() as i64 && fragments == FRAGMENT_REFUSED.len() as i64;

    println!(
        "REWRITE-HOST-H1: answers_ok={answers_ok} backend_ok={backend_ok} counted={counted} \
         (refused={refused} fragments={fragments}) stopped={stopped} backend received \
         {received:?}"
    );
    if answers_ok && backend_ok && counted && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_rewritten_host_is_validated_h1() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "a rewritten host that is not host[:port] is refused over HTTP/1.1",
            try_rewritten_host_is_validated_h1,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 2: HTTP/2
// =========================================================================

/// The same requests as the HTTP/1.1 test but the `#` one, plus `<` `>` and
/// UTF-8, which only an HTTP/2 `:path` carries to routing, and a raw space,
/// which the `:path` check refuses first, each on its own stream of one
/// HTTP/2 connection (`:authority localhost`, `:scheme https`).
///
/// To SEE THIS RED: as for the HTTP/1.1 test. Every (a) and (d) stream then
/// answers 301 with a client-chosen `https://` `Location`, every (b) and (c)
/// stream answers 200 and the backend receives its client-chosen `Host`; a
/// refused literal sends `/l/x` to (j), which answers 200; the
/// [`INVALID_PATH_REFUSED`] stream is still reset by the `:path` check. Each
/// counter is held to the check that refuses its streams: delete the SP
/// clause of the `:path` check in `read_head`
/// (`crates/kawa/src/protocol/h2/headers.rs`) and the SP stream reaches the
/// rewritten-host check, which answers it 400 and counts it in
/// [`REFUSED_COUNTER`]: it is no longer reset, and no longer counted in
/// [`INVALID_PATH_COUNTER`].
fn try_rewritten_host_is_validated_h2() -> State {
    let (mut worker, front_port, _) = setup_h2_listener_only("REWRITE-HOST-H2");
    let front_address: SocketAddr = format!("127.0.0.1:{front_port}")
        .parse()
        .expect("front address must parse");
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    for frontend in rewriting_frontends("cluster_0", front_address) {
        worker.send_proxy_request_type(RequestType::AddHttpsFrontend(frontend));
    }
    worker.read_to_last();
    let mut backend = recording_backend("REWRITE-HOST-H2-BACKEND", back_address);

    let refused_before = read_counter(&mut worker, REFUSED_COUNTER);
    let invalid_paths_before = read_counter(&mut worker, INVALID_PATH_COUNTER);
    let mut tls = raw_h2_connection(front_address);
    h2_handshake(&mut tls);
    // Short reads, so `collect_until_ended` returns as soon as the last
    // stream ends instead of one 2 s socket timeout per pass.
    tls.sock
        .set_read_timeout(Some(H2_READ_TIMEOUT))
        .expect("set a short read timeout");
    let refused_paths: Vec<&str> = REFUSED.iter().chain(REFUSED_H2_ONLY).copied().collect();
    let paths: Vec<&str> = refused_paths
        .iter()
        .copied()
        .chain(INVALID_PATH_REFUSED.iter().copied())
        .chain(FORWARDED.iter().map(|(path, _)| *path))
        .chain(REDIRECTED.iter().map(|(path, _)| *path))
        .collect();
    let stream_id = |index: usize| u32::try_from(2 * index + 1).expect("few streams");
    for (index, path) in paths.iter().enumerate() {
        let headers = H2Frame::headers(stream_id(index), h2_get_headers_for_path(path), true, true);
        tls.write_all(&headers.encode())
            .expect("send one request stream");
    }
    tls.flush().expect("flush the request streams");
    let ids: Vec<u32> = (0..paths.len()).map(stream_id).collect();
    let frames = collect_until_ended(&mut tls, &ids);
    log_frames("REWRITE-HOST-H2", &frames);
    let refused = read_counter(&mut worker, REFUSED_COUNTER) - refused_before;
    let invalid_paths = read_counter(&mut worker, INVALID_PATH_COUNTER) - invalid_paths_before;

    let resets = extract_rst_streams(&frames);
    let mut answers_ok = true;
    for (index, path) in paths.iter().enumerate() {
        let id = stream_id(index);
        let status = stream_status(&frames, id);
        let headers = stream_headers(&frames, id);
        let redirect = REDIRECTED.iter().find(|(redirected, _)| redirected == path);
        let ok = if index < refused_paths.len() {
            status == Some(400) && !contains(&headers, b".internal")
        } else if INVALID_PATH_REFUSED.contains(path) {
            let stream_resets: Vec<u32> = resets
                .iter()
                .filter(|(sid, _)| *sid == id)
                .map(|(_, error_code)| *error_code)
                .collect();
            status.is_none() && stream_resets == [H2_ERROR_PROTOCOL_ERROR]
        } else if let Some((_, location)) = redirect {
            status == Some(301) && carries_literal(&headers, &format!("https://{location}"))
        } else {
            status == Some(200)
        };
        println!("REWRITE-HOST-H2 stream {id} {path:?}: status={status:?} ok={ok}");
        answers_ok &= ok;
    }
    let no_goaway = !contains_goaway(&frames);

    drop(tls);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let mut received = backend
        .stop_and_get_aggregator()
        .map(|seen| seen.0)
        .unwrap_or_default();
    received.sort();
    let backend_ok = received == expected_backend_lines();
    // Every refusal is counted by the check that made it, the SP stream by
    // the `:path` check alone.
    let counted =
        refused == refused_paths.len() as i64 && invalid_paths == INVALID_PATH_REFUSED.len() as i64;

    println!(
        "REWRITE-HOST-H2: answers_ok={answers_ok} no_goaway={no_goaway} backend_ok={backend_ok} \
         counted={counted} (refused={refused} invalid_paths={invalid_paths}) stopped={stopped} \
         backend received {received:?}"
    );
    if answers_ok && no_goaway && backend_ok && counted && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_rewritten_host_is_validated_h2() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "a rewritten host that is not host[:port] is refused over HTTP/2",
            try_rewritten_host_is_validated_h2,
        ),
        State::Success,
    );
}
