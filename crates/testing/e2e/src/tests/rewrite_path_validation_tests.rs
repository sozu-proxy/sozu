//! End-to-end coverage for the shape check on the path a frontend's
//! `rewrite_path` produces, over HTTP/1.1 and HTTP/2.
//!
//! The template copies request bytes into the path raw, and that path is
//! used twice: as the request target sent to the backend and as the path of
//! a redirect `Location`. Before the check, two shapes went out as written:
//!
//! * a path that does not start with `/` — a template that begins with a
//!   capture (`rewrite_path = "$PATH[1]"`) — put client-chosen bytes right
//!   after the authority (`GET /go@evil.example/x` answered
//!   `Location: http://localhost@evil.example/x`) or reached the backend as a
//!   relative or absolute-form target (`GET http://internal.example/x`);
//! * a dot segment copied from the request, raw or `%2e`-encoded, escaped the
//!   prefix the template wrote: `/files/` rewritten to `/tenant-a/$PATH[1]`
//!   sent `GET /tenant-a/../tenant-b/secret`, which a normalizing backend
//!   serves as `/tenant-b/secret`.
//!
//! Every such request is now answered 400 by `Router::route_from_request`
//! (`crates/lib/src/protocol/mux/router.rs`), counted in
//! `http.rewritten_path_refused`, and reaches neither the backend nor a
//! `Location`. A dot segment that a reading of the request path resolves out
//! of its frontend never gets that far: the divergence check
//! (`crates/lib/src/router/canonical_path.rs`) refuses it in the lookup, with its
//! own 400 counted in `http.path_divergence`. A `#` or SP the request carries
//! never reaches the rewrite either: the HTTP/1.1 parser answers 400 to a
//! target holding a `#`, counted in `http.frontend.request_target_fragment`,
//! and the HTTP/2 `:path` check resets a stream whose `:path` holds SP,
//! counted in `h2.headers.rejected.invalid_path`, so the one such line of
//! each test is counted there. A SP the template itself writes does reach
//! the rewrite, and is refused there on both protocols. Each test therefore
//! asserts three counters: the rewritten-path refusals, the divergence
//! refusals, and its own protocol's refusal before routing. The one
//! completion is the empty path, or a query alone, which is given its `/`
//! (RFC 9112 §3.2.1). Each test sends every refused spelling its protocol can
//! carry and a set of control requests through one worker carrying six
//! frontends, all `Tree`:
//!
//! * (a) prefix `/files/` rewritten to `/tenant-a/$PATH[1]`;
//! * (b) regex `/strip(.*)` rewritten to `$PATH[1]`, a template that starts
//!   with a capture;
//! * (c) regex `/go(.*)` rewritten to `$PATH[1]` as a permanent redirect;
//! * (d) prefix `/old` rewritten to `$PATH[1]` as a permanent redirect, the
//!   strip-prefix shape whose `/old` and `/old?x=1` are completed;
//! * (e) prefix `/` rewritten to `/tenant-a/$PATH[1]`, the only frontend of
//!   [`ROOT_HOST`], where every reading of a path selects it and the
//!   divergence check never refuses;
//! * (f) prefix `/space/` rewritten to `/tenant a/$PATH[1]`, a template whose
//!   literal holds SP, which would split the request line the backend reads.
//!
//! The backend records the request line of every request it receives, so the
//! final assertion proves both halves at once: the controls arrived with the
//! expected rewritten target, and nothing else arrived.
//!
//! ## Test list
//! 1. [`test_rewritten_path_is_validated_h1`]
//! 2. [`test_rewritten_path_is_validated_h2`]

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, ListenerType, PathRule,
        RedirectPolicy, RequestHttpFrontend, RulePosition, request::RequestType,
    },
};

use super::{
    h2_security_sni::read_counter,
    h2_utils::{
        H2_ERROR_PROTOCOL_ERROR, H2_FLAG_END_STREAM, H2_FRAME_DATA, H2_FRAME_HEADERS,
        H2_FRAME_RST_STREAM, H2Frame, contains_goaway, decode_status, extract_rst_streams,
        h2_handshake, log_frames, parse_h2_frames, raw_h2_connection, raw_h2_connection_with_sni,
        read_all_available, setup_h2_listener_only,
    },
    redirect_rewrite_auth_tests::h2_get_headers_for_path,
    tests::create_local_address,
};
use crate::{
    http_utils::http_ok_response,
    mock::{aggregator::Aggregator, async_backend::BackendHandle as AsyncBackend, client::Client},
    port_registry::attach_reserved_http_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

/// The counter `Router::route_from_request` bumps on every refusal of a
/// rewritten path.
const REFUSED_COUNTER: &str = "http.rewritten_path_refused";

/// The counter the divergence check bumps on every refusal in the lookup.
const DIVERGENCE_COUNTER: &str = "http.path_divergence";

/// The counter the HTTP/1.1 parser bumps on every request-target holding a
/// `#`.
const FRAGMENT_COUNTER: &str = "http.frontend.request_target_fragment";

/// The counter the HTTP/2 `:path` check bumps on every `:path` holding a `#`
/// or SP.
const INVALID_PATH_COUNTER: &str = "h2.headers.rejected.invalid_path";

/// Request paths whose rewritten path must be refused with a 400, one per
/// spelling. Each one selects its frontend under every reading of the request
/// path, so it reaches the rewrite. Frontend (a) turns the first twenty-one
/// into `/tenant-a/…` with a segment named `.` or `..` — raw or `%2e`-encoded
/// in either case or mixed, followed or preceded by `/`, `%2f`, `%2F`, `\`,
/// `%5c` or `%5C`, at the end of the path, before the query, or before a path
/// parameter `;`, `%3b` or `%3B`; the last twelve of them are a `..` that
/// leaves `/files/` and comes back, or stays inside it, which every reading
/// resolves into `/files/` again: a reading decodes `%2f` and `%5c` and reads
/// `\` as `/`, so a `..` next to one of them that does not come back is a
/// [`DIVERGED`] line. Frontend (b) turns the next three into a path that
/// does not start with `/`: `.evil/x`, `@evil/x` and the absolute-form
/// `http://internal.example/x`. Frontend (c) turns the next three into the
/// `Location` paths `.evil.example/`, `@evil.example/x` and `/../go/x`,
/// frontend (d) turns the next one into `x`, which would redirect to
/// `http://localhostx`, and frontend (f) turns the last one into
/// `/tenant a/x`, whose SP the template wrote and the request does not carry.
const REFUSED: &[&str] = &[
    "/files/./secret",
    "/files/%2e/secret",
    "/files/x/..",
    "/files/..;/tenant-b/secret",
    "/files/..;x=1/tenant-b/secret",
    "/files/.;/secret",
    "/files/%2e%2e;/tenant-b/secret",
    "/files/..%3b/tenant-b/secret",
    "/files/..%3Bx/tenant-b/secret",
    "/files/../files/x",
    "/files/%2E%2E/files/x",
    "/files/.%2e/files/x",
    "/files/%2e./files/x",
    "/files/%2e%2e/files/x",
    "/files/..%2ffiles/x",
    "/files/..%2Ffiles/x",
    "/files/a%2f..%2ffiles/x",
    "/files/..\\files/x",
    "/files/..%5cfiles/x",
    "/files/..%5Cfiles/x",
    "/files/x/..?x=1",
    "/strip.evil/x",
    "/strip@evil/x",
    "/striphttp://internal.example/x",
    "/go.evil.example/",
    "/go@evil.example/x",
    "/go/../go/x",
    "/oldx",
    "/space/x",
];

/// The host of frontend (e), a name the multi-name test certificate covers so
/// that an HTTP/2 connection whose SNI names it may carry it as `:authority`.
const ROOT_HOST: &str = "foo.example.com";

/// Request paths sent to [`ROOT_HOST`], whose rewritten path must be refused
/// with a 400: frontend (e) turns `/../tenant-b/secret` into
/// `/tenant-a/../tenant-b/secret`, and every reading of it selects (e) again.
const REFUSED_ON_ROOT_HOST: &[&str] = &["/../tenant-b/secret"];

/// Request paths with a dot segment that a reading resolves out of the
/// frontend their raw path selects: frontend (a)'s `..`, raw or `%2e`-encoded
/// in either case or mixed, before the query, or followed or preceded by
/// `%2f`, `%2F`, `\`, `%5c` or `%5C`, which a reading decodes or reads as
/// `/`, read `/tenant-b/secret` and `/`, and frontend (c)'s `/go/../admin`
/// reads `/admin`, none of which a frontend of this host matches. The
/// divergence check refuses each with a 400 in the lookup, so its rewrite is
/// never built and never counted in [`REFUSED_COUNTER`].
const DIVERGED: &[&str] = &[
    "/files/..%2ftenant-b/secret",
    "/files/..%2Ftenant-b/secret",
    "/files/a%2f..%2f..%2ftenant-b/secret",
    "/files/..\\tenant-b/secret",
    "/files/..%5ctenant-b/secret",
    "/files/..%5Ctenant-b/secret",
    "/files/../tenant-b/secret",
    "/files/%2e%2e/tenant-b/secret",
    "/files/%2E%2E/tenant-b/secret",
    "/files/.%2e/tenant-b/secret",
    "/files/%2e./tenant-b/secret",
    "/files/..?x=1",
    "/go/../admin",
];

/// Refused over HTTP/1.1 before routing: RFC 9112 §3.2 has no fragment in a
/// request-target, so the parser answers 400 to a target holding a `#`
/// (`HttpContext::on_request_headers`, `crates/lib/src/protocol/kawa_h1/editor.rs`)
/// and counts it in [`FRAGMENT_COUNTER`], not in [`REFUSED_COUNTER`]. Without
/// that refusal frontend (a) turns it into `/tenant-a/x#/../../tenant-b/secret`,
/// which a backend that keeps the `#` in the path resolves outside
/// `/tenant-a/`, and the rewritten-path check refuses it. An HTTP/2 `:path`
/// holding `#` is refused before routing too, so the HTTP/2 test does not send
/// it.
const FRAGMENT_REFUSED: &[&str] = &["/files/x#/../../tenant-b/secret"];

/// Control requests that must still be forwarded, with the request target the
/// backend must receive: the near-misses `..b`, `b..`, `.hidden`,
/// `%2e%2e%2e`, `..b;c` and `x;..` are ordinary names, a `..` after `?` is
/// query, and frontend (b)'s empty path and query alone are completed with
/// `/`.
const FORWARDED: &[(&str, &str)] = &[
    ("/files/report.txt", "/tenant-a/report.txt"),
    ("/files/a/..b", "/tenant-a/a/..b"),
    ("/files/b../c", "/tenant-a/b../c"),
    ("/files/.hidden", "/tenant-a/.hidden"),
    ("/files/%2e%2e%2e/x", "/tenant-a/%2e%2e%2e/x"),
    ("/files/x?next=/../y", "/tenant-a/x?next=/../y"),
    ("/files/a/..b;c/x", "/tenant-a/a/..b;c/x"),
    ("/files/x;..", "/tenant-a/x;.."),
    ("/strip/x", "/x"),
    ("/strip", "/"),
    ("/strip?q", "/?q"),
];

/// The control redirects: request path and the path its `Location` carries.
/// Frontend (d)'s empty path and query alone are completed with `/`.
const REDIRECTED: &[(&str, &str)] = &[("/go/page", "/page"), ("/old", "/"), ("/old?x=1", "/?x=1")];

/// How long a client waits for a whole H1 answer.
const H1_ANSWER_BUDGET: Duration = Duration::from_secs(3);

/// How long the H2 client waits for every stream it opened to end.
const H2_ANSWER_BUDGET: Duration = Duration::from_secs(10);

/// The H2 client's socket read timeout while it collects answers.
const H2_READ_TIMEOUT: Duration = Duration::from_millis(100);

/// The six rewriting frontends (a), (b), (c), (d), (e) and (f), position
/// explicitly `Tree`.
fn rewriting_frontends(cluster_id: &str, address: SocketAddr) -> [RequestHttpFrontend; 6] {
    let frontend = |path: PathRule, redirect: RedirectPolicy| RequestHttpFrontend {
        path,
        position: RulePosition::Tree.into(),
        redirect: Some(redirect as i32),
        ..Worker::default_http_frontend(cluster_id, address)
    };
    [
        RequestHttpFrontend {
            rewrite_path: Some("/tenant-a/$PATH[1]".to_owned()),
            ..frontend(
                PathRule::prefix("/files/".to_owned()),
                RedirectPolicy::Forward,
            )
        },
        RequestHttpFrontend {
            rewrite_path: Some("$PATH[1]".to_owned()),
            ..frontend(
                PathRule::regex("/strip(.*)".to_owned()),
                RedirectPolicy::Forward,
            )
        },
        RequestHttpFrontend {
            rewrite_path: Some("$PATH[1]".to_owned()),
            ..frontend(
                PathRule::regex("/go(.*)".to_owned()),
                RedirectPolicy::Permanent,
            )
        },
        RequestHttpFrontend {
            rewrite_path: Some("$PATH[1]".to_owned()),
            ..frontend(
                PathRule::prefix("/old".to_owned()),
                RedirectPolicy::Permanent,
            )
        },
        RequestHttpFrontend {
            hostname: ROOT_HOST.to_owned(),
            rewrite_path: Some("/tenant-a/$PATH[1]".to_owned()),
            ..frontend(PathRule::prefix("/".to_owned()), RedirectPolicy::Forward)
        },
        RequestHttpFrontend {
            rewrite_path: Some("/tenant a/$PATH[1]".to_owned()),
            ..frontend(
                PathRule::prefix("/space/".to_owned()),
                RedirectPolicy::Forward,
            )
        },
    ]
}

/// The request lines a backend received, in arrival order.
#[derive(Debug, Default)]
struct RequestLines(Vec<String>);
impl Aggregator for RequestLines {}

/// A backend that records the request line of every request it reads and
/// answers 200 `pong`.
fn recording_backend(name: &str, address: SocketAddr) -> AsyncBackend<RequestLines> {
    AsyncBackend::spawn_detached_backend(
        name,
        address,
        RequestLines::default(),
        Box::new(
            |mut stream: &TcpStream, _name: &str, mut lines: RequestLines| {
                let mut buf = [0u8; 4096];
                let n = match stream.read(&mut buf) {
                    Ok(0) | Err(_) => return lines,
                    Ok(n) => n,
                };
                let head = String::from_utf8_lossy(&buf[..n]);
                if let Some(line) = head.split("\r\n").next() {
                    lines.0.push(line.to_owned());
                }
                let _ = stream.write_all(http_ok_response("pong").as_bytes());
                lines
            },
        ),
    )
}

/// The request lines the backend must have received, sorted: one per
/// [`FORWARDED`] control and nothing else.
fn expected_backend_lines() -> Vec<String> {
    let mut lines: Vec<String> = FORWARDED
        .iter()
        .map(|(_, target)| format!("GET {target} HTTP/1.1"))
        .collect();
    lines.sort();
    lines
}

/// One HTTP/1.1 request to `host` on a fresh connection; `Connection: close`
/// ends the answer on EOF.
fn h1_request(front_address: SocketAddr, host: &str, path: &str) -> String {
    let mut client = Client::new(
        "REWRITE-PATH-H1",
        front_address,
        format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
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

/// To SEE THIS RED: delete the rewritten-path check that follows the HSTS
/// hoist in `Router::route_from_request` (`crates/lib/src/protocol/mux/router.rs`).
/// Every [`REFUSED`] (a), (b) and (f) line and the [`REFUSED_ON_ROOT_HOST`]
/// one are then answered 200 and the backend receives its rewritten target,
/// and every (c) and (d) one answers 301 with the client-chosen `Location`;
/// the [`DIVERGED`] lines stay 400s. Dropping SP from the bytes
/// `check_rewritten_path` forbids reddens the (f) line alone. Deleting the
/// `complete_empty_rewritten_path` call instead turns `/strip`, `/strip?q`,
/// `/old` and `/old?x=1` into 400s.
/// Each counter is held to the check that refuses its lines: delete the
/// request-target clause of `HttpContext::on_request_headers`
/// (`crates/lib/src/protocol/kawa_h1/editor.rs`) and the [`FRAGMENT_REFUSED`] line is
/// still answered 400, by the rewritten-path check, but it is counted in
/// [`REFUSED_COUNTER`] and no longer in [`FRAGMENT_COUNTER`], so both counter
/// comparisons fail. Make `Decoding::writes` keep `%2F` and `%5C` encoded,
/// `Decoding::reads_backslash` answer `false` and `stage_reads` answer
/// `stage == Stage::AsSent` (`crates/lib/src/router/canonical_path.rs`) and, in a
/// debug build, the worker panics on `/files/..%2Ffiles/x`: the
/// `debug_assert!` that ends `Router::refuse_divergent_path`
/// (`crates/lib/src/router/canonical_path.rs`), which asserts that the check made
/// between one and `MAX_CHECK_LOOKUPS` lookups, fails, and every request
/// after it goes unanswered. Make
/// `separator_len` (`crates/lib/src/protocol/mux/router.rs`) count `/` alone and the
/// six (a) lines that come back through `%2f`, `\` or `%5c` are answered 200
/// and reach the backend.
fn try_rewritten_path_is_validated_h1() -> State {
    const CLUSTER: &str = "rewrite_path_h1_cluster";
    let front_address = create_local_address();
    let back_address = create_local_address();

    let (config, mut listeners, state) = Worker::empty_config();
    attach_reserved_http_listener(&mut listeners, front_address);
    let mut worker = Worker::start_new_worker_owned("REWRITE-PATH-H1", config, listeners, state);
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
    let mut backend = recording_backend("REWRITE-PATH-H1-BACKEND", back_address);

    let refused_before = read_counter(&mut worker, REFUSED_COUNTER);
    let diverged_before = read_counter(&mut worker, DIVERGENCE_COUNTER);
    let fragments_before = read_counter(&mut worker, FRAGMENT_COUNTER);
    let mut answers_ok = true;
    let refused_paths = REFUSED
        .iter()
        .chain(FRAGMENT_REFUSED)
        .chain(DIVERGED)
        .map(|path| ("localhost", *path))
        .chain(REFUSED_ON_ROOT_HOST.iter().map(|path| (ROOT_HOST, *path)));
    for (host, path) in refused_paths {
        let response = h1_request(front_address, host, path);
        let ok = response.starts_with("HTTP/1.1 400 ")
            && !response.to_ascii_lowercase().contains("\r\nlocation:");
        println!("REWRITE-PATH-H1 refused {host} {path:?}: ok={ok} {response:?}");
        answers_ok &= ok;
    }
    for (path, _) in FORWARDED {
        let response = h1_request(front_address, "localhost", path);
        let ok = response.starts_with("HTTP/1.1 200 ");
        println!("REWRITE-PATH-H1 forwarded {path:?}: ok={ok} {response:?}");
        answers_ok &= ok;
    }
    for (path, location_path) in REDIRECTED {
        let response = h1_request(front_address, "localhost", path);
        let ok = response.starts_with("HTTP/1.1 301 ")
            && response.to_ascii_lowercase().contains(&format!(
                "\r\nlocation: http://localhost{location_path}\r\n"
            ));
        println!("REWRITE-PATH-H1 redirected {path:?}: ok={ok} {response:?}");
        answers_ok &= ok;
    }
    let refused = read_counter(&mut worker, REFUSED_COUNTER) - refused_before;
    let diverged = read_counter(&mut worker, DIVERGENCE_COUNTER) - diverged_before;
    let fragments = read_counter(&mut worker, FRAGMENT_COUNTER) - fragments_before;

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let mut received = backend
        .stop_and_get_aggregator()
        .map(|lines| lines.0)
        .unwrap_or_default();
    received.sort();
    let backend_ok = received == expected_backend_lines();
    // Every refusal is counted by the check that made it.
    let counted = refused == (REFUSED.len() + REFUSED_ON_ROOT_HOST.len()) as i64
        && diverged == DIVERGED.len() as i64
        && fragments == FRAGMENT_REFUSED.len() as i64;

    println!(
        "REWRITE-PATH-H1: answers_ok={answers_ok} backend_ok={backend_ok} counted={counted} \
         (refused={refused} diverged={diverged} fragments={fragments}) stopped={stopped} \
         backend received {received:?}"
    );
    if answers_ok && backend_ok && counted && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_rewritten_path_is_validated_h1() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "a rewritten path that is not absolute or carries a dot segment is refused over HTTP/1.1",
            try_rewritten_path_is_validated_h1,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 2: HTTP/2
// =========================================================================

/// Every HEADERS block Sōzu sent on `stream_id`, concatenated.
pub(super) fn stream_headers(frames: &[(u8, u8, u32, Vec<u8>)], stream_id: u32) -> Vec<u8> {
    frames
        .iter()
        .filter(|(ft, _, sid, _)| *ft == H2_FRAME_HEADERS && *sid == stream_id)
        .flat_map(|(_, _, _, payload)| payload.iter().copied())
        .collect()
}

/// The decoded `:status` of the first HEADERS block on `stream_id`.
pub(super) fn stream_status(frames: &[(u8, u8, u32, Vec<u8>)], stream_id: u32) -> Option<u16> {
    frames
        .iter()
        .find(|(ft, _, sid, _)| *ft == H2_FRAME_HEADERS && *sid == stream_id)
        .and_then(|(_, _, _, payload)| decode_status(payload))
}

pub(super) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Whether `headers` carries `value` as one whole HPACK string literal: its
/// one-byte length prefix (Sōzu sends strings without Huffman coding, and
/// every value here is shorter than 127 bytes) followed by its bytes, so
/// `https://localhost/` does not match inside `https://localhost/?x=1`.
pub(super) fn carries_literal(headers: &[u8], value: &str) -> bool {
    let length = u8::try_from(value.len())
        .ok()
        .filter(|length| *length < 127)
        .expect("a value short enough for a one-byte length prefix");
    let mut literal = vec![length];
    literal.extend_from_slice(value.as_bytes());
    contains(headers, &literal)
}

/// HPACK block for `GET https://{authority}{path}`, in the shape of
/// `h2_get_headers_for_path` (`crates/testing/e2e/src/tests/redirect_rewrite_auth_tests.rs`)
/// with the authority a parameter: `:method GET` and `:scheme https` from the
/// static table, `:path` and `:authority` as literals.
fn h2_get_headers_for(authority: &str, path: &str) -> Vec<u8> {
    let length = |value: &str| {
        u8::try_from(value.len())
            .ok()
            .filter(|length| *length < 0x7f)
            .expect("a test value must fit a single-octet HPACK length")
    };
    let mut block = vec![0x82, 0x87, 0x04, length(path)];
    block.extend_from_slice(path.as_bytes());
    block.extend_from_slice(&[0x41, length(authority)]);
    block.extend_from_slice(authority.as_bytes());
    block
}

/// Read frames until every stream of `ids` has ended — a HEADERS or DATA
/// frame carrying END_STREAM, or an RST_STREAM — or [`H2_ANSWER_BUDGET`]
/// elapses, and return every frame read.
pub(super) fn collect_until_ended(tls: &mut impl Read, ids: &[u32]) -> Vec<(u8, u8, u32, Vec<u8>)> {
    let deadline = Instant::now() + H2_ANSWER_BUDGET;
    let mut data = Vec::new();
    loop {
        data.extend(read_all_available(tls, H2_READ_TIMEOUT));
        let frames = parse_h2_frames(&data);
        let ended = |id: u32| {
            frames.iter().any(|(ft, fl, sid, _)| {
                *sid == id
                    && (*ft == H2_FRAME_RST_STREAM
                        || (matches!(*ft, H2_FRAME_HEADERS | H2_FRAME_DATA)
                            && fl & H2_FLAG_END_STREAM != 0))
            })
        };
        if ids.iter().all(|id| ended(*id)) || Instant::now() >= deadline {
            return frames;
        }
    }
}

/// The same requests as the HTTP/1.1 test, each on its own stream of one
/// HTTP/2 connection (`:authority localhost`, `:scheme https`), the
/// [`REFUSED_ON_ROOT_HOST`] ones on a second connection whose SNI and
/// `:authority` are [`ROOT_HOST`], then one more stream whose `:path` carries
/// SP, `/strip/a b`, which frontend (b) would rewrite to `/a b`.
///
/// To SEE THIS RED: as for the HTTP/1.1 test. Every [`REFUSED`] (a), (b) and
/// (f) stream and the [`REFUSED_ON_ROOT_HOST`] one then answer 200 and the
/// backend receives its rewritten target, and every (c) and (d) one answers
/// 301 with the client-chosen `Location`; the [`DIVERGED`] streams stay 400s,
/// and the SP stream is still reset by the `:path` check. Dropping SP from the
/// bytes `check_rewritten_path` forbids reddens the (f) stream alone. Each
/// counter is held to the check that refuses its streams: delete the SP
/// clause of the `:path` check in `pkawa::handle_header`
/// (`crates/lib/src/protocol/mux/pkawa.rs`) and the SP stream reaches the
/// rewritten-path check, which answers it 400 and counts it in
/// [`REFUSED_COUNTER`]: it is no longer reset, and no longer counted in
/// [`INVALID_PATH_COUNTER`]. The two edits that redden the HTTP/1.1 test
/// redden this one too: the `crates/lib/src/router/canonical_path.rs` edit panics
/// the worker on the same `debug_assert!`, in a debug build, and the test
/// then fails when it opens its next connection; the `separator_len` edit
/// makes the separator (a) streams that come back answer 200.
fn try_rewritten_path_is_validated_h2() -> State {
    /// The stream whose `:path` carries SP. RFC 9113 §8.3.1 makes `:path` an
    /// RFC 3986 `path-absolute [ "?" query ]`, which holds none, so the
    /// `:path` check of `pkawa::handle_header` (`crates/lib/src/protocol/mux/pkawa.rs`)
    /// resets the stream with `PROTOCOL_ERROR` before routing and counts it in
    /// [`INVALID_PATH_COUNTER`]: it gets no status, is not counted in
    /// [`REFUSED_COUNTER`] and reaches no backend. It is sent last, once every
    /// other stream has ended. Over HTTP/2 a SP therefore reaches the
    /// rewritten-path check only from the template, the [`REFUSED`] (f)
    /// stream; the SP rows of that check byte by byte, the query included,
    /// are the unit table
    /// `a_rewritten_path_must_be_absolute_with_no_dot_segment_and_no_forbidden_byte`
    /// (`crates/lib/src/protocol/mux/router.rs`).
    const SP_PATH: &str = "/strip/a b";

    let (mut worker, front_port, _) = setup_h2_listener_only("REWRITE-PATH-H2");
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
    // A certificate that covers [`ROOT_HOST`], so that the strict SNI binding
    // admits it as the `:authority` of a connection whose SNI names it.
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address.into(),
        certificate: CertificateAndKey {
            certificate: include_str!("../../../../lib/assets/multi-sni-cert.pem").to_owned(),
            key: include_str!("../../../../lib/assets/multi-sni-key.pem").to_owned(),
            certificate_chain: vec![],
            versions: vec![],
            names: vec![],
        },
        expired_at: None,
    }));
    worker.read_to_last();
    let mut backend = recording_backend("REWRITE-PATH-H2-BACKEND", back_address);

    let refused_before = read_counter(&mut worker, REFUSED_COUNTER);
    let diverged_before = read_counter(&mut worker, DIVERGENCE_COUNTER);
    let invalid_paths_before = read_counter(&mut worker, INVALID_PATH_COUNTER);
    let mut tls = raw_h2_connection(front_address);
    h2_handshake(&mut tls);
    // Short reads, so `collect_until_ended` returns as soon as the last
    // stream ends instead of one 2 s socket timeout per pass.
    tls.sock
        .set_read_timeout(Some(H2_READ_TIMEOUT))
        .expect("set a short read timeout");
    let paths: Vec<&str> = REFUSED
        .iter()
        .chain(DIVERGED)
        .copied()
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
    log_frames("REWRITE-PATH-H2", &frames);

    let mut root_tls = raw_h2_connection_with_sni(front_address, ROOT_HOST);
    h2_handshake(&mut root_tls);
    root_tls
        .sock
        .set_read_timeout(Some(H2_READ_TIMEOUT))
        .expect("set a short read timeout");
    for (index, path) in REFUSED_ON_ROOT_HOST.iter().enumerate() {
        let headers = H2Frame::headers(
            stream_id(index),
            h2_get_headers_for(ROOT_HOST, path),
            true,
            true,
        );
        root_tls
            .write_all(&headers.encode())
            .expect("send one request stream to the root host");
    }
    root_tls.flush().expect("flush the root host streams");
    let root_ids: Vec<u32> = (0..REFUSED_ON_ROOT_HOST.len()).map(stream_id).collect();
    let root_frames = collect_until_ended(&mut root_tls, &root_ids);
    log_frames("REWRITE-PATH-H2 ROOT", &root_frames);
    drop(root_tls);

    let mut answers_ok = true;
    for (index, path) in paths.iter().enumerate() {
        let id = stream_id(index);
        let status = stream_status(&frames, id);
        let headers = stream_headers(&frames, id);
        let redirect = REDIRECTED.iter().find(|(redirected, _)| redirected == path);
        let ok = if index < REFUSED.len() + DIVERGED.len() {
            status == Some(400) && !contains(&headers, b"evil") && !contains(&headers, b"https://")
        } else if let Some((_, location_path)) = redirect {
            status == Some(301)
                && carries_literal(&headers, &format!("https://localhost{location_path}"))
        } else {
            status == Some(200)
        };
        println!("REWRITE-PATH-H2 stream {id} {path:?}: status={status:?} ok={ok}");
        answers_ok &= ok;
    }
    for (index, path) in REFUSED_ON_ROOT_HOST.iter().enumerate() {
        let id = stream_id(index);
        let status = stream_status(&root_frames, id);
        let ok = status == Some(400) && !contains(&stream_headers(&root_frames, id), b"https://");
        println!("REWRITE-PATH-H2 {ROOT_HOST} stream {id} {path:?}: status={status:?} ok={ok}");
        answers_ok &= ok;
    }
    let no_goaway = !contains_goaway(&frames) && !contains_goaway(&root_frames);

    let sp_id = stream_id(paths.len());
    let headers = H2Frame::headers(sp_id, h2_get_headers_for_path(SP_PATH), true, true);
    tls.write_all(&headers.encode())
        .expect("send the SP stream");
    tls.flush().expect("flush the SP stream");
    let sp_frames = collect_until_ended(&mut tls, &[sp_id]);
    log_frames("REWRITE-PATH-H2 SP", &sp_frames);
    let sp_status = stream_status(&sp_frames, sp_id);
    let sp_resets: Vec<u32> = extract_rst_streams(&sp_frames)
        .iter()
        .filter(|(sid, _)| *sid == sp_id)
        .map(|(_, error_code)| *error_code)
        .collect();
    let sp_refused = sp_status.is_none() && sp_resets == [H2_ERROR_PROTOCOL_ERROR];
    let no_goaway = no_goaway && !contains_goaway(&sp_frames);
    println!(
        "REWRITE-PATH-H2 stream {sp_id} {SP_PATH:?}: status={sp_status:?} resets={sp_resets:?}"
    );

    let refused = read_counter(&mut worker, REFUSED_COUNTER) - refused_before;
    let diverged = read_counter(&mut worker, DIVERGENCE_COUNTER) - diverged_before;
    let invalid_paths = read_counter(&mut worker, INVALID_PATH_COUNTER) - invalid_paths_before;

    drop(tls);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let mut received = backend
        .stop_and_get_aggregator()
        .map(|lines| lines.0)
        .unwrap_or_default();
    received.sort();
    let backend_ok = received == expected_backend_lines();
    // Every refusal is counted by the check that made it, the SP stream by
    // the `:path` check alone.
    let counted = refused == (REFUSED.len() + REFUSED_ON_ROOT_HOST.len()) as i64
        && diverged == DIVERGED.len() as i64
        && invalid_paths == 1;

    println!(
        "REWRITE-PATH-H2: answers_ok={answers_ok} no_goaway={no_goaway} sp_refused={sp_refused} \
         backend_ok={backend_ok} counted={counted} (refused={refused} diverged={diverged} \
         invalid_paths={invalid_paths}) stopped={stopped} backend received {received:?}"
    );
    if answers_ok && no_goaway && sp_refused && backend_ok && counted && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_rewritten_path_is_validated_h2() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "a rewritten path that is not absolute, carries a dot segment or SP is refused over HTTP/2",
            try_rewritten_path_is_validated_h2,
        ),
        State::Success,
    );
}
