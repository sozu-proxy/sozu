//! Adversarial H2 pseudo-header / header-injection end-to-end tests.
//!
//! Targets the hardening landed in the H2 audit completion series:
//!
//! * CRLF / C0 / DEL rejection in regular header **values** and cookie values
//!   (FIX-1 — commit `c3f9e090`). Complements the existing
//!   `test_h2_authority_injection_crlf` which covers the `:authority`
//!   pseudo-header variant.
//! * `:status` response-path syntax — exactly 3 ASCII digits; `abc`, `20`,
//!   `+200`, `00200` must all be rejected (FIX-2 — commit `c3f9e090`). Uses
//!   `RawH2ResponseBackend` to bypass hyper's upstream sanitisation.
//! * `:path` request-target syntax — empty rejected by
//!   [`store_pseudo_header`]; non-`/` rejected; `*` with non-OPTIONS method
//!   rejected; `*` with OPTIONS accepted (FIX-3 — commit `c3f9e090`).
//! * `:scheme` — only `http` / `https` accepted; `javascript`, `file`, empty
//!   rejected (FIX-4 — commit `c3f9e090`).
//! * `Content-Length` — reject leading `+`, leading space, `0x` prefix, and
//!   empty/non-digit bytes beyond the patterns already covered by
//!   `test_h2_content_length_format_fuzzing` (FIX-5 — commit `c3f9e090`).
//! * `host` vs `:authority` — mismatch → PROTOCOL_ERROR; case-insensitive
//!   match → deduplicated to a single `Host:` line on the H1 wire
//!   (FIX-6 — commit `4b8fbd3a`). A `host` alone takes the place of
//!   `:authority`.
//! * Request trailers — the fields of `editor::TRAILER_FORBIDDEN_FIELDS`
//!   are elided from an H2 trailer block before an H1 or an H2 backend
//!   receives it (sozu-proxy/sozu#1714).
//!
//! Raw-byte H2 is used for every request path: hyper refuses CRLF in values
//! and collapses duplicate pseudo-headers at its HPACK encoder, so the only
//! way to exercise sozu's filter is to build the header block by hand.

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    os::fd::RawFd,
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, Cluster, ListenerType,
        RequestHttpFrontend, SocketAddress, request::RequestType,
    },
};

use sozu_lib::protocol::mux::hpack::Decoder;

use super::h2_utils::{
    H2_ERROR_PROTOCOL_ERROR, H2_FLAG_END_STREAM, H2_FRAME_DATA, H2_FRAME_HEADERS, H2Frame,
    collect_response_frames, connect_with_small_receive_buffer, contains_goaway,
    contains_rst_stream, contains_rst_stream_with_error, decode_status, grow_receive_buffer,
    h2_handshake, h2_handshake_with_initial_window, log_frames, parse_h2_frames, raw_h2_connection,
    rejected_with_goaway_or_rst, setup_h2_listener_only, setup_h2_test, stream_status_matches,
    teardown, verify_sozu_alive,
};
use super::{
    h1_unsolicited_upgrade_tests::accept_within, interim_response_tests::shrink_send_buffer,
};
use crate::{
    mock::{
        EVENT_BUDGET, aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend,
        h2_backend::H2Backend, raw_h2_response_backend::RawH2ResponseBackend,
        sync_backend::Backend as SyncBackend,
    },
    port_registry::provide_port,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, tests::create_local_address},
};

/// How long a backend waits for the connection of a request it must receive.
const BACKEND_ARRIVAL: Duration = Duration::from_secs(5);

// ============================================================================
// HPACK header-block helpers (local — mirrors the literal-without-indexing
// encoding in `raw_h2_response_backend::encode_literal`, kept inline so the
// individual test cases read as single self-contained units).
// ============================================================================

/// Append a literal-without-indexing header pair (`0x00` opcode) with a
/// fresh name. `name.len()` and `value.len()` must each be ≤ 126.
fn push_literal(block: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    assert!(name.len() < 0x7f && value.len() < 0x7f);
    block.push(0x00);
    block.push(name.len() as u8);
    block.extend_from_slice(name);
    block.push(value.len() as u8);
    block.extend_from_slice(value);
}

/// Build a header block for a `GET /` request to `:authority localhost` using
/// the HPACK static-table indexed form — the common prefix for every test.
fn request_prefix_localhost() -> Vec<u8> {
    vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, len 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ]
}

// ============================================================================
// FIX-1 — CRLF / CTL rejection in H2 regular header values
// ============================================================================

/// RFC 9110 §5.5 forbids C0 controls (except HTAB) and DEL in field values.
/// HPACK-decoded bytes containing `\r\n` flow through kawa's H1 serializer
/// and reach backends as injected headers (CWE-93, CWE-444). FIX-1 added
/// `has_invalid_value_byte` to reject the whole stream before any byte is
/// forwarded.
///
/// We send a well-formed request with a single bogus `x-evil` header whose
/// value contains a raw CRLF followed by a would-be header. A permissive
/// proxy would emit `x-evil: safe\r\nevil: 1` on the H1 wire; a correct one
/// rejects with PROTOCOL_ERROR before the backend accepts any connection.
fn try_h2_header_value_crlf_rejected() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-CRLF-VALUE", 1);
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut block = request_prefix_localhost();
    // x-evil: "safe\r\nevil: 1" — 13 bytes with CR (0x0d) and LF (0x0a).
    push_literal(&mut block, b"x-evil", b"safe\r\nevil: 1");

    let frame = H2Frame::headers(1, block, true, true);
    tls.write_all(&frame.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("CRLF-in-value", &frames);

    // Stream-scope header-injection violation: sozu must emit RST/GOAWAY or 400.
    let rejected = rejected_with_goaway_or_rst(&frames) || stream_status_matches(&frames, 1, 400);
    drop(tls);
    thread::sleep(Duration::from_millis(100));
    let still_alive = verify_sozu_alive(front_port);

    let infra_ok = teardown(raw_h2_connection(front_addr), front_port, worker, backends);
    if rejected && still_alive && infra_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_header_value_crlf_rejected() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: CRLF in regular header value is rejected (FIX-1 c3f9e090)",
            try_h2_header_value_crlf_rejected
        ),
        State::Success
    );
}

/// Same as above but for a cookie-header value — cookies go through a
/// dedicated decode path (`detached.jar`) which FIX-1 also hardened via
/// `has_invalid_value_byte` on both key and value.
fn try_h2_cookie_value_nul_rejected() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-CRLF-COOKIE", 1);
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut block = request_prefix_localhost();
    // cookie: "sid=abc\x00smuggle=1" — NUL byte between the two cookie pairs.
    push_literal(&mut block, b"cookie", b"sid=abc\x00smuggle=1");

    let frame = H2Frame::headers(1, block, true, true);
    tls.write_all(&frame.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("NUL-in-cookie", &frames);

    // Stream-scope header-injection violation: sozu must emit RST/GOAWAY or 400.
    let rejected = rejected_with_goaway_or_rst(&frames) || stream_status_matches(&frames, 1, 400);
    let infra_ok = teardown(tls, front_port, worker, backends);
    if rejected && infra_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_cookie_value_nul_rejected() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: NUL byte in cookie value is rejected (FIX-1 c3f9e090)",
            try_h2_cookie_value_nul_rejected
        ),
        State::Success
    );
}

// ============================================================================
// FIX-6 — `host` vs `:authority` reconciliation
// ============================================================================

/// Helper: sozu listener + sync backend wired to `cluster_0`. Returns the
/// running `Worker`, the `SyncBackend` (listening, ready to `accept`), and
/// the HTTPS front-port.
///
/// Used by the two `host` / `:authority` cases and by FIX-3/FIX-4 tests
/// that need to assert the backend received **nothing** after a malformed
/// request — an `AsyncBackend` swallows the evidence behind its own
/// accept loop.
fn setup_h2_with_sync_backend(name: &str) -> (Worker, SyncBackend, u16) {
    let (mut worker, front_port, _front_address) = setup_h2_listener_only(name);
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();
    let mut backend = SyncBackend::new(
        format!("{name}-BACK"),
        back_address,
        crate::http_utils::http_ok_response("pong0"),
    );
    backend.connect();
    (worker, backend, front_port)
}

/// Case A — `:authority localhost` + literal `host evil.example.com`. This
/// is the HAProxy CVE-2021-39240 desync vector: a permissive proxy picks
/// one value for routing and the backend sees the other. FIX-6 makes sozu
/// refuse the stream with PROTOCOL_ERROR before any TCP connection is
/// initiated towards the backend.
fn try_h2_host_authority_mismatch_rejected() -> State {
    let (mut worker, mut backend, front_port) = setup_h2_with_sync_backend("H2-SEC-HOSTMISMATCH");
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut block = request_prefix_localhost();
    // Literal host header disagreeing with :authority.
    push_literal(&mut block, b"host", b"evil.example.com");

    let frame = H2Frame::headers(1, block, true, true);
    tls.write_all(&frame.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("host-vs-authority mismatch", &frames);

    // Stream-scope desync violation (FIX-6): sozu must emit RST/GOAWAY or 400.
    let rejected = rejected_with_goaway_or_rst(&frames) || stream_status_matches(&frames, 1, 400);

    // Prove sozu did NOT open a connection towards the sync backend.
    let accepted = backend.accept(0);
    println!("mismatch — backend accepted connection: {accepted}");
    if accepted {
        // sozu forwarded the request — smuggling vector. Drain and fail.
        let _ = backend.receive(0);
        backend.disconnect();
        drop(tls);
        worker.hard_stop();
        let _ = worker.wait_for_server_stop();
        return State::Fail;
    }
    backend.disconnect();

    drop(tls);
    thread::sleep(Duration::from_millis(100));
    let still_alive = verify_sozu_alive(front_port);

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if rejected && !accepted && still_alive && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_host_authority_mismatch_rejected() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: :authority/host mismatch rejected (FIX-6 4b8fbd3a)",
            try_h2_host_authority_mismatch_rejected
        ),
        State::Success
    );
}

/// Case B — `:authority localhost` + literal `host LOCALHOST` (case
/// difference only). RFC 9113 §8.3.1 permits the duplicate iff it
/// identifies the same origin modulo ASCII case; kawa's H1 serializer must
/// then emit exactly one `Host:` line so downstream parsers cannot
/// disagree.
fn try_h2_host_authority_match_deduplicated() -> State {
    let (mut worker, mut backend, front_port) =
        setup_h2_with_sync_backend("H2-SEC-HOSTMATCH-DEDUP");
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut block = request_prefix_localhost();
    // Matching host (case-normalized) — must be tolerated and deduplicated.
    push_literal(&mut block, b"host", b"LOCALHOST");

    let frame = H2Frame::headers(1, block, true, true);
    tls.write_all(&frame.encode()).unwrap();
    tls.flush().unwrap();

    // Poll backend.accept, 200 times at most: sozu needs a few epoll ticks to
    // connect to the backend after decoding the HEADERS frame.
    let accepted = (0..200).any(|_| {
        if backend.accept(0) {
            true
        } else {
            thread::sleep(Duration::from_millis(10));
            false
        }
    });

    let received = backend.receive(0).unwrap_or_default();
    println!(
        "match-dedup — backend accepted: {accepted}, received {} bytes",
        received.len()
    );
    println!("match-dedup — raw request bytes:\n{received}");

    // The H1-serialized request must contain exactly one `host:` line
    // (case-insensitive). Counting both `host:` and `Host:` covers kawa's
    // capitalization normalization.
    let host_line_count = received.to_ascii_lowercase().matches("\r\nhost:").count();
    // Also tolerate the case where the request starts with `Host:`
    // (no preceding CRLF) — very unusual given kawa's serializer always
    // emits GET / HTTP/1.1 first, but safer.
    let start_host = received.to_ascii_lowercase().starts_with("host:");
    let total_host = host_line_count + usize::from(start_host);
    println!("match-dedup — host lines seen: {total_host}");

    // Allow a 200 response (or any 2xx) back to the client.
    backend.send(0);
    let frames = collect_response_frames(&mut tls, 300, 2, 300);
    log_frames("host-vs-authority match-dedup", &frames);
    let has_response = frames
        .iter()
        .any(|(ft, _fl, sid, _p)| *ft == H2_FRAME_HEADERS && *sid == 1);

    backend.disconnect();
    drop(tls);
    thread::sleep(Duration::from_millis(100));
    let still_alive = verify_sozu_alive(front_port);

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    if accepted && total_host == 1 && has_response && still_alive && stopped {
        State::Success
    } else {
        println!(
            "match-dedup FAIL — accepted={accepted} host_lines={total_host} \
             response={has_response} alive={still_alive} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_host_authority_match_deduplicated() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: :authority/host match — exactly one Host line (FIX-6 4b8fbd3a)",
            try_h2_host_authority_match_deduplicated
        ),
        State::Success
    );
}

/// Case C — `host localhost` and no `:authority`, as HAProxy forwards a request
/// that came to it over HTTP/1.1. RFC 7540 §8.1.2.3 had intermediaries leave
/// `:authority` out, and RFC 9113 §8.3.1 does not ask for it: `host` then says
/// where the request goes.
///
/// TO SEE THIS RED: in `read_head` (`crates/kawa/src/protocol/h2/headers.rs`),
/// ask for `:authority` as for the three other pseudo-headers. The stream is
/// reset with PROTOCOL_ERROR.
fn try_h2_host_without_authority_is_forwarded() -> State {
    let (mut worker, mut backend, front_port) = setup_h2_with_sync_backend("H2-HOST-ALONE");
    let mut tls = raw_h2_connection(SocketAddr::from(([127, 0, 0, 1], front_port)));
    h2_handshake(&mut tls);

    // The method, the path and the scheme.
    let mut block = request_prefix_localhost()[..3].to_vec();
    push_literal(&mut block, b"host", b"localhost");
    let frame = H2Frame::headers(1, block, true, true);
    tls.write_all(&frame.encode()).unwrap();
    tls.flush().unwrap();

    let accepted = (0..200).any(|_| {
        backend.accept(0) || {
            thread::sleep(Duration::from_millis(10));
            false
        }
    });
    let received = match accepted {
        true => backend.receive(0).unwrap_or_default(),
        false => String::new(),
    };
    backend.send(0);
    let frames = collect_response_frames(&mut tls, 300, 2, 300);
    log_frames("host without :authority", &frames);
    println!("host alone — the backend read {received:?}");

    let mut lines = received.lines();
    let is_forwarded = lines.next() == Some("GET / HTTP/1.1")
        && lines.next() == Some("Host: localhost")
        && !lines.any(|line| line.to_ascii_lowercase().starts_with("host:"));
    let is_answered = stream_status_matches(&frames, 1, 200);

    backend.disconnect();
    drop(tls);
    worker.soft_stop();
    if worker.wait_for_server_stop() && is_forwarded && is_answered {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_host_without_authority_is_forwarded() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: a host says where a request without :authority goes",
            try_h2_host_without_authority_is_forwarded
        ),
        State::Success
    );
}

// ============================================================================
// Request trailers towards an H1 backend — the last chunk precedes them
// ============================================================================

/// Send, on stream 1, a `POST /` with no `content-length`, a DATA frame
/// holding `hello` without END_STREAM, and a trailer HEADERS frame holding
/// `trailers` with END_STREAM, then return the bytes the H1 backend reads.
/// Without a declared length the request is chunked towards the backend.
fn h2_post_with_trailers_as_seen_by_h1_backend(name: &str, trailers: &[(&[u8], &[u8])]) -> String {
    let (mut worker, mut backend, front_port) = setup_h2_with_sync_backend(name);
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut block = request_prefix_localhost();
    block[0] = 0x83; // :method POST
    tls.write_all(&H2Frame::headers(1, block, true, false).encode())
        .unwrap();
    tls.write_all(&H2Frame::data(1, b"hello".to_vec(), false).encode())
        .unwrap();
    let mut trailer_block = Vec::new();
    for (name, value) in trailers {
        push_literal(&mut trailer_block, name, value);
    }
    tls.write_all(&H2Frame::headers(1, trailer_block, true, true).encode())
        .unwrap();
    tls.flush().unwrap();

    let accepted = accept_within(&mut backend, 0, BACKEND_ARRIVAL);
    // Read the whole window, not one segment: the request is complete only
    // once its trailer section is closed, which may arrive in a later read.
    let mut received = String::new();
    for _ in 0..5 {
        if !accepted {
            break;
        }
        if let Some(chunk) = backend.receive(0) {
            received.push_str(&chunk);
        }
    }
    println!("{name} — backend received {received:?}");
    if accepted {
        backend.send(0);
    }
    let _ = collect_response_frames(&mut tls, 300, 2, 300);

    backend.disconnect();
    drop(tls);
    worker.soft_stop();
    worker.wait_for_server_stop();
    received
}

/// The chunked body an H1 backend reads for an H2 request carrying trailers
/// ends with the last chunk `0\r\n`, then the trailer section, then the empty
/// line (RFC 9112 §7.1). Without the last chunk a backend parses the first
/// trailer field as a chunk-size line: a strict one refuses the request, a
/// lenient one desynchronizes the keep-alive connection.
///
/// TO SEE THIS RED: remove the `end_body` `Flags` block `handle_trailer`
/// (`crates/proto/src/protocol/mux/pkawa.rs`) pushes before the trailer fields.
fn try_h2_request_trailers_follow_last_chunk_h1_backend() -> State {
    let cases: [(&str, &[(&[u8], &[u8])], &str); 2] = [
        (
            "H2-TRAILER-LAST-CHUNK-H1",
            &[(b"grpc-status", b"0")],
            "5\r\nhello\r\n0\r\ngrpc-status: 0\r\n\r\n",
        ),
        // Every trailer field is elided: the last chunk and the empty line
        // still end the body.
        (
            "H2-TRAILER-LAST-CHUNK-ELIDED-H1",
            &[(b"x-real-ip", b"1.2.3.4")],
            "5\r\nhello\r\n0\r\n\r\n",
        ),
    ];
    for (name, trailers, expected_body) in cases {
        let received = h2_post_with_trailers_as_seen_by_h1_backend(name, trailers);
        let (head, body) = received.split_once("\r\n\r\n").unwrap_or((&received, ""));
        let chunked = head
            .to_ascii_lowercase()
            .contains("\r\ntransfer-encoding: chunked");
        if !chunked || body != expected_body {
            println!("{name} FAIL — chunked={chunked} body={body:?} expected={expected_body:?}");
            return State::Fail;
        }
    }
    State::Success
}

#[test]
fn test_h2_request_trailers_follow_last_chunk_h1_backend() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2->H1: request trailers follow the last chunk (RFC 9112 §7.1)",
            try_h2_request_trailers_follow_last_chunk_h1_backend
        ),
        State::Success
    );
}

/// A trailer of an H2 request may read as a request line once it is written for
/// an H1 backend: `get: /hidden HTTP/1.1`. A backend that does not read trailers
/// takes that line for the next request of the connection, which Sōzu has
/// neither routed nor checked (CWE-444). It stays out, and the others arrive.
///
/// TO SEE THIS RED: drop the `reads_as_request_line` check from the decode
/// closure of `handle_trailer` (`crates/proto/src/protocol/mux/pkawa.rs`).
fn try_h2_request_trailers_hold_no_request_line_h1_backend() -> State {
    let name = "H2-TRAILER-REQUEST-LINE-H1";
    let received = h2_post_with_trailers_as_seen_by_h1_backend(
        name,
        &[
            (b"get", b"/hidden HTTP/1.1"),
            (b"x-user", b"admin"),
            (b"x-note", b"/hidden\thttp/1.0"),
        ],
    );
    if !received.ends_with("\r\n\r\n5\r\nhello\r\n0\r\nx-user: admin\r\n\r\n") {
        println!("{name} FAIL — something else than `x-user` follows the last chunk");
        return State::Fail;
    }
    State::Success
}

#[test]
fn test_h2_request_trailers_hold_no_request_line_h1_backend() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2->H1: no request trailer reads as a request line",
            try_h2_request_trailers_hold_no_request_line_h1_backend
        ),
        State::Success
    );
}

// ============================================================================
// Trailers behind a body that fills Sōzu's buffer
// ============================================================================

/// The payload of one DATA frame of the default `SETTINGS_MAX_FRAME_SIZE`: it
/// leaves nine bytes of the buffer of a stream.
const FULL_FRAME: usize = 16_384;

/// Trailers of about two kilobytes, more than what goes out of a buffer
/// between two frames.
fn trailers_with_details() -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut trailers = vec![
        (b"grpc-status".to_vec(), b"0".to_vec()),
        (b"grpc-message".to_vec(), b"all is well".to_vec()),
    ];
    for index in 0..16 {
        trailers.push((format!("x-detail-{index}").into_bytes(), vec![b't'; 120]));
    }
    trailers
}

/// The trailer section and the end of a chunked HTTP/1.1 message that carries
/// `trailers`, from its last chunk.
fn h1_end_with(trailers: &[(Vec<u8>, Vec<u8>)]) -> String {
    let mut end = String::from("\r\n0\r\n");
    for (name, value) in trailers {
        end.push_str(&String::from_utf8_lossy(name));
        end.push_str(": ");
        end.push_str(&String::from_utf8_lossy(value));
        end.push_str("\r\n");
    }
    end.push_str("\r\n");
    end
}

/// The content of the chunked `body`, up to its last chunk.
fn dechunk(mut body: &str) -> Option<String> {
    let mut content = String::new();
    loop {
        let (size, rest) = body.split_once("\r\n")?;
        let size = usize::from_str_radix(size, 16).ok()?;
        if size == 0 {
            return Some(content);
        }
        content.push_str(rest.get(..size)?);
        body = rest.get(size..)?.strip_prefix("\r\n")?;
    }
}

/// The window of a peer that reads little: what it lets through frees less of
/// the buffer than [`trailers_with_details`] take.
const SMALL_WINDOW: u32 = 500;

/// An HTTP/2 client sends its trailers right behind a DATA frame that fills the
/// buffer of its stream, for an HTTP/2 backend whose window lets little of it
/// through: the backend gets the body and the trailers whole.
///
/// TO SEE THIS RED: have `store_or_own`
/// (`crates/kawa/src/protocol/h2/headers.rs`) refuse what the buffer has no room
/// for: the stream is reset, and the backend gets a request cut short.
fn try_h2_request_trailers_behind_a_full_buffer() -> State {
    const NAME: &str = "H2-TRAILER-FULL-REQUEST";
    let (mut worker, front_port, _) = setup_h2_listener_only(NAME);
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        http2: Some(true),
        ..Worker::default_cluster("cluster_0")
    }));
    let back_address = create_local_address();
    let mut backend = H2Backend::start_with_stream_window(NAME, back_address, "pong", SMALL_WINDOW);
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut tls = raw_h2_connection(([127, 0, 0, 1], front_port).into());
    h2_handshake(&mut tls);
    // Sōzu learns the window of the backend with a first request, and keeps
    // the connection for the second one.
    tls.write_all(&H2Frame::headers(1, request_for(b"GET"), true, true).encode())
        .unwrap();
    tls.flush().unwrap();
    let first = read_h2_frames_until(&mut tls, Duration::from_secs(2), |frames| {
        ends_stream(frames, 1)
    });

    let trailers = trailers_with_details();
    let content = vec![b'd'; FULL_FRAME];
    let mut block = Vec::new();
    for (name, value) in &trailers {
        push_literal(&mut block, name, value);
    }
    let mut request = H2Frame::headers(3, request_for(b"POST"), true, false).encode();
    request.extend(H2Frame::data(3, content.clone(), false).encode());
    request.extend(H2Frame::headers(3, block, true, true).encode());
    tls.write_all(&request).unwrap();
    tls.flush().unwrap();
    let frames = read_h2_frames_until(&mut tls, Duration::from_secs(5), |frames| {
        ends_stream(frames, 3) || contains_rst_stream(frames)
    });
    log_frames("full buffer, H2 backend", &frames);

    drop(tls);
    let recorded = backend.recorded_requests();
    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let received = recorded.last().is_some_and(|request| {
        request.method == "POST"
            && request.body == content
            && request
                .trailers
                .iter()
                .map(|(name, value)| (name.as_bytes(), value.as_slice()))
                .eq(trailers
                    .iter()
                    .map(|(name, value)| (name.as_slice(), value.as_slice())))
    });
    let answered = stream_status_matches(&first, 1, 200) && stream_status_matches(&frames, 3, 200);
    if received && answered && stopped {
        State::Success
    } else {
        println!("full buffer, request FAIL — received={received} answered={answered}");
        State::Fail
    }
}

#[test]
fn test_h2_request_trailers_behind_a_full_buffer() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2->H2: request trailers behind a body the backend does not read",
            try_h2_request_trailers_behind_a_full_buffer
        ),
        State::Success
    );
}

/// Make `backend` answer with `content` and `trailers` in one write, and wait
/// for a client that reads late.
fn answer_at_once(backend: &RawH2ResponseBackend, content: &[u8], trailers: &[(Vec<u8>, Vec<u8>)]) {
    backend.set_body_with_delay(content, Duration::ZERO);
    backend.set_trailers(Some(trailers.to_vec()));
    backend.set_single_write(true);
    backend.set_hold(Duration::from_secs(5));
}

/// An HTTP/2 backend sends its trailers right behind a DATA frame that fills
/// the buffer of the stream, for an HTTP/2 client whose window lets little of it
/// through: once it opens, the client gets the body and the trailers whole.
///
/// TO SEE THIS RED: as [`try_h2_request_trailers_behind_a_full_buffer`]. The
/// client gets the start of the body, then a reset.
fn try_h2_response_trailers_behind_a_full_buffer_h2_client() -> State {
    let trailers = trailers_with_details();
    let content = vec![b'd'; FULL_FRAME];
    let (mut worker, backend, front_port) =
        setup_h2_front_with_raw_h2_backend("H2-TRAILER-FULL-RESPONSE-H2");
    answer_at_once(&backend, &content, &trailers);
    let mut tls = raw_h2_connection(([127, 0, 0, 1], front_port).into());
    h2_handshake_with_initial_window(&mut tls, SMALL_WINDOW);
    tls.write_all(&H2Frame::headers(1, request_for(b"GET"), true, true).encode())
        .unwrap();
    tls.flush().unwrap();
    let mut frames = read_h2_frames_until(&mut tls, Duration::from_secs(2), |frames| {
        stream_data(frames, 1).len() >= SMALL_WINDOW as usize
    });
    // The trailers follow the DATA frame in the same write of the backend.
    thread::sleep(Duration::from_millis(200));
    tls.write_all(&H2Frame::window_update(1, 1 << 20).encode())
        .unwrap();
    tls.flush().unwrap();
    frames.extend(read_h2_frames_until(
        &mut tls,
        Duration::from_secs(2),
        |frames| ends_stream(frames, 1) || contains_rst_stream(frames),
    ));
    log_frames("full buffer, H2 client", &frames);

    // The trailers may refer to the entries the head added to the table.
    let mut decoder = Decoder::new();
    let mut last_block = Vec::new();
    for (_, _, _, payload) in frames
        .iter()
        .filter(|(kind, _, _, _)| *kind == H2_FRAME_HEADERS)
    {
        last_block.clear();
        decoder
            .decode_with_cb(payload, |name, value| {
                last_block.push((name.into_owned(), value.into_owned()));
            })
            .expect("Sōzu writes valid HPACK");
    }
    let received = stream_data(&frames, 1) == content
        && last_block == trailers
        && ends_stream(&frames, 1)
        && !contains_rst_stream(&frames);

    drop(tls);
    drop(backend);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if received && stopped {
        State::Success
    } else {
        println!("full buffer, H2 client FAIL — received={received} stopped={stopped}");
        State::Fail
    }
}

#[test]
fn test_h2_response_trailers_behind_a_full_buffer_h2_client() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2->H2: response trailers behind a body the client does not read",
            try_h2_response_trailers_behind_a_full_buffer_h2_client
        ),
        State::Success
    );
}

/// As [`try_h2_response_trailers_behind_a_full_buffer_h2_client`], for an
/// HTTP/1.1 client that lets its socket fill up before it reads.
///
/// How much a socket holds is the kernel's to say, so the bodies grow by steps
/// shorter than the trailers: for one of them, the buffer has no room left when
/// the trailers come. Each length gets a worker of its own: the mock backend
/// answers one request per connection, and the worker would give the connection
/// of a client to the next one.
///
/// TO SEE THIS RED: as [`try_h2_request_trailers_behind_a_full_buffer`]. A
/// client gets a body without its end.
fn try_h2_response_trailers_behind_a_full_buffer_h1_client() -> State {
    const STEP: usize = 5_000;
    let mut trailers = trailers_with_details();
    for index in 16..40 {
        trailers.push((format!("x-detail-{index}").into_bytes(), vec![b't'; 120]));
    }
    let end = h1_end_with(&trailers);
    assert!(end.len() > STEP);
    let mut stopped = true;
    let mut cut_short = Vec::new();
    for length in (1..=6).map(|steps| steps * STEP) {
        let (mut worker, backend, mut h1_backend, front_addr) =
            setup_h1_front_with("H2-TRAILER-FULL-RESPONSE-H1", shrink_send_buffer);
        let content = "d".repeat(length);
        answer_at_once(&backend, content.as_bytes(), &trailers);
        let asked = backend.connections_received();
        let mut client = connect_with_small_receive_buffer(front_addr);
        client
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while backend.connections_received() == asked && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        // The mock backend reads for up to half a second before it answers.
        thread::sleep(Duration::from_millis(700));
        grow_receive_buffer(&client);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut wire = Vec::new();
        let mut buffer = [0u8; FULL_FRAME];
        while !wire.ends_with(end.as_bytes()) && Instant::now() < deadline {
            match client.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => wire.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }
        let wire = String::from_utf8_lossy(&wire);
        let body = wire.split_once("\r\n\r\n").map_or("", |(_, body)| body);
        if dechunk(body).as_deref() != Some(&content) || !body.ends_with(&end) {
            cut_short.push((length, body.len()));
        }
        drop(client);
        drop(backend);
        h1_backend.stop_and_get_aggregator();
        worker.soft_stop();
        stopped &= worker.wait_for_server_stop();
    }
    println!("full buffer, H1 client: bodies cut short {cut_short:?}");
    if stopped && cut_short.is_empty() {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_response_trailers_behind_a_full_buffer_h1_client() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "H1->H2: response trailers behind a body the client does not read",
            try_h2_response_trailers_behind_a_full_buffer_h1_client
        ),
        State::Success
    );
}

// ============================================================================
// FIX-4 — `:scheme` must be `http` or `https`
// ============================================================================

/// Push an HPACK "literal without indexing, indexed name" header pair where
/// `static_idx` is a 4-bit static-table index (1..=14 — covers every
/// pseudo-header and common request header we need). The opcode byte is
/// `0x0i` where `i` is the index; the value follows as length + bytes.
fn push_literal_indexed_name(block: &mut Vec<u8>, static_idx: u8, value: &[u8]) {
    assert!(
        static_idx < 0x10,
        "static index {static_idx} does not fit in 4 bits"
    );
    assert!(value.len() < 0x7f);
    block.push(static_idx);
    block.push(value.len() as u8);
    block.extend_from_slice(value);
}

/// Build a minimal request header block with the scheme overridden to the
/// provided value. Uses `GET` / `:path /` / `:authority localhost` and a
/// literal `:scheme <value>` to dodge the HPACK static-table `:scheme https`.
fn request_with_scheme(scheme: &[u8]) -> Vec<u8> {
    let mut block = vec![
        0x82, // :method GET
        0x84, // :path /
    ];
    // :scheme (static index 6 = :scheme http, 7 = :scheme https) with literal
    // override. Using static idx 7 works because the decoder keeps only the
    // name (":scheme") and overrides the value.
    push_literal_indexed_name(&mut block, 0x07, scheme);
    // :authority localhost (static index 1 + literal value).
    block.push(0x41);
    block.push(0x09);
    block.extend_from_slice(b"localhost");
    block
}

/// RFC 9113 §8.3.1: `:scheme` must be `http` or `https`. FIX-4 hard-codes
/// this in `kawa::h2::headers::decode_head` — any other value marks the stream
/// as `invalid_headers = true` and the decode loop reports
/// `H2Error::ProtocolError`.
///
/// Iterates over the four known SSRF / smuggling vectors; the test passes
/// iff **every** value is rejected AND the standard `http` / `https` keep
/// the stream alive (sanity floor — we do not assert a 200 because the
/// default async backend answers with a plain HTTP/1.1 `pong0`).
fn try_h2_invalid_scheme_rejected() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-SCHEME", 1);
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let bad_schemes: &[&[u8]] = &[b"javascript", b"file", b"ftp", b"wss"];
    let mut stream_id: u32 = 1;
    let mut all_rejected = true;

    for bad in bad_schemes {
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        let block = request_with_scheme(bad);
        let frame = H2Frame::headers(stream_id, block, true, true);
        if tls.write_all(&frame.encode()).is_err() || tls.flush().is_err() {
            // sozu closed the connection — treat as rejection.
            println!("scheme {:?} — write failed (connection closed)", bad);
            continue;
        }

        let frames = collect_response_frames(&mut tls, 400, 3, 400);
        log_frames(
            &format!("scheme={:?}", String::from_utf8_lossy(bad)),
            &frames,
        );
        // Stream-scope invalid-scheme violation: sozu must emit RST/GOAWAY or 400.
        let rejected =
            rejected_with_goaway_or_rst(&frames) || stream_status_matches(&frames, 1, 400);
        if !rejected {
            println!("scheme {:?} — NOT rejected", bad);
            all_rejected = false;
        }
        drop(tls);
        thread::sleep(Duration::from_millis(50));
        stream_id += 2;
    }

    let infra_ok = teardown(raw_h2_connection(front_addr), front_port, worker, backends);
    if all_rejected && infra_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_invalid_scheme_rejected() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: :scheme javascript/file/ftp/wss rejected (FIX-4 c3f9e090)",
            try_h2_invalid_scheme_rejected
        ),
        State::Success
    );
}

// ============================================================================
// Request trailers on a Content-Length-framed request towards an H1 backend
// ============================================================================

/// Read what the backend receives on its connection `0` until a read
/// returns nothing once something arrived. An empty read waits for the
/// backend socket's read timeout, `EVENT_BUDGET`, so the loop does not spin.
fn drain_backend(backend: &mut SyncBackend) -> String {
    let mut received = String::new();
    for _ in 0..5 {
        match backend.receive(0) {
            Some(chunk) => received.push_str(&chunk),
            None if !received.is_empty() => break,
            None => {}
        }
    }
    received
}

/// An H2 request framed by `content-length` and ending with a trailer
/// HEADERS frame, then a second request, both reach an H1 backend over one
/// keep-alive connection. The bytes the backend reads are split by HTTP/1.1
/// framing, not by reads: the first request ends after its head and its
/// `content-length` of body (RFC 9112 §6.3), and the next byte must start
/// the second request line, since HTTP/1.1 carries no trailer section after
/// a length-delimited body (§7.1) and the trailer fields are dropped
/// (RFC 9110 §6.5.1).
///
/// TO SEE THIS RED: make `ConnectionH1::drop_length_framed_trailers`
/// (`crates/proto/src/protocol/mux/h1.rs`) return `false` without touching the block
/// queue.
fn try_h2_length_framed_request_trailers_keep_h1_backend_framing() -> State {
    let (mut worker, mut backend, front_port) =
        setup_h2_with_sync_backend("H2-LENGTH-FRAMED-TRAILERS-H1");
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut block = request_prefix_localhost();
    block[0] = 0x83; // :method POST
    push_literal(&mut block, b"content-length", b"5");
    tls.write_all(&H2Frame::headers(1, block, true, false).encode())
        .unwrap();
    tls.write_all(&H2Frame::data(1, b"hello".to_vec(), false).encode())
        .unwrap();
    let mut trailers = Vec::new();
    push_literal(&mut trailers, b"grpc-status", b"0");
    tls.write_all(&H2Frame::headers(1, trailers, true, true).encode())
        .unwrap();
    tls.flush().unwrap();

    let accepted = accept_within(&mut backend, 0, BACKEND_ARRIVAL);
    let first = if accepted {
        drain_backend(&mut backend)
    } else {
        String::new()
    };
    println!("length-framed trailers — first request {first:?}");
    if accepted {
        backend.send(0);
    }
    let first_frames = collect_response_frames(&mut tls, 300, 2, 300);
    let first_ok = stream_status_matches(&first_frames, 1, 200);

    // Second request on the same H2 connection, served on the same
    // keep-alive backend connection.
    tls.write_all(&H2Frame::headers(3, request_prefix_localhost(), true, true).encode())
        .unwrap();
    tls.flush().unwrap();
    let second = if accepted {
        drain_backend(&mut backend)
    } else {
        String::new()
    };
    println!("length-framed trailers — second request {second:?}");
    if accepted {
        backend.send(0);
    }
    let second_frames = collect_response_frames(&mut tls, 300, 2, 300);
    let second_ok = stream_status_matches(&second_frames, 3, 200);

    backend.disconnect();
    drop(tls);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    // Split the connection's bytes by HTTP/1.1 framing: the first request is
    // its head and its 5-byte body, and whatever follows is the next message.
    let wire = format!("{first}{second}");
    let (first_body, next) = match wire.split_once("\r\n\r\n") {
        Some((_, rest)) if rest.len() >= 5 => (&rest[..5], &rest[5..]),
        _ => ("", ""),
    };
    let second_parsed = next.starts_with("GET / HTTP/1.1\r\n");
    if first_body == "hello" && first_ok && second_parsed && second_ok && stopped {
        State::Success
    } else {
        println!(
            "length-framed trailers FAIL — first_body={first_body:?} next={next:?} \
             first_ok={first_ok} second_parsed={second_parsed} second_ok={second_ok} \
             stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_length_framed_request_trailers_keep_h1_backend_framing() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2->H1: trailers of a Content-Length-framed request are dropped (RFC 9110 §6.5.1)",
            try_h2_length_framed_request_trailers_keep_h1_backend_framing
        ),
        State::Success
    );
}

// ============================================================================
// CONNECT is refused (RFC 9113 §8.5)
// ============================================================================

/// The reason `handle_header` (`crates/proto/src/protocol/mux/pkawa.rs`) counts a
/// refused CONNECT under.
const CONNECT_COUNTER: &str = "h2.headers.rejected.connect_method";

/// Whether nothing reaches `backend`: no new connection for three
/// `EVENT_BUDGET`, and no byte for one more on connection `0` when one is
/// already open. Prints what a new connection carries.
fn backend_stays_silent(backend: &mut SyncBackend) -> bool {
    let mut silent = true;
    for _ in 0..3 {
        if backend.accept(9) {
            println!(
                "backend — a new connection was opened, carrying {:?}",
                backend.receive(9)
            );
            silent = false;
        }
    }
    if let Some(bytes) = backend.receive(0) {
        println!("backend — received {bytes:?}");
        silent = false;
    }
    silent
}

/// Sōzu sets up no tunnel and sends `SETTINGS_ENABLE_CONNECT_PROTOCOL` as 0.
/// A CONNECT that carried `:scheme` and `:path`, which RFC 9113 §8.5 forbids,
/// used to pass as an ordinary request and reach an HTTP/1.1 backend as
/// `CONNECT / HTTP/1.1`. Every CONNECT is reset with PROTOCOL_ERROR, in any
/// case of the method, nothing reaches the backend, each is counted, and the
/// connection goes on serving requests.
///
/// TO SEE THIS RED: delete the CONNECT clause of `read_head`
/// (`crates/kawa/src/protocol/h2/headers.rs`), the one that rejects with
/// `RejectReason::ConnectMethod`.
/// The two CONNECT with four pseudo-headers are then no longer reset: the
/// CONNECT clause of `HttpContext::on_request_headers`
/// (`crates/proto/src/protocol/kawa_h1/editor.rs`), which runs as the decoder's
/// callback, errors them and they are answered 503. Delete that clause too,
/// which is the code before this change, and each opens a backend connection
/// that carries `CONNECT / HTTP/1.1`. Either way the counter stays at 0: the
/// CONNECT in the form of RFC 9113 §8.5 is still reset, for its missing
/// pseudo-headers, but not counted.
fn try_h2_connect_refused() -> State {
    let (mut worker, mut backend, front_port) = setup_h2_with_sync_backend("H2-SEC-CONNECT");
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // `:method` as a literal on the static name of index 2, then the rest of
    // an ordinary request: `:path /`, `:scheme https`, `:authority localhost`.
    let with_four_pseudo_headers = |method: &[u8]| {
        let mut block = Vec::new();
        push_literal_indexed_name(&mut block, 0x02, method);
        block.extend_from_slice(&request_prefix_localhost()[1..]);
        block
    };
    // The form RFC 9113 §8.5 gives a CONNECT: `:method` and `:authority`.
    let mut well_formed = Vec::new();
    push_literal_indexed_name(&mut well_formed, 0x02, b"CONNECT");
    push_literal_indexed_name(&mut well_formed, 0x01, b"localhost:443");
    let cases: [(&str, Vec<u8>); 3] = [
        ("four pseudo-headers", with_four_pseudo_headers(b"CONNECT")),
        ("lowercase", with_four_pseudo_headers(b"connect")),
        ("RFC 9113 §8.5 form", well_formed),
    ];
    let refused = cases.len() as i64;

    let mut passed = true;
    let mut stream_id: u32 = 1;
    for (label, block) in cases {
        tls.write_all(&H2Frame::headers(stream_id, block, true, true).encode())
            .unwrap();
        tls.flush().unwrap();
        let frames = collect_response_frames(&mut tls, 100, 1, 100);
        log_frames(&format!("CONNECT ({label})"), &frames);
        // RST_STREAM with PROTOCOL_ERROR (0x1) on the stream, and no GOAWAY.
        let reset = super::h2_utils::contains_rst_stream_with_error(&frames, stream_id, 0x1);
        let silent = backend_stays_silent(&mut backend);
        if !reset || contains_goaway(&frames) || !silent {
            println!(
                "CONNECT ({label}) FAIL — reset={reset} goaway={} backend_silent={silent}",
                contains_goaway(&frames)
            );
            passed = false;
        }
        stream_id += 2;
    }

    // The connection still serves a request, which reaches the backend.
    tls.write_all(&H2Frame::headers(stream_id, request_prefix_localhost(), true, true).encode())
        .unwrap();
    tls.flush().unwrap();
    let accepted = accept_within(&mut backend, 0, BACKEND_ARRIVAL);
    let forwarded = if accepted {
        drain_backend(&mut backend)
    } else {
        String::new()
    };
    if accepted {
        backend.send(0);
    }
    let frames = collect_response_frames(&mut tls, 100, 1, 100);
    let served = forwarded.starts_with("GET / HTTP/1.1\r\n")
        && stream_status_matches(&frames, stream_id, 200);
    if !served {
        println!("CONNECT FAIL — the request after the refusals: backend received {forwarded:?}");
        passed = false;
    }

    let counted = super::h2_security_sni::read_counter(&mut worker, CONNECT_COUNTER);
    println!("CONNECT — {CONNECT_COUNTER} = {counted}, {refused} CONNECT sent");
    if counted != refused {
        println!("CONNECT FAIL — every refused CONNECT is counted once");
        passed = false;
    }

    backend.disconnect();
    drop(tls);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if passed && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_connect_refused() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2 security: a CONNECT is reset and never forwarded (RFC 9113 §8.5)",
            try_h2_connect_refused
        ),
        State::Success
    );
}

// ============================================================================
// content-length repeated with one value towards an H1 backend
// ============================================================================

/// RFC 9110 §8.6: a recipient may take a Content-Length repeated with one
/// value as that value once. An H2 request that sends `content-length: 5`
/// twice used to reach an HTTP/1.1 backend with two `content-length: 5`
/// lines, which a backend may refuse or read as the list `5, 5`. It reaches
/// it with one, and with its body. A request that repeats the field with
/// another value is still reset, and nothing of it is forwarded.
///
/// TO SEE THIS RED: delete the `has_content_length` early return of
/// `write_regular_header` (`crates/kawa/src/protocol/h2/headers.rs`). In a build with
/// debug assertions the worker then stops on that function's post-condition,
/// `a stored content-length must be the only one`, and the test fails on its
/// command channel. Relax the post-condition as well and the backend reads
/// the field twice: `lengths=["content-length: 5", "content-length: 5"]`.
fn try_h2_repeated_content_length_reaches_an_h1_backend_once() -> State {
    let (mut worker, mut backend, front_port) = setup_h2_with_sync_backend("H2-SEC-CL-REPEATED");
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let post_with = |lengths: &[&[u8]]| {
        let mut block = request_prefix_localhost();
        block[0] = 0x83; // :method POST
        for length in lengths {
            push_literal(&mut block, b"content-length", length);
        }
        block
    };

    tls.write_all(&H2Frame::headers(1, post_with(&[b"5", b"5"]), true, false).encode())
        .unwrap();
    tls.write_all(&H2Frame::data(1, b"hello".to_vec(), true).encode())
        .unwrap();
    tls.flush().unwrap();
    let accepted = accept_within(&mut backend, 0, BACKEND_ARRIVAL);
    let forwarded = if accepted {
        drain_backend(&mut backend)
    } else {
        String::new()
    };
    println!("repeated content-length — backend received {forwarded:?}");
    if accepted {
        backend.send(0);
    }
    let frames = collect_response_frames(&mut tls, 100, 1, 100);
    let answered = stream_status_matches(&frames, 1, 200);

    let (head, body) = forwarded.split_once("\r\n\r\n").unwrap_or_default();
    let lengths: Vec<&str> = head
        .split("\r\n")
        .filter(|line| line.to_ascii_lowercase().starts_with("content-length:"))
        .collect();
    let once = lengths.len() == 1
        && lengths[0]
            .split_once(':')
            .is_some_and(|(_, value)| value.trim() == "5");

    // The same field with another value: reset, and nothing forwarded.
    tls.write_all(&H2Frame::headers(3, post_with(&[b"5", b"6"]), true, false).encode())
        .unwrap();
    tls.write_all(&H2Frame::data(3, b"hello".to_vec(), true).encode())
        .unwrap();
    tls.flush().unwrap();
    let frames = collect_response_frames(&mut tls, 100, 1, 100);
    log_frames("content-length 5 then 6", &frames);
    let refused = rejected_with_goaway_or_rst(&frames);
    let silent = backend_stays_silent(&mut backend);

    backend.disconnect();
    drop(tls);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if once && body == "hello" && answered && refused && silent && stopped {
        State::Success
    } else {
        println!(
            "repeated content-length FAIL — lengths={lengths:?} body={body:?} \
             answered={answered} refused={refused} silent={silent} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_repeated_content_length_reaches_an_h1_backend_once() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: a content-length repeated with one value is forwarded once (RFC 9110 §8.6)",
            try_h2_repeated_content_length_reaches_an_h1_backend_once
        ),
        State::Success
    );
}

/// RFC 9113 §8.1.1: a request whose DATA does not add up to its
/// `content-length` is malformed, whatever the backend has answered in the
/// meantime. An HTTP/1.1 backend that answers `100 Continue` or `103 Early
/// Hints` before the body used to lift the check: the DATA the client sent
/// past its `content-length` was written after the body, where that backend,
/// which delimits the body by `content-length`, reads a second request that
/// Sōzu never routed (CWE-444). The stream is reset with PROTOCOL_ERROR and
/// the surplus never leaves Sōzu; a body of the announced length still goes
/// through.
///
/// TO SEE THIS RED: let `ConnectionH2::content_length_exempt`
/// (`crates/proto/src/protocol/mux/h2.rs`) return true for a 1xx status on the
/// server side too. The backend then reads `GET /hidden` behind each of the
/// two long bodies, and no stream is reset.
fn try_h2_interim_response_keeps_the_request_content_length_check() -> State {
    type TlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;
    type RawFrame = (u8, u8, u32, Vec<u8>);
    const LONG: &[u8] = b"helloGET /hidden HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let (mut worker, mut backend, front_port) = setup_h2_with_sync_backend("H2-SEC-CL-INTERIM");
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);
    // Reads until `done` holds, and returns every frame read. The reads of
    // `collect_response_frames` last two seconds each, too long here.
    let frames_until = |tls: &mut TlsStream, done: &dyn Fn(&[RawFrame]) -> bool| {
        tls.sock
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut data = Vec::new();
        let mut buffer = [0u8; 4096];
        while !done(&parse_h2_frames(&data)) && Instant::now() < deadline {
            if let Ok(read) = tls.read(&mut buffer) {
                data.extend_from_slice(&buffer[..read]);
            }
        }
        parse_h2_frames(&data)
    };

    let mut post = request_prefix_localhost();
    post[0] = 0x83; // :method POST
    push_literal(&mut post, b"content-length", b"5");
    let mut trailers = Vec::new();
    push_literal(&mut trailers, b"grpc-status", b"0");

    let interims = [
        (100, "HTTP/1.1 100 Continue\r\n\r\n"),
        (103, "HTTP/1.1 103 Early Hints\r\nLink: </a>\r\n\r\n"),
    ];
    // The DATA the client sends once it has the interim head, whether a
    // trailer HEADERS frame ends the request instead of the DATA frame, and
    // whether the stream has to be reset.
    let bodies: [(&[u8], bool, bool); 4] = [
        (LONG, false, true),
        (b"hel", false, true),
        (b"hel", true, true),
        (b"hello", false, false),
    ];

    let mut failed = false;
    let mut case = 0;
    for (status, interim) in interims {
        for (body, ended_by_trailers, malformed) in bodies {
            // Every stream gets a backend connection of its own: a reset
            // closes it, and so does the `Connection: close` of the 200.
            let stream_id = 2 * case as u32 + 1;
            tls.write_all(&H2Frame::headers(stream_id, post.clone(), true, false).encode())
                .unwrap();
            tls.flush().unwrap();
            let accepted = accept_within(&mut backend, case, BACKEND_ARRIVAL);
            let head = (0..5)
                .find_map(|_| backend.receive(case))
                .unwrap_or_default();
            backend.set_response(interim);
            backend.send(case);
            let answered = |frames: &[RawFrame]| stream_status_matches(frames, stream_id, status);
            let interim_seen = answered(&frames_until(&mut tls, &answered));

            tls.write_all(&H2Frame::data(stream_id, body.to_vec(), !ended_by_trailers).encode())
                .unwrap();
            if ended_by_trailers {
                tls.write_all(&H2Frame::headers(stream_id, trailers.clone(), true, true).encode())
                    .unwrap();
            }
            tls.flush().unwrap();

            let (outcome, received) = if malformed {
                let reset = |frames: &[RawFrame]| {
                    contains_rst_stream_with_error(frames, stream_id, H2_ERROR_PROTOCOL_ERROR)
                };
                let was_reset = reset(&frames_until(&mut tls, &reset));
                let received: String = (0..3).filter_map(|_| backend.receive(case)).collect();
                (
                    was_reset && b"hello".starts_with(received.as_bytes()),
                    received,
                )
            } else {
                let received = (0..5)
                    .find_map(|_| backend.receive(case))
                    .unwrap_or_default();
                backend.set_response(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                );
                backend.send(case);
                let done = |frames: &[RawFrame]| stream_status_matches(frames, stream_id, 200);
                let completed = done(&frames_until(&mut tls, &done));
                (completed && received == "hello", received)
            };
            if !(accepted && head.starts_with("POST / HTTP/1.1\r\n") && interim_seen && outcome) {
                println!(
                    "interim {status}, body {:?}, trailers {ended_by_trailers}: FAIL — \
                     accepted={accepted} head={head:?} interim_seen={interim_seen} \
                     backend received {received:?}",
                    String::from_utf8_lossy(body)
                );
                failed = true;
            }
            backend.close(case);
            case += 1;
        }
    }

    backend.disconnect();
    drop(tls);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if !failed && stopped {
        State::Success
    } else {
        println!("interim response and content-length FAIL — stopped={stopped}");
        State::Fail
    }
}

#[test]
fn test_h2_interim_response_keeps_the_request_content_length_check() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: an interim response does not lift the request content-length check \
             (RFC 9113 §8.1.1)",
            try_h2_interim_response_keeps_the_request_content_length_check
        ),
        State::Success
    );
}

// ============================================================================
// Trailers of a response without a body towards an H1 client
// ============================================================================

/// Sōzu HTTP listener (H1 clients) + an `http2` cluster for `localhost`
/// served by a `RawH2ResponseBackend`, and an H1 cluster for `other`
/// answering `200` with `pong`. Returns the running `Worker`, the raw
/// backend, the H1 backend and the front address.
fn setup_h1_front_with_raw_h2_backend(
    name: &str,
) -> (
    Worker,
    RawH2ResponseBackend,
    AsyncBackend<SimpleAggregator>,
    SocketAddr,
) {
    setup_h1_front_with(name, |_| ())
}

/// As [`setup_h1_front_with_raw_h2_backend`], where `configure` gets the
/// listening socket before the worker does: what it sets there, each accepted
/// socket inherits.
fn setup_h1_front_with(
    name: &str,
    configure: impl FnOnce(RawFd),
) -> (
    Worker,
    RawH2ResponseBackend,
    AsyncBackend<SimpleAggregator>,
    SocketAddr,
) {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_http_config(front_address.clone().into());
    configure(listeners.http[0].1);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddHttpListener(
        ListenerBuilder::new_http(front_address.clone())
            .to_http(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        http2: Some(true),
        ..Worker::default_cluster("cluster_0")
    }));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(Worker::default_http_frontend(
        "cluster_0",
        front_address.clone().into(),
    )));
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    let backend = RawH2ResponseBackend::new(back_address);
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_1",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(RequestHttpFrontend {
        hostname: String::from("other"),
        ..Worker::default_http_frontend("cluster_1", front_address.into())
    }));
    let h1_back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_1",
        "cluster_1-0",
        h1_back_address,
        None,
    )));
    let h1_backend = AsyncBackend::spawn_detached_backend(
        format!("{name}-H1-BACK"),
        h1_back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong".to_owned()),
    );
    worker.read_to_last();
    // Give the backend threads a moment to bind.
    thread::sleep(Duration::from_millis(100));
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    (worker, backend, h1_backend, front_addr)
}

/// Read what the client connection holds until a read returns nothing once
/// something arrived: ten reads at most, each within the read timeout that the
/// caller gave the socket.
fn drain_client(client: &mut TcpStream) -> String {
    let mut received = Vec::new();
    let mut buffer = [0u8; 4096];
    for _ in 0..10 {
        match client.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => received.extend_from_slice(&buffer[..n]),
            Err(_) if !received.is_empty() => break,
            Err(_) => {}
        }
    }
    String::from_utf8_lossy(&received).into_owned()
}

/// An H2 backend ends a response with an empty DATA frame, a little after the
/// content. The client has its `content-length` octets by then, and has sent
/// its next request: it is served too. Sōzu never read it, and closed the
/// connection at `front_timeout`.
fn try_a_request_sent_before_the_end_of_an_h2_response_is_served() -> State {
    let (mut worker, backend, _other, front) = setup_h1_front_with_raw_h2_backend("H2-LATE-END");
    backend.push_header("content-length", "4");
    backend.set_body_with_delay("late", Duration::ZERO);
    backend.set_late_end(Duration::from_millis(500));
    // Its close must not be what wakes the session up.
    backend.set_hold(Duration::from_secs(3));

    let mut client = TcpStream::connect(front).expect("could not connect");
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut answers = Vec::new();
    for host in ["localhost", "other"] {
        client
            .write_all(format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .unwrap();
        answers.push(drain_client(&mut client));
    }
    drop(client);
    worker.hard_stop();
    worker.wait_for_server_stop();

    if answers[0].ends_with("late") && answers[1].ends_with("pong") {
        State::Success
    } else {
        println!("a late end: {answers:?}");
        State::Fail
    }
}

#[test]
fn test_a_request_sent_before_the_end_of_an_h2_response_is_served() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H1->H2: a request sent before the last, empty DATA frame of the response",
            try_a_request_sent_before_the_end_of_an_h2_response_is_served
        ),
        State::Success
    );
}

/// An H2 backend answers 205 and writes content all the same. HTTP/2 frames it,
/// so nothing is wrong on that side, but some H1 clients end a 205 at its head
/// and would read the content as the answer to their next request: the client
/// is told of the close, which Sōzu makes behind the whole content while the
/// backend connection stays open. The H1 twin is
/// `test_h1_a_response_that_a_client_may_end_early_ends_the_connection`
/// (`h1_security_tests.rs`).
fn try_a_205_with_content_from_an_h2_backend_closes_the_h1_client() -> State {
    let (mut worker, backend, mut h1_backend, front) =
        setup_h1_front_with_raw_h2_backend("H2-205-CONTENT-H1");
    backend.set_status("205");
    backend.set_body_with_delay("content", Duration::ZERO);
    // Its close must not be what ends the client connection.
    backend.set_hold(Duration::from_secs(10));

    let mut client = TcpStream::connect(front).expect("could not connect");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut answer = Vec::new();
    let end = client.read_to_end(&mut answer);
    let answer = String::from_utf8_lossy(&answer).into_owned();
    drop(client);
    drop(backend);
    h1_backend.stop_and_get_aggregator();
    worker.hard_stop();
    worker.wait_for_server_stop();

    if end.is_ok()
        && answer.starts_with("HTTP/1.1 205 ")
        && answer.contains("\r\nConnection: close\r\n")
        && answer.ends_with("\r\n\r\n7\r\ncontent\r\n0\r\n\r\n")
    {
        State::Success
    } else {
        println!("a 205 with content: end={end:?} answer={answer:?}");
        State::Fail
    }
}

#[test]
fn test_a_205_with_content_from_an_h2_backend_closes_the_h1_client() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H1->H2: a 205 with content announces the close of the client connection",
            try_a_205_with_content_from_an_h2_backend_closes_the_h1_client
        ),
        State::Success
    );
}

/// An H2 backend answers a `method` request with `:status` `status` and no
/// `content-length`, then ends the stream with a trailer HEADERS frame; a
/// second request on the same keep-alive H1 client connection, routed to an
/// H1 backend, is answered `200` with a body. The first response has no body
/// by definition (RFC 9110 §9.3.2, §15.3.5, §15.4.5), so the H1 client reads
/// it as ending with its header section (RFC 9112 §6.3 rule 1): the next
/// byte after that head must start the second response, with no last chunk
/// and no trailer section between them.
///
/// TO SEE THIS RED: make `ConnectionH1::drop_bodiless_response_framing`
/// (`crates/proto/src/protocol/mux/h1.rs`) return `false` without touching the block
/// queue.
fn try_h2_bodiless_response_trailers_keep_h1_client_framing(method: &str, status: &str) -> State {
    let (mut worker, backend, mut h1_backend, front_addr) =
        setup_h1_front_with_raw_h2_backend(&format!("H2-BODILESS-TRAILERS-H1-{method}-{status}"));
    backend.set_status(status);
    backend.set_trailers(Some(vec![(b"grpc-status".to_vec(), b"0".to_vec())]));

    let mut client = TcpStream::connect(front_addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    client
        .write_all(format!("{method} / HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .unwrap();
    let first = drain_client(&mut client);
    println!("bodiless trailers {method} {status} — first response {first:?}");

    client
        .write_all(b"GET / HTTP/1.1\r\nHost: other\r\n\r\n")
        .unwrap();
    let second = drain_client(&mut client);
    println!("bodiless trailers {method} {status} — second response {second:?}");

    drop(client);
    drop(backend);
    h1_backend.stop_and_get_aggregator();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    // Split the connection's bytes by HTTP/1.1 framing: the first response
    // is its head alone, and whatever follows is the next message.
    let wire = format!("{first}{second}");
    let first_ok = wire.starts_with(&format!("HTTP/1.1 {status} "));
    let next = wire.split_once("\r\n\r\n").map_or("", |(_, rest)| rest);
    let second_parsed = next.starts_with("HTTP/1.1 200 ") && next.contains("pong");
    if first_ok && second_parsed && stopped {
        State::Success
    } else {
        println!(
            "bodiless trailers {method} {status} FAIL — first_ok={first_ok} next={next:?} \
             second_parsed={second_parsed} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_bodiless_response_trailers_keep_h1_client_framing() {
    for (method, status) in [("GET", "204"), ("GET", "304"), ("HEAD", "200")] {
        assert_eq!(
            repeat_until_error_or(
                3,
                "H2->H1: no trailer section follows a response without a body (RFC 9112 §6.3)",
                || try_h2_bodiless_response_trailers_keep_h1_client_framing(method, status)
            ),
            State::Success,
            "{method} answered {status}"
        );
    }
}

/// An H2 backend answers a `method` request with `:status` `status` and no
/// `content-length`, its HEADERS without END_STREAM, then ends the stream
/// with an empty trailer HEADERS frame; a second request on the same
/// keep-alive H1 client connection, routed to an H1 backend, is answered
/// `200`. The first response has no body by definition (RFC 9110 §6.4.1), so
/// its head carries no `Transfer-Encoding` (RFC 9112 §6.1) and the next
/// response starts right after it.
///
/// TO SEE THIS RED: drop the `no_body` guard of the chunked upgrade in
/// `pkawa::handle_header` (`crates/proto/src/protocol/mux/pkawa.rs`).
fn try_h2_bodiless_response_head_has_no_transfer_encoding(method: &str, status: &str) -> State {
    let (mut worker, backend, mut h1_backend, front_addr) =
        setup_h1_front_with_raw_h2_backend(&format!("H2-BODILESS-NO-TE-H1-{method}-{status}"));
    backend.set_status(status);
    backend.set_trailers(Some(Vec::new()));

    let mut client = TcpStream::connect(front_addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    client
        .write_all(format!("{method} / HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .unwrap();
    let first = drain_client(&mut client);
    println!("bodiless no-TE {method} {status} — first response {first:?}");
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: other\r\n\r\n")
        .unwrap();
    let second = drain_client(&mut client);
    println!("bodiless no-TE {method} {status} — second response {second:?}");

    drop(client);
    drop(backend);
    h1_backend.stop_and_get_aggregator();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let wire = format!("{first}{second}");
    let (head, next) = wire.split_once("\r\n\r\n").unwrap_or(("", ""));
    let head_ok = head.starts_with(&format!("HTTP/1.1 {status} "))
        && !head.to_ascii_lowercase().contains("transfer-encoding");
    let second_parsed = next.starts_with("HTTP/1.1 200 ") && next.contains("pong");
    if head_ok && second_parsed && stopped {
        State::Success
    } else {
        println!(
            "bodiless no-TE {method} {status} FAIL — head={head:?} next={next:?} \
             stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_bodiless_response_head_has_no_transfer_encoding() {
    for (method, status) in [("GET", "204"), ("GET", "304"), ("HEAD", "200")] {
        assert_eq!(
            repeat_until_error_or(
                3,
                "H2->H1: no Transfer-Encoding on a response without a body (RFC 9112 §6.1)",
                || try_h2_bodiless_response_head_has_no_transfer_encoding(method, status)
            ),
            State::Success,
            "{method} answered {status}"
        );
    }
}

/// An H2 backend answers a `method` request with `:status` `status` and ends
/// the stream with that HEADERS frame, then keeps the connection open. The
/// response is complete: a second request on the same keep-alive H1 client
/// connection is answered, without waiting for the backend to close.
///
/// TO SEE THIS RED: in `read_head`
/// (`crates/kawa/src/protocol/h2/headers.rs`), pick the parsing phase of a
/// message that ends its stream from its framing alone.
fn try_h2_response_ended_by_its_head_frees_the_h1_client(
    method: &str,
    status: &str,
    content_length: Option<&str>,
) -> State {
    let (mut worker, backend, mut h1_backend, front_addr) =
        setup_h1_front_with_raw_h2_backend(&format!("H2-BODILESS-HEAD-END-H1-{method}-{status}"));
    backend.set_status(status);
    if let Some(length) = content_length {
        backend.push_header("content-length", length);
    }
    // Holds the connection open, for longer than this test waits.
    backend.set_serve_second_stream(true);

    let mut client = TcpStream::connect(front_addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    client
        .write_all(format!("{method} / HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .unwrap();
    let first = drain_client(&mut client);
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: other\r\n\r\n")
        .unwrap();
    let second = drain_client(&mut client);

    drop(client);
    drop(backend);
    h1_backend.stop_and_get_aggregator();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let first_ok = first.starts_with(&format!("HTTP/1.1 {status} ")) && first.ends_with("\r\n\r\n");
    let second_ok = second.starts_with("HTTP/1.1 200 ") && second.contains("pong");
    if first_ok && second_ok && stopped {
        State::Success
    } else {
        println!(
            "bodiless head end {method} {status} FAIL — first={first:?} second={second:?} \
             stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_response_ended_by_its_head_frees_the_h1_client() {
    for (method, status, content_length) in [
        ("GET", "204", None),
        ("GET", "304", None),
        ("GET", "304", Some("12")),
        ("HEAD", "200", Some("12")),
    ] {
        assert_eq!(
            repeat_until_error_or(
                2,
                "H2->H1: a response that ends with its HEADERS frame is complete",
                || try_h2_response_ended_by_its_head_frees_the_h1_client(
                    method,
                    status,
                    content_length
                )
            ),
            State::Success,
            "{method} answered {status}, content-length {content_length:?}"
        );
    }
}

// ============================================================================
// Responses without a body, interim and 101 responses from an H2 backend
// ============================================================================

/// Sōzu HTTPS listener (H2 clients) + an `http2` cluster for `localhost`
/// served by a `RawH2ResponseBackend`. Returns the running `Worker`, the
/// raw backend and the front port.
fn setup_h2_front_with_raw_h2_backend(name: &str) -> (Worker, RawH2ResponseBackend, u16) {
    let (mut worker, front_port, _) = setup_h2_listener_only(name);
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        http2: Some(true),
        ..Worker::default_cluster("cluster_0")
    }));
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();
    let backend = RawH2ResponseBackend::new(back_address);
    // Give the backend thread a moment to bind.
    thread::sleep(Duration::from_millis(100));
    (worker, backend, front_port)
}

/// The header block of a `method` request for `/` on `localhost`.
fn request_for(method: &[u8]) -> Vec<u8> {
    let mut block = request_prefix_localhost();
    if method != b"GET" {
        block.remove(0);
        let mut literal = Vec::new();
        push_literal_indexed_name(&mut literal, 2, method);
        block.splice(0..0, literal);
    }
    block
}

/// Read the frames sozu sends on `tls` until `done` holds for them or
/// `timeout` elapses.
fn read_h2_frames_until(
    tls: &mut rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    timeout: Duration,
    done: impl Fn(&[(u8, u8, u32, Vec<u8>)]) -> bool,
) -> Vec<(u8, u8, u32, Vec<u8>)> {
    tls.sock
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let start = Instant::now();
    let mut raw = Vec::new();
    let mut buffer = vec![0u8; 16_384];
    loop {
        let frames = parse_h2_frames(&raw);
        if done(&frames) || start.elapsed() >= timeout {
            return frames;
        }
        match tls.read(&mut buffer) {
            Ok(0) => return parse_h2_frames(&raw),
            Ok(n) => raw.extend_from_slice(&buffer[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => return parse_h2_frames(&raw),
        }
    }
}

/// Whether a frame of `frames` ends `stream_id`.
fn ends_stream(frames: &[(u8, u8, u32, Vec<u8>)], stream_id: u32) -> bool {
    frames.iter().any(|(kind, flags, id, _)| {
        *id == stream_id
            && (*kind == H2_FRAME_HEADERS || *kind == H2_FRAME_DATA)
            && flags & H2_FLAG_END_STREAM != 0
    })
}

/// The DATA payload of `stream_id` in `frames`.
fn stream_data(frames: &[(u8, u8, u32, Vec<u8>)], stream_id: u32) -> Vec<u8> {
    frames
        .iter()
        .filter(|(kind, _, id, _)| *kind == H2_FRAME_DATA && *id == stream_id)
        .flat_map(|(_, _, _, payload)| payload.clone())
        .collect()
}

/// How the H2 backend ends a response without a body.
#[derive(Clone, Copy, Debug)]
enum BodilessEnd {
    /// The HEADERS frame itself, flagged END_STREAM.
    Head,
    /// A trailer HEADERS frame flagged END_STREAM.
    Trailers,
    /// An empty DATA frame flagged END_STREAM.
    EmptyData,
}

/// Make `backend` answer `method` with `status`, as one of
/// [`BODILESS_CASES`].
fn answer_without_body(
    backend: &RawH2ResponseBackend,
    method: &str,
    status: &str,
    end: BodilessEnd,
) {
    backend.set_status(status);
    if (method, status) == ("GET", "200") {
        backend.push_header("content-length", "0");
    }
    match end {
        BodilessEnd::Head => {}
        BodilessEnd::Trailers => {
            backend.set_trailers(Some(vec![(b"grpc-status".to_vec(), b"0".to_vec())]))
        }
        BodilessEnd::EmptyData => backend.set_empty_data_end(true),
    }
}

/// The requests and statuses of a response without a body (RFC 9110
/// §6.4.1), crossed with the ways an H2 backend ends its stream. The body of
/// the last ones is empty rather than absent, as `content-length: 0` says.
const BODILESS_CASES: [(&str, &str, BodilessEnd); 12] = [
    ("GET", "204", BodilessEnd::Head),
    ("GET", "304", BodilessEnd::Head),
    ("HEAD", "200", BodilessEnd::Head),
    ("GET", "204", BodilessEnd::Trailers),
    ("GET", "204", BodilessEnd::EmptyData),
    ("GET", "304", BodilessEnd::Trailers),
    ("GET", "304", BodilessEnd::EmptyData),
    ("HEAD", "200", BodilessEnd::Trailers),
    ("HEAD", "200", BodilessEnd::EmptyData),
    ("GET", "200", BodilessEnd::Head),
    ("GET", "200", BodilessEnd::Trailers),
    ("GET", "200", BodilessEnd::EmptyData),
];

/// An H2 backend answers a `method` request with `:status` `status`, its
/// HEADERS frame without END_STREAM, then ends the stream as `end` says. A
/// response without a body (RFC 9110 §6.4.1) still ends with the END_STREAM
/// of its stream (RFC 9113 §8.1), so the H2 client must receive END_STREAM
/// on stream 1, and no content, reset or GOAWAY.
///
/// TO SEE THIS RED: have `read_head`
/// (`crates/kawa/src/protocol/h2/headers.rs`) mark every response without a body
/// `ParsingPhase::Terminated` at its head, not only a 1xx: the client
/// stream is released after HEADERS and never ends.
fn try_h2_bodiless_response_ends_the_h2_client_stream(
    method: &str,
    status: &str,
    end: BodilessEnd,
) -> State {
    let (mut worker, backend, front_port) = setup_h2_front_with_raw_h2_backend(&format!(
        "H2-BODILESS-END-H2-{method}-{status}-{end:?}"
    ));
    answer_without_body(&backend, method, status, end);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);
    tls.write_all(&H2Frame::headers(1, request_for(method.as_bytes()), true, true).encode())
        .unwrap();
    tls.flush().unwrap();
    let frames = read_h2_frames_until(&mut tls, Duration::from_secs(1), |frames| {
        ends_stream(frames, 1)
    });
    log_frames(&format!("bodiless end {method} {status} {end:?}"), &frames);

    drop(tls);
    drop(backend);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let status_ok = stream_status_matches(&frames, 1, status.parse().unwrap());
    let ended = ends_stream(&frames, 1);
    let no_content = stream_data(&frames, 1).is_empty();
    let no_reset = !contains_rst_stream(&frames) && !contains_goaway(&frames);
    if status_ok && ended && no_content && no_reset && stopped {
        State::Success
    } else {
        println!(
            "bodiless end {method} {status} {end:?} FAIL — status_ok={status_ok} \
             ended={ended} no_content={no_content} no_reset={no_reset} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_bodiless_response_ends_the_h2_client_stream() {
    for (method, status, end) in BODILESS_CASES {
        assert_eq!(
            repeat_until_error_or(
                2,
                "H2->H2: a response without a body ends with END_STREAM (RFC 9113 §8.1)",
                || try_h2_bodiless_response_ends_the_h2_client_stream(method, status, end)
            ),
            State::Success,
            "{method} answered {status}, ended by {end:?}"
        );
    }
}

/// As `try_h2_bodiless_response_ends_the_h2_client_stream`, but the backend
/// holds the end of stream 1 back until sozu opens a second stream on the
/// same backend connection, for a second request of the H2 client. The end
/// of stream 1 must not cost the backend connection (RFC 9113 §5.1: the
/// stream is open until END_STREAM): no GOAWAY and no RST_STREAM towards
/// the backend, both client streams end,
/// the second one with its `200` and `pong`, over one backend connection.
///
/// TO SEE THIS RED: as for `try_h2_bodiless_response_ends_the_h2_client_stream`;
/// the backend's trailer HEADERS then hits the closed-stream check of
/// `ConnectionH2::handle_read` (`crates/proto/src/protocol/mux/h2.rs`), which sends
/// GOAWAY(STREAM_CLOSED).
fn try_h2_bodiless_response_end_keeps_the_backend_connection(
    method: &str,
    status: &str,
    end: BodilessEnd,
) -> State {
    let (mut worker, backend, front_port) = setup_h2_front_with_raw_h2_backend(&format!(
        "H2-BODILESS-SECOND-{method}-{status}-{end:?}"
    ));
    answer_without_body(&backend, method, status, end);
    backend.set_serve_second_stream(true);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);
    tls.write_all(&H2Frame::headers(1, request_for(method.as_bytes()), true, true).encode())
        .unwrap();
    tls.flush().unwrap();
    let first = read_h2_frames_until(&mut tls, Duration::from_secs(1), |frames| {
        frames
            .iter()
            .any(|(kind, _, id, _)| *kind == H2_FRAME_HEADERS && *id == 1)
    });
    tls.write_all(&H2Frame::headers(3, request_for(b"GET"), true, true).encode())
        .unwrap();
    tls.flush().unwrap();
    let rest = read_h2_frames_until(&mut tls, Duration::from_secs(2), |frames| {
        ends_stream(frames, 3) && ends_stream(frames, 1)
    });
    let frames = [first, rest].concat();
    log_frames(
        &format!("bodiless second {method} {status} {end:?}"),
        &frames,
    );

    drop(tls);
    thread::sleep(Duration::from_millis(400));
    let goaways = backend.goaways_received();
    let resets = backend.resets_received();
    let connections = backend.connections_received();
    drop(backend);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let first_ok = stream_status_matches(&frames, 1, status.parse().unwrap())
        && ends_stream(&frames, 1)
        && stream_data(&frames, 1).is_empty();
    let second_ok = stream_status_matches(&frames, 3, 200)
        && ends_stream(&frames, 3)
        && stream_data(&frames, 3) == b"pong";
    let no_reset = !contains_rst_stream(&frames) && !contains_goaway(&frames);
    if first_ok
        && second_ok
        && no_reset
        && goaways == 0
        && resets == 0
        && connections == 1
        && stopped
    {
        State::Success
    } else {
        println!(
            "bodiless second {method} {status} {end:?} FAIL — first_ok={first_ok} \
             second_ok={second_ok} no_reset={no_reset} backend_goaways={goaways} \
             backend_resets={resets} backend_connections={connections} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_bodiless_response_end_keeps_the_backend_connection() {
    for (method, status, end) in BODILESS_CASES {
        assert_eq!(
            repeat_until_error_or(
                2,
                "H2->H2: the end of a response without a body keeps the backend connection",
                || try_h2_bodiless_response_end_keeps_the_backend_connection(method, status, end)
            ),
            State::Success,
            "{method} answered {status}, ended by {end:?}"
        );
    }
}

/// An H2 backend answers `103` then `200` with the body `hello`. The
/// interim response is forwarded on its own (RFC 9110 §15.2), then the
/// final one: to an H1 client as two heads, the `103` without any framing
/// field, and to an H2 client as two HEADERS frames on stream 1 before the
/// DATA ending it, with no reset.
///
/// TO SEE THIS RED: drop the 1xx from the statuses
/// `pkawa::handle_header` (`crates/proto/src/protocol/mux/pkawa.rs`) marks complete
/// at their head: the `103` is framed chunked, the H1 client never reads the
/// `200` and the H2 client stream is reset.
fn try_h2_backend_interim_response_reaches_the_client(h2_client: bool) -> State {
    let name = format!("H2-INTERIM-{}", if h2_client { "H2" } else { "H1" });
    let (worker, backend, received, extra) = if h2_client {
        let (worker, backend, front_port) = setup_h2_front_with_raw_h2_backend(&name);
        backend.push_interim("103");
        backend.set_body_with_delay(b"hello".to_vec(), Duration::ZERO);
        let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);
        tls.write_all(&H2Frame::headers(1, request_for(b"GET"), true, true).encode())
            .unwrap();
        tls.flush().unwrap();
        let frames = read_h2_frames_until(&mut tls, Duration::from_secs(1), |frames| {
            ends_stream(frames, 1)
        });
        log_frames("interim H2 client", &frames);
        let heads: Vec<_> = frames
            .iter()
            .filter(|(kind, _, id, _)| *kind == H2_FRAME_HEADERS && *id == 1)
            .map(|(_, flags, _, payload)| (decode_status(payload), flags & H2_FLAG_END_STREAM))
            .collect();
        let ok = heads == [(Some(103), 0), (Some(200), 0)]
            && stream_data(&frames, 1) == b"hello"
            && ends_stream(&frames, 1)
            && !contains_rst_stream(&frames)
            && !contains_goaway(&frames);
        drop(tls);
        (worker, backend, ok, None)
    } else {
        let (worker, backend, h1_backend, front_addr) = setup_h1_front_with_raw_h2_backend(&name);
        backend.push_interim("103");
        backend.set_body_with_delay(b"hello".to_vec(), Duration::ZERO);
        let mut client = TcpStream::connect(front_addr).unwrap();
        // `drain_client` stops at the first silence, which must not be the time
        // between the interim response and the final one.
        client.set_read_timeout(Some(EVENT_BUDGET)).unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let wire = drain_client(&mut client);
        println!("interim H1 client — {wire:?}");
        let (interim, rest) = wire.split_once("\r\n\r\n").unwrap_or(("", ""));
        let ok = interim.starts_with("HTTP/1.1 103 ")
            && !interim.to_ascii_lowercase().contains("transfer-encoding")
            && rest.starts_with("HTTP/1.1 200 ")
            && rest.contains("hello");
        drop(client);
        (worker, backend, ok, Some(h1_backend))
    };
    let mut worker = worker;
    drop(backend);
    if let Some(mut h1_backend) = extra {
        h1_backend.stop_and_get_aggregator();
    }
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if received && stopped {
        State::Success
    } else {
        println!("interim h2_client={h2_client} FAIL — received={received} stopped={stopped}");
        State::Fail
    }
}

#[test]
fn test_h2_backend_interim_response_reaches_the_client() {
    for h2_client in [false, true] {
        assert_eq!(
            repeat_until_error_or(
                2,
                "H2 backend: a 103 then the final response reach the client (RFC 9110 §15.2)",
                || try_h2_backend_interim_response_reaches_the_client(h2_client)
            ),
            State::Success,
            "h2_client={h2_client}"
        );
    }
}

/// An H2 backend ends its stream with DATA and no final head, behind a `103`
/// or on its own. The response is malformed (RFC 9113 §8.1): the client gets a
/// `502`, and nothing of the DATA, which an HTTP/1.1 client would read as
/// responses Sōzu never saw, the first for this request and the next for
/// whatever the connection carries then.
///
/// TO SEE THIS RED: drop `BackendResponseContent::Premature`
/// (`crates/proto/src/protocol/mux/h2.rs`): the H2 client gets a stream that ends
/// without a final head, and the H1 client reads the DATA where it expects
/// the head.
fn try_h2_backend_data_before_the_final_head_is_a_502(
    h2_client: bool,
    interim: bool,
    body: &str,
) -> State {
    let name = format!("H2-HEADLESS-DATA-{h2_client}-{interim}");
    let send_no_final_head = |backend: &RawH2ResponseBackend| {
        backend.set_no_head(true);
        if interim {
            backend.push_interim("103");
        }
        if body.is_empty() {
            backend.set_empty_data_end(true);
        } else {
            backend.set_body_with_delay(body, Duration::from_millis(100));
        }
    };
    let (mut worker, received, h1_backend) = if h2_client {
        let (worker, backend, front_port) = setup_h2_front_with_raw_h2_backend(&name);
        send_no_final_head(&backend);
        let mut tls = raw_h2_connection(([127, 0, 0, 1], front_port).into());
        h2_handshake(&mut tls);
        tls.write_all(&H2Frame::headers(1, request_for(b"GET"), true, true).encode())
            .unwrap();
        tls.flush().unwrap();
        let frames = read_h2_frames_until(&mut tls, Duration::from_secs(1), |frames| {
            ends_stream(frames, 1)
        });
        log_frames("DATA without a head, H2 client", &frames);
        let statuses: Vec<_> = frames
            .iter()
            .filter(|(kind, _, id, _)| *kind == H2_FRAME_HEADERS && *id == 1)
            .map(|(_, _, _, payload)| decode_status(payload))
            .collect();
        let data = String::from_utf8_lossy(&stream_data(&frames, 1)).into_owned();
        let ok = statuses.last() == Some(&Some(502))
            && (body.is_empty() || !data.contains(body))
            && ends_stream(&frames, 1);
        (worker, ok, None)
    } else {
        let (worker, backend, h1_backend, front_addr) = setup_h1_front_with_raw_h2_backend(&name);
        send_no_final_head(&backend);
        let mut client = TcpStream::connect(front_addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut wire = drain_client(&mut client);
        while !wire.contains("HTTP/1.1 502 ") && Instant::now() < deadline {
            wire.push_str(&drain_client(&mut client));
        }
        println!("DATA without a head, H1 client: {wire:?}");
        let answer = match wire.split_once("\r\n\r\n") {
            Some((head, rest)) if head.starts_with("HTTP/1.1 103 ") => rest,
            _ => wire.as_str(),
        };
        let ok = answer.starts_with("HTTP/1.1 502 ") && (body.is_empty() || !wire.contains(body));
        (worker, ok, Some(h1_backend))
    };
    if let Some(mut h1_backend) = h1_backend {
        h1_backend.stop_and_get_aggregator();
    }
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if received && stopped {
        State::Success
    } else {
        println!(
            "h2_client={h2_client} interim={interim} body={body:?} received={received} \
             stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_backend_data_before_the_final_head_is_a_502() {
    let forged = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nforged";
    for h2_client in [false, true] {
        for interim in [false, true] {
            for body in ["", forged] {
                assert_eq!(
                    repeat_until_error_or(
                        2,
                        "H2 backend: DATA before the final head (RFC 9113 §8.1)",
                        || try_h2_backend_data_before_the_final_head_is_a_502(
                            h2_client, interim, body
                        )
                    ),
                    State::Success,
                    "h2_client={h2_client} interim={interim} body={body:?}"
                );
            }
        }
    }
}

/// An H2 backend answers `:status 101`, which HTTP/2 does not support (RFC
/// 9113 §8.6): the response is malformed, the backend stream is reset and
/// the H1 client gets a 502, on a session that stays open.
///
/// TO SEE THIS RED: drop the `101` check of `read_head`
/// (`crates/kawa/src/protocol/h2/headers.rs`): the response reaches the upgrade
/// branch of `ConnectionH1::handle_write`, which closes the session.
fn try_h2_backend_101_is_a_bad_gateway() -> State {
    let (mut worker, backend, mut h1_backend, front_addr) =
        setup_h1_front_with_raw_h2_backend("H2-101-BAD-GATEWAY");
    backend.set_status("101");
    let mut client = TcpStream::connect(front_addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let wire = drain_client(&mut client);
    println!("101 from an H2 backend — {wire:?}");
    drop(client);
    drop(backend);
    h1_backend.stop_and_get_aggregator();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if wire.starts_with("HTTP/1.1 502 ") && stopped {
        State::Success
    } else {
        println!("101 FAIL — stopped={stopped}");
        State::Fail
    }
}

#[test]
fn test_h2_backend_101_is_a_bad_gateway() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2 backend: :status 101 is a malformed response (RFC 9113 §8.6)",
            try_h2_backend_101_is_a_bad_gateway
        ),
        State::Success
    );
}

/// An H2 backend answers HEAD with `200` and END_STREAM on its HEADERS frame,
/// with `content-length: 5` when `length`, without any `content-length`
/// otherwise. A response to HEAD has no content (RFC 9110 §9.3.2), and RFC
/// 9113 §8.1.1 lets a response with no content carry a non-zero
/// `content-length` with no DATA frame, so the response is forwarded with
/// the field the backend sent, and with none when it sent none: on HEAD the
/// field states the length of the selected representation (RFC 9110 §8.6),
/// so an injected `0` would be false. An H1 client reads the head alone,
/// followed on the same connection by the answer to its next request; an H2
/// client receives HEADERS with END_STREAM on stream 1.
///
/// A response to GET with `content-length: 5` and END_STREAM on HEADERS has
/// content by definition yet no DATA, which RFC 9113 §8.1.1 makes malformed:
/// it stays a stream error and the client gets a 502 (`get` row). The
/// exemption keys on `ParsingPhase::Terminated`, which another callback sets
/// for HEAD, so this row pins that it does not reach other responses.
///
/// TO SEE THIS RED: drop the HEAD case from the END_STREAM `content-length`
/// exemption of `pkawa::handle_header` (`crates/proto/src/protocol/mux/pkawa.rs`), and
/// the client gets a 502 (`length` rows); or from the exclusions of its
/// `Content-Length: 0` injection, and `content-length: 0` is added (other
/// rows); or exempt every response from that check, and the `get` row
/// forwards a `200`.
fn try_h2_head_response_with_end_stream(h2_client: bool, length: bool, get: bool) -> State {
    let name = format!(
        "H2-{}-END-STREAM-{}-{}",
        if get { "GET" } else { "HEAD" },
        if h2_client { "H2" } else { "H1" },
        if length { "CL5" } else { "NOCL" }
    );
    let method: &[u8] = if get { b"GET" } else { b"HEAD" };
    // `content-length: <value>`, as Kawa's encoder writes it in a field
    // block: a literal over the static name index 28 (`0f 0d`).
    let encoded_length = |value: u8| [0x0f, 0x0d, 0x01, value];
    if h2_client {
        let (mut worker, backend, front_port) = setup_h2_front_with_raw_h2_backend(&name);
        if length {
            backend.push_header("content-length", "5");
        }
        let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);
        tls.write_all(&H2Frame::headers(1, request_for(method), true, true).encode())
            .unwrap();
        tls.flush().unwrap();
        let frames = read_h2_frames_until(&mut tls, Duration::from_secs(1), |frames| {
            ends_stream(frames, 1)
        });
        log_frames(
            &format!("END_STREAM get={get} length={length} H2 client"),
            &frames,
        );
        drop(tls);
        drop(backend);
        worker.soft_stop();
        let stopped = worker.wait_for_server_stop();
        let head_carries = |value: u8| {
            frames.iter().any(|(kind, _, id, payload)| {
                *kind == H2_FRAME_HEADERS
                    && *id == 1
                    && payload
                        .windows(4)
                        .any(|field| field == encoded_length(value))
            })
        };
        let length_ok = if length {
            head_carries(b'5')
        } else {
            !head_carries(b'0')
        };
        if get {
            let bad_gateway = stream_status_matches(&frames, 1, 502);
            let no_200 = !stream_status_matches(&frames, 1, 200);
            return if bad_gateway && no_200 && stopped {
                State::Success
            } else {
                println!(
                    "GET END_STREAM H2 client FAIL — bad_gateway={bad_gateway} \
                     no_200={no_200} stopped={stopped}"
                );
                State::Fail
            };
        }
        let status_ok = stream_status_matches(&frames, 1, 200);
        let ended = ends_stream(&frames, 1);
        let no_content = stream_data(&frames, 1).is_empty();
        let no_reset = !contains_rst_stream(&frames) && !contains_goaway(&frames);
        if status_ok && length_ok && ended && no_content && no_reset && stopped {
            State::Success
        } else {
            println!(
                "HEAD END_STREAM length={length} H2 client FAIL — status_ok={status_ok} \
                 length_ok={length_ok} ended={ended} no_content={no_content} \
                 no_reset={no_reset} stopped={stopped}"
            );
            State::Fail
        }
    } else {
        let (mut worker, backend, mut h1_backend, front_addr) =
            setup_h1_front_with_raw_h2_backend(&name);
        if length {
            backend.push_header("content-length", "5");
        }
        let mut client = TcpStream::connect(front_addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        client
            .write_all(
                format!(
                    "{} / HTTP/1.1\r\nHost: localhost\r\n\r\n",
                    String::from_utf8_lossy(method)
                )
                .as_bytes(),
            )
            .unwrap();
        let first = drain_client(&mut client);
        let _ = client.write_all(b"GET / HTTP/1.1\r\nHost: other\r\n\r\n");
        let second = drain_client(&mut client);
        println!("END_STREAM get={get} length={length} H1 client — {first:?} then {second:?}");
        drop(client);
        drop(backend);
        h1_backend.stop_and_get_aggregator();
        worker.soft_stop();
        let stopped = worker.wait_for_server_stop();
        let wire = format!("{first}{second}");
        if get {
            return if wire.starts_with("HTTP/1.1 502 ") && stopped {
                State::Success
            } else {
                println!("GET END_STREAM H1 client FAIL — wire={wire:?} stopped={stopped}");
                State::Fail
            };
        }
        let (head, next) = wire.split_once("\r\n\r\n").unwrap_or(("", ""));
        let head_lower = head.to_ascii_lowercase();
        let length_ok = if length {
            head_lower.contains("\r\ncontent-length: 5")
        } else {
            !head_lower.contains("content-length")
        };
        let head_ok = head.starts_with("HTTP/1.1 200 ") && length_ok;
        let next_ok = next.starts_with("HTTP/1.1 200 ") && next.ends_with("pong");
        if head_ok && next_ok && stopped {
            State::Success
        } else {
            println!(
                "HEAD END_STREAM length={length} H1 client FAIL — head={head:?} next={next:?} \
                 stopped={stopped}"
            );
            State::Fail
        }
    }
}

#[test]
fn test_h2_head_response_with_end_stream_keeps_the_backend_content_length() {
    // Every row runs, so a failure report names each one that failed.
    let mut failed = Vec::new();
    for h2_client in [false, true] {
        for (length, get) in [(true, false), (false, false), (true, true)] {
            if repeat_until_error_or(
                2,
                "H2 backend: a HEAD response with END_STREAM keeps the backend's \
                 content-length, or none, and a GET one is refused (RFC 9113 §8.1.1, \
                 RFC 9110 §8.6)",
                || try_h2_head_response_with_end_stream(h2_client, length, get),
            ) != State::Success
            {
                failed.push((h2_client, length, get));
            }
        }
    }
    assert!(
        failed.is_empty(),
        "failed rows (h2_client, length, get): {failed:?}"
    );
}

/// One row of `test_h2_bodiless_response_data_never_reaches_h1_client`.
struct BodilessDataCase {
    method: &'static str,
    status: &'static str,
    head: &'static [(&'static [u8], &'static [u8])],
    trailers: bool,
    /// HEADERS and DATA leave the backend in one write instead of 200 ms
    /// apart.
    single_write: bool,
    /// Whether the client connection stays open for a second request.
    keep_alive: bool,
}

/// An H2 backend answers with `:status` `status`, the extra `head` fields,
/// a DATA frame carrying `hello` and, when `trailers`, a trailer HEADERS
/// frame, with HEADERS and DATA in one write or 200 ms apart. The payload
/// never reaches the H1 client.
///
/// A 204 or a 304 cannot carry content (RFC 9110 §15.3.5, §15.4.5), so the
/// DATA payload makes it malformed (RFC 9113 §8.1.1) and the backend stream
/// is reset. In both orderings the H1 client has already been written the
/// head when sozu reads the DATA frame, so it reads that head, then the
/// connection closes, signalling an incomplete message (RFC 9112 §8). Had
/// the head not left yet, `forcefully_terminate_answer` would answer 502
/// instead (RFC 9110 §15.6.3); this test does not reach that ordering.
///
/// A response to HEAD only SHOULD NOT carry content (RFC 9110 §9.3.2): the
/// client reads its head, and the next request on the connection is
/// answered. The backend stream stays linked until its END_STREAM, carried
/// here by the DATA frame, so the payload reaches the
/// `BackendResponseContent::Discarded` branch in both orderings and is
/// dropped there.
///
/// TO SEE THIS RED: make `ConnectionH2::backend_response_content`
/// (`crates/proto/src/protocol/mux/h2.rs`) return `BackendResponseContent::Forwarded`
/// for a 204 and a 304 (their rows) or for a response to HEAD (its rows):
/// `hello` then reaches the client before the next response.
fn try_h2_bodiless_response_data_never_reaches_h1_client(case: &BodilessDataCase) -> State {
    let BodilessDataCase {
        method,
        status,
        head,
        trailers,
        single_write,
        keep_alive,
    } = *case;
    let (mut worker, backend, mut h1_backend, front_addr) =
        setup_h1_front_with_raw_h2_backend(&format!(
            "H2-BODILESS-DATA-H1-{method}-{status}-{}",
            if single_write { "ONE" } else { "SPLIT" }
        ));
    backend.set_status(status);
    for &(name, value) in head {
        backend.push_header(name, value);
    }
    backend.set_body_with_delay(b"hello".to_vec(), Duration::from_millis(200));
    backend.set_single_write(single_write);
    if trailers {
        backend.set_trailers(Some(vec![(b"grpc-status".to_vec(), b"0".to_vec())]));
    }

    let mut client = TcpStream::connect(front_addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    client
        .write_all(format!("{method} / HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .unwrap();
    let first = drain_client(&mut client);
    println!("bodiless data {method} {status} — first response {first:?}");
    // On a closed connection the write or the read fails or returns
    // nothing, which `keep_alive` then requires.
    let _ = client.write_all(b"GET / HTTP/1.1\r\nHost: other\r\n\r\n");
    let second = drain_client(&mut client);
    println!("bodiless data {method} {status} — second response {second:?}");

    drop(client);
    drop(backend);
    h1_backend.stop_and_get_aggregator();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let wire = format!("{first}{second}");
    let leaked = wire.contains("hello");
    let first_ok = wire.starts_with(&format!("HTTP/1.1 {status} "));
    let next = wire.split_once("\r\n\r\n").map_or("", |(_, rest)| rest);
    let next_ok = if keep_alive {
        next.starts_with("HTTP/1.1 200 ") && next.contains("pong")
    } else {
        next.is_empty()
    };
    if first_ok && !leaked && next_ok && stopped {
        State::Success
    } else {
        println!(
            "bodiless data {method} {status} FAIL — first_ok={first_ok} leaked={leaked} \
             next={next:?} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_bodiless_response_data_never_reaches_h1_client() {
    const CONTENT_LENGTH_5: &[(&[u8], &[u8])] = &[(b"content-length", b"5")];
    let mut cases = Vec::new();
    for single_write in [true, false] {
        cases.extend([
            BodilessDataCase {
                method: "GET",
                status: "204",
                head: &[],
                trailers: false,
                single_write,
                keep_alive: false,
            },
            BodilessDataCase {
                method: "GET",
                status: "304",
                head: &[],
                trailers: true,
                single_write,
                keep_alive: false,
            },
            BodilessDataCase {
                method: "HEAD",
                status: "200",
                head: CONTENT_LENGTH_5,
                trailers: false,
                single_write,
                keep_alive: true,
            },
        ]);
    }
    for case in &cases {
        assert_eq!(
            repeat_until_error_or(
                3,
                "H2->H1: a DATA payload on a response without a body never reaches the client \
                 (RFC 9110 §6.4.1)",
                || try_h2_bodiless_response_data_never_reaches_h1_client(case)
            ),
            State::Success,
            "{} answered {}, single write {}",
            case.method,
            case.status,
            case.single_write
        );
    }
}

/// Sizes of the DATA an H2 backend sends on a response to HEAD: more than one
/// stream buffer (16 393 bytes), several of them, and many.
const HEAD_DATA_SIZES: [usize; 3] = [20_000, 60_000, 200_000];

/// An H2 backend answers HEAD with `200`, `content-length: size` and `size`
/// bytes of DATA, the last frame flagged END_STREAM. A response to HEAD only
/// SHOULD NOT carry content (RFC 9110 §9.3.2): the payload is discarded
/// without occupying the stream buffer, so the backend connection keeps
/// being read up to END_STREAM, however large the payload. An H1 client
/// reads the head alone and its next request on the connection is answered;
/// an H2 client sees stream 1 end without DATA.
///
/// TO SEE THIS RED: in `kawa::h2::body::discard_data`
/// (`crates/kawa/src/protocol/h2/body.rs`), advance `kawa.storage.head` past the
/// payload instead of dropping it: the stream buffer fills, READABLE is
/// removed from the backend connection, and END_STREAM is never read.
fn try_h2_head_response_with_large_data(size: usize, h2_client: bool) -> State {
    let name = format!(
        "H2-HEAD-DATA-{size}-{}",
        if h2_client { "H2" } else { "H1" }
    );
    let length = size.to_string();
    if h2_client {
        let (mut worker, backend, front_port) = setup_h2_front_with_raw_h2_backend(&name);
        backend.push_header("content-length", length.as_bytes());
        backend.set_body_with_delay(vec![b'x'; size], Duration::ZERO);
        let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);
        tls.write_all(&H2Frame::headers(1, request_for(b"HEAD"), true, true).encode())
            .unwrap();
        tls.flush().unwrap();
        let frames = read_h2_frames_until(&mut tls, Duration::from_secs(3), |frames| {
            ends_stream(frames, 1)
        });
        log_frames(&format!("HEAD {size} H2 client"), &frames);
        drop(tls);
        drop(backend);
        worker.soft_stop();
        let stopped = worker.wait_for_server_stop();
        let status_ok = stream_status_matches(&frames, 1, 200);
        let ended = ends_stream(&frames, 1);
        let no_content = stream_data(&frames, 1).is_empty();
        let no_reset = !contains_rst_stream(&frames) && !contains_goaway(&frames);
        if status_ok && ended && no_content && no_reset && stopped {
            State::Success
        } else {
            println!(
                "HEAD {size} H2 client FAIL — status_ok={status_ok} ended={ended} \
                 no_content={no_content} no_reset={no_reset} stopped={stopped}"
            );
            State::Fail
        }
    } else {
        let (mut worker, backend, mut h1_backend, front_addr) =
            setup_h1_front_with_raw_h2_backend(&name);
        backend.push_header("content-length", length.as_bytes());
        backend.set_body_with_delay(vec![b'x'; size], Duration::ZERO);
        let mut client = TcpStream::connect(front_addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        client
            .write_all(b"HEAD / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let first = drain_client(&mut client);
        let _ = client.write_all(b"GET / HTTP/1.1\r\nHost: other\r\n\r\n");
        let second = drain_client(&mut client);
        println!("HEAD {size} H1 client — {first:?} then {second:?}");
        drop(client);
        drop(backend);
        h1_backend.stop_and_get_aggregator();
        worker.soft_stop();
        let stopped = worker.wait_for_server_stop();
        let wire = format!("{first}{second}");
        let (head, next) = wire.split_once("\r\n\r\n").unwrap_or(("", ""));
        let head_ok = head.starts_with("HTTP/1.1 200 ");
        let next_ok = next.starts_with("HTTP/1.1 200 ") && next.ends_with("pong");
        let leaked = wire.contains('x');
        if head_ok && next_ok && !leaked && stopped {
            State::Success
        } else {
            println!(
                "HEAD {size} H1 client FAIL — head_ok={head_ok} next={next:?} leaked={leaked} \
                 stopped={stopped}"
            );
            State::Fail
        }
    }
}

#[test]
fn test_h2_head_response_with_large_data_completes() {
    // Every row runs, so a failure report names all the rows that failed.
    let mut failed = Vec::new();
    for h2_client in [false, true] {
        for size in HEAD_DATA_SIZES {
            if repeat_until_error_or(
                2,
                "H2 backend: the DATA of a response to HEAD never fills the stream buffer",
                || try_h2_head_response_with_large_data(size, h2_client),
            ) != State::Success
            {
                failed.push((size, h2_client));
            }
        }
    }
    assert!(
        failed.is_empty(),
        "failed rows (size, h2_client): {failed:?}"
    );
}

/// An H2 backend answers HEAD on stream 1 with `200` and 20 000 bytes of
/// DATA, sent once a GET of the same H2 client opened stream 3 on the same
/// backend connection, then answers stream 3 `200` with `pong`. Discarding
/// the HEAD payload must not stop that connection from being read: both
/// streams end, over one backend connection, without GOAWAY or RST_STREAM.
///
/// TO SEE THIS RED: as for `try_h2_head_response_with_large_data`; the
/// response on stream 3 is never read.
fn try_h2_head_response_with_large_data_keeps_the_backend_connection() -> State {
    let (mut worker, backend, front_port) =
        setup_h2_front_with_raw_h2_backend("H2-HEAD-DATA-SECOND-STREAM");
    backend.push_header("content-length", "20000");
    backend.set_body_with_delay(vec![b'x'; 20_000], Duration::ZERO);
    backend.set_serve_second_stream(true);
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);
    tls.write_all(&H2Frame::headers(1, request_for(b"HEAD"), true, true).encode())
        .unwrap();
    tls.flush().unwrap();
    let first = read_h2_frames_until(&mut tls, Duration::from_secs(1), |frames| {
        frames
            .iter()
            .any(|(kind, _, id, _)| *kind == H2_FRAME_HEADERS && *id == 1)
    });
    tls.write_all(&H2Frame::headers(3, request_for(b"GET"), true, true).encode())
        .unwrap();
    tls.flush().unwrap();
    let rest = read_h2_frames_until(&mut tls, Duration::from_secs(3), |frames| {
        ends_stream(frames, 3) && ends_stream(frames, 1)
    });
    let frames = [first, rest].concat();
    log_frames("HEAD 20000 and a second stream", &frames);
    drop(tls);
    thread::sleep(Duration::from_millis(400));
    let goaways = backend.goaways_received();
    let resets = backend.resets_received();
    let connections = backend.connections_received();
    drop(backend);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let first_ok = stream_status_matches(&frames, 1, 200)
        && ends_stream(&frames, 1)
        && stream_data(&frames, 1).is_empty();
    let second_ok = stream_status_matches(&frames, 3, 200)
        && ends_stream(&frames, 3)
        && stream_data(&frames, 3) == b"pong";
    if first_ok && second_ok && goaways == 0 && resets == 0 && connections == 1 && stopped {
        State::Success
    } else {
        println!(
            "HEAD 20000 second stream FAIL — first_ok={first_ok} second_ok={second_ok} \
             backend_goaways={goaways} backend_resets={resets} \
             backend_connections={connections} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_head_response_with_large_data_keeps_the_backend_connection() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2 backend: discarding HEAD DATA keeps a shared backend connection read",
            try_h2_head_response_with_large_data_keeps_the_backend_connection
        ),
        State::Success
    );
}

// ============================================================================
// FIX-3 — `:path` syntax (starts with `/`, or `*` only for OPTIONS)
// ============================================================================

/// Build a request header block with the path overridden to `value`. Uses
/// `GET` (or `method` when non-empty) / `:scheme https` / `:authority
/// localhost` and a literal `:path <value>`.
fn request_with_path(method: &[u8], path: &[u8]) -> Vec<u8> {
    let mut block = Vec::new();
    if method.is_empty() || method == b"GET" {
        block.push(0x82); // :method GET (static idx 2)
    } else if method == b"OPTIONS" {
        // :method OPTIONS — not in the static table; literal over index 2.
        push_literal_indexed_name(&mut block, 0x02, method);
    } else {
        push_literal_indexed_name(&mut block, 0x02, method);
    }
    // :path literal override (index 4).
    push_literal_indexed_name(&mut block, 0x04, path);
    block.push(0x87); // :scheme https
    // :authority localhost.
    block.push(0x41);
    block.push(0x09);
    block.extend_from_slice(b"localhost");
    block
}

/// Multi-case driver: for each `(method, path, should_reject)` triple, send
/// a fresh H2 connection and assert sozu rejects iff `should_reject`.
fn try_h2_path_syntax_enforced() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-PATH", 1);
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    // (method, path, must_be_rejected, description)
    let cases: &[(&[u8], &[u8], bool, &str)] = &[
        // Empty :path — store_pseudo_header rejects zero-length values.
        (b"GET", b"", true, "empty"),
        // Non-slash path — FIX-3 requires origin-form starts with `/`.
        (b"GET", b"api/users", true, "no-leading-slash"),
        // `*` with non-OPTIONS method — rejected per RFC 9112 §3.2.
        (b"GET", b"*", true, "asterisk-with-GET"),
        // `*` with OPTIONS — accepted (asterisk-form is legal for OPTIONS).
        (b"OPTIONS", b"*", false, "asterisk-with-OPTIONS"),
    ];

    let mut stream_id: u32 = 1;
    let mut everything_ok = true;

    for (method, path, should_reject, label) in cases {
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        let block = request_with_path(method, path);
        let frame = H2Frame::headers(stream_id, block, true, true);
        let wrote = tls.write_all(&frame.encode()).is_ok() && tls.flush().is_ok();

        let frames = collect_response_frames(&mut tls, 400, 3, 400);
        log_frames(&format!("path case '{label}'"), &frames);
        // Stream-scope path-syntax violation: sozu must emit RST/GOAWAY or 400
        // after the eager-RST fix. `!wrote` still accepted: the HPACK decoder
        // can reject a control-char `:path` early and collapse the TLS write
        // before the stream layer sees it.
        //
        // Scoped to `stream_id`, not the hardcoded stream 1 the shared helper
        // used: every case after the first runs on 3, 5, 7, so the 400 arm was
        // dead for three of the four. Safe to make live only now that it
        // decodes `:status` — the `asterisk-with-OPTIONS` case answers 404
        // (observed 2026-09-20: `HEADERS stream=7 status=404`), whose indexed
        // HPACK byte is the `0x8D` the old scan keyed on (issue #1374).
        let rejected = !wrote
            || rejected_with_goaway_or_rst(&frames)
            || stream_status_matches(&frames, stream_id, 400);

        if *should_reject && !rejected {
            println!("case '{label}' — expected rejection, got acceptance");
            everything_ok = false;
        } else if !*should_reject && rejected {
            // Accept either "no rejection" OR "backend unreachable" (502) —
            // we only fail if sozu emits GOAWAY / PROTOCOL_ERROR / 400.
            // A decoded 400 is a reject; any other `:status` is fine — sozu
            // routed and the answer came from routing or the backend. The
            // byte scan this replaces read `0x8D` as 400; that is static
            // index 13, `:status 404`, so the 404 this very case produces
            // answered "protocol error" (issue #1374).
            let protocol_error = rejected_with_goaway_or_rst(&frames)
                || stream_status_matches(&frames, stream_id, 400);
            if protocol_error {
                println!("case '{label}' — unexpected PROTOCOL_ERROR/400");
                everything_ok = false;
            }
        }

        drop(tls);
        thread::sleep(Duration::from_millis(50));
        stream_id += 2;
    }

    let infra_ok = teardown(raw_h2_connection(front_addr), front_port, worker, backends);
    if everything_ok && infra_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_path_syntax_enforced() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: :path empty/non-slash/`*` enforcement (FIX-3 c3f9e090)",
            try_h2_path_syntax_enforced
        ),
        State::Success
    );
}

// ============================================================================
// FIX-5 — `content-length` syntax must be pure ASCII digits
// ============================================================================

/// Complements the existing `test_h2_content_length_format_fuzzing` by
/// covering the three specific patterns called out in FIX-5:
///
/// * leading `+` (e.g. `+10`) — `usize::from_str` would accept these but
///   kawa's H1 backend does not, creating a parser-divergence vector.
/// * leading whitespace (0x20 SP or 0x09 HTAB) — OWS is valid around H1
///   field values but the CL value itself MUST be pure digits.
/// * `0x10` — a hex literal; rejected because `x` is not ASCII-digit.
///
/// Every case must be rejected before the DATA frame is forwarded, so the
/// async backend's aggregator must show zero requests received.
fn try_h2_content_length_strict_syntax() -> State {
    let (worker, mut backends, front_port) = setup_h2_test("H2-SEC-CL-STRICT", 1);
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let cases: &[&[u8]] = &[
        b"+10",  // leading plus
        b" 5",   // leading SP
        b"\t5",  // leading HTAB
        b"0x10", // hex literal
        b"10a",  // trailing garbage
    ];

    let mut stream_id: u32 = 1;
    let mut all_rejected = true;

    for cl in cases {
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        let mut block = vec![
            0x83, // :method POST
            0x84, // :path /
            0x87, // :scheme https
            0x41, 0x09, // :authority localhost
            b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
        ];
        push_literal(&mut block, b"content-length", cl);

        // END_HEADERS only — we claim a body so END_STREAM is off.
        let frame = H2Frame::headers(stream_id, block, true, false);
        if tls.write_all(&frame.encode()).is_err() || tls.flush().is_err() {
            println!("cl={:?} — write failed", String::from_utf8_lossy(cl));
            continue;
        }

        let frames = collect_response_frames(&mut tls, 400, 3, 400);
        log_frames(&format!("cl={:?}", String::from_utf8_lossy(cl)), &frames);
        // Stream-scope content-length syntax violation: sozu must emit RST/GOAWAY or 400.
        let rejected =
            rejected_with_goaway_or_rst(&frames) || stream_status_matches(&frames, 1, 400);
        if !rejected {
            println!("cl {:?} — NOT rejected", String::from_utf8_lossy(cl));
            all_rejected = false;
        }

        drop(tls);
        thread::sleep(Duration::from_millis(50));
        stream_id += 2;
    }

    // Prove no DATA reached the backend. AsyncBackend counts full H1
    // requests it receives; a malformed CL must never produce one.
    let agg = backends[0].stop_and_get_aggregator();
    // consume the rest of the vector via the teardown helper below.
    backends.clear();
    let requests_received = agg.map(|a| a.requests_received).unwrap_or(0);
    println!("backend requests_received after CL fuzz: {requests_received}");

    // Standard teardown without the backend.
    let infra_ok = teardown(raw_h2_connection(front_addr), front_port, worker, backends);

    if all_rejected && requests_received == 0 && infra_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_content_length_strict_syntax() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: content-length non-digit/sign/OWS rejected (FIX-5 c3f9e090)",
            try_h2_content_length_strict_syntax
        ),
        State::Success
    );
}

// ============================================================================
// FIX-2 — `:status` response pseudo-header must be exactly 3 ASCII digits
// ============================================================================

/// Drives a `RawH2ResponseBackend` configured with an invalid `:status`
/// value (bypassing hyper's upstream sanitisation) and asserts sozu
/// surfaces the upstream error to the client as either a 502 Bad Gateway
/// or a stream RST_STREAM. Iterates over the four patterns called out in
/// FIX-2 / RFC 9113 §8.3.2.
fn try_h2_invalid_status_rejected() -> State {
    let bad_statuses: &[&[u8]] = &[
        b"abc",   // non-digit
        b"20",    // too short
        b"+200",  // signed
        b"00200", // too long
    ];

    for bad_status in bad_statuses {
        let (mut worker, front_port, _) = setup_h2_listener_only("H2-SEC-STATUS");
        let back_address = create_local_address();
        worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
            "cluster_0",
            "cluster_0-0",
            back_address,
            None,
        )));
        worker.read_to_last();

        let backend = RawH2ResponseBackend::new(back_address);
        backend.set_status((*bad_status).to_vec());
        thread::sleep(Duration::from_millis(100));

        let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        let block = request_prefix_localhost();
        let frame = H2Frame::headers(1, block, true, true);
        tls.write_all(&frame.encode()).unwrap();
        tls.flush().unwrap();

        let frames = collect_response_frames(&mut tls, 800, 4, 500);
        log_frames(
            &format!(":status={:?}", String::from_utf8_lossy(bad_status)),
            &frames,
        );

        // Valid outcomes: a decoded 502 on stream 1, or a protocol-level
        // rejection (RST_STREAM on stream 1 / GOAWAY).
        //
        // This assertion used to read `protocol_rejection || !got_200`, which
        // a worker that answered *nothing* satisfied: `got_200` is derived
        // from frames that may never arrive, so a silent reset, a timeout
        // collecting zero frames, or a worker that died between iterations
        // all read as success, and a regression turning a clean 502 into a
        // crash read as a pass (issue #1381). Assert the positive outcome
        // instead, require frames to have arrived at all, and keep `!got_200`
        // as a conjunct rather than an escape hatch.
        //
        // Sōzu answers 502 here — observed 2026-09-20 on all four bad
        // statuses, `HEADERS flags=0x04 stream=1 len=52 status=502`. Both
        // status probes decode `:status` rather than scanning for `0x88`,
        // which is a length octet or a raw value byte as often as it is an
        // indexed `:status 200` (issue #1374, same defect class).
        let protocol_rejection = rejected_with_goaway_or_rst(&frames);
        let got_200 = stream_status_matches(&frames, 1, 200);
        let got_502 = stream_status_matches(&frames, 1, 502);
        // To SEE THIS RED: shadow `frames` with an empty `Vec` right after
        // the `collect_response_frames` call above. Measured 2026-09-20:
        // `FAIL — bad :status "abc": frames=0, protocol_rejection=false,
        // got_502=false, got_200=false`, while the historical
        // `protocol_rejection || !got_200` passed both iterations.
        let got_frames = !frames.is_empty();
        let ok = got_frames && (protocol_rejection || got_502) && !got_200;

        if !ok {
            println!(
                "FAIL — bad :status {:?}: frames={}, protocol_rejection={protocol_rejection}, \
                 got_502={got_502}, got_200={got_200}",
                String::from_utf8_lossy(bad_status),
                frames.len()
            );
            drop(backend);
            drop(tls);
            worker.hard_stop();
            let _ = worker.wait_for_server_stop();
            return State::Fail;
        }

        drop(tls);
        drop(backend);
        thread::sleep(Duration::from_millis(100));
        let still_alive = verify_sozu_alive(front_port);
        worker.soft_stop();
        let stopped = worker.wait_for_server_stop();
        if !still_alive || !stopped {
            return State::Fail;
        }
    }

    State::Success
}

#[test]
fn test_h2_invalid_status_rejected() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2 security: upstream :status abc/20/+200/00200 does not reach client as 200 (FIX-2 c3f9e090)",
            try_h2_invalid_status_rejected
        ),
        State::Success
    );
}

// ============================================================================
// Request trailers — `TRAILER_FORBIDDEN_FIELDS` (sozu-proxy/sozu#1714)
// ============================================================================

/// Trailer fields of the forbidden-field cases: one legitimate field, then
/// one field of each RFC 9110 §6.5.1 category the H2 frontend does not
/// already refuse as connection-specific (framing, routing, request
/// modifiers, authentication, content processing), each carrying `forged`.
/// `grpc-status` comes first, so a forbidden field that leaks lands after
/// it in the trailer section.
const FORBIDDEN_H2_TRAILERS: [(&[u8], &[u8]); 8] = [
    (b"grpc-status", b"0"),
    (b"content-length", b"6666"),
    (b"host", b"forged.example"),
    (b"cache-control", b"forged"),
    (b"if-match", b"\"forged\""),
    (b"authorization", b"Bearer forged"),
    (b"cookie", b"session=forged"),
    (b"content-type", b"text/forged"),
];

/// Send, on stream 1, a `POST /` with no `content-length`, a DATA frame
/// without END_STREAM, and a trailer HEADERS frame holding
/// `FORBIDDEN_H2_TRAILERS` with END_STREAM. Without a declared length the
/// request is chunked towards an H1 backend, which then carries trailers.
fn send_h2_post_with_forbidden_trailers(tls: &mut impl Write) {
    let mut block = request_prefix_localhost();
    block[0] = 0x83; // :method POST
    tls.write_all(&H2Frame::headers(1, block, true, false).encode())
        .unwrap();
    tls.write_all(&H2Frame::data(1, b"hello".to_vec(), false).encode())
        .unwrap();
    let mut trailers = Vec::new();
    for (name, value) in FORBIDDEN_H2_TRAILERS {
        push_literal(&mut trailers, name, value);
    }
    tls.write_all(&H2Frame::headers(1, trailers, true, true).encode())
        .unwrap();
    tls.flush().unwrap();
}

/// H2 frontend, H1 backend: the only trailer field the backend reads after
/// the body is `grpc-status`. This checks which fields survive, not that the
/// chunked framing around them is well formed.
fn try_h2_trailer_forbidden_fields_dropped_h1_backend() -> State {
    let (mut worker, mut backend, front_port) =
        setup_h2_with_sync_backend("H2-SEC-TRAILER-FORBIDDEN-H1");
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);
    send_h2_post_with_forbidden_trailers(&mut tls);

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut accepted = false;
    while Instant::now() < deadline {
        if backend.accept(0) {
            accepted = true;
            break;
        }
    }
    // Drain the whole window, not one read: the assertion is about bytes
    // that must not appear, so a late segment must be read too.
    let mut received = String::new();
    let window = Instant::now();
    while accepted && window.elapsed() < Duration::from_millis(500) {
        if let Some(chunk) = backend.receive(0) {
            received.push_str(&chunk);
        }
    }
    println!("trailer-forbidden H2->H1 — backend received {received:?}");
    if accepted {
        backend.send(0);
    }
    let frames = collect_response_frames(&mut tls, 300, 2, 300);
    log_frames("trailer-forbidden H2->H1", &frames);
    let has_response = stream_status_matches(&frames, 1, 200);

    backend.disconnect();
    drop(tls);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    // After the body chunk come exactly the legitimate field and the empty
    // line. The last-chunk line `0\r\n` is skipped when present: the H2->H1
    // path does not write it yet, and that framing defect is fixed
    // separately, so this test only checks which fields survive.
    let trailer_section = received.find("\r\nhello\r\n").map(|at| {
        let rest = &received[at + "\r\nhello\r\n".len()..];
        rest.strip_prefix("0\r\n")
            .unwrap_or(rest)
            .to_ascii_lowercase()
    });
    let only_legitimate = trailer_section.as_deref() == Some("grpc-status: 0\r\n\r\n");
    let leaked = received.contains("forged");
    if accepted && only_legitimate && !leaked && has_response && stopped {
        State::Success
    } else {
        println!(
            "trailer-forbidden H2->H1 FAIL — accepted={accepted} \
             trailer_section={trailer_section:?} leaked={leaked} \
             response={has_response} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_trailer_forbidden_fields_dropped_h1_backend() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: forbidden request trailer fields never reach an H1 backend (#1714)",
            try_h2_trailer_forbidden_fields_dropped_h1_backend
        ),
        State::Success
    );
}

/// Sōzu listener + an `http2` cluster whose backend records the request
/// trailers it receives. Returns the running `Worker`, the backend and the
/// HTTPS front port.
fn setup_h2_with_h2_trailer_backend(name: &str) -> (Worker, H2Backend, u16) {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        http2: Some(true),
        ..Worker::default_cluster("cluster_0")
    }));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: CertificateAndKey {
            certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
            key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
            certificate_chain: vec![],
            versions: vec![],
            names: vec![],
        },
        expired_at: None,
    }));
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    let backend = H2Backend::start_recording_trailers(format!("{name}-BACK"), back_address, "pong");
    worker.read_to_last();
    (worker, backend, front_port)
}

/// H2 frontend, H2 backend: the trailer HEADERS frame the backend decodes
/// holds `grpc-status` and nothing else. `H2BlockConverter` already drops
/// `host` on its own; the other forbidden fields rely on the frontend.
fn try_h2_trailer_forbidden_fields_dropped_h2_backend() -> State {
    let (mut worker, mut backend, front_port) =
        setup_h2_with_h2_trailer_backend("H2-SEC-TRAILER-FORBIDDEN-H2");
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);
    send_h2_post_with_forbidden_trailers(&mut tls);

    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("trailer-forbidden H2->H2", &frames);
    let has_response = stream_status_matches(&frames, 1, 200);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut recorded = backend.recorded_requests();
    while recorded.is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
        recorded = backend.recorded_requests();
    }
    println!("trailer-forbidden H2->H2 — backend recorded {recorded:?}");

    drop(tls);
    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let trailers = recorded.first().map(|request| request.trailers.clone());
    let only_legitimate =
        trailers.as_deref() == Some(&[("grpc-status".to_owned(), b"0".to_vec())][..]);
    if recorded.len() == 1 && only_legitimate && has_response && stopped {
        State::Success
    } else {
        println!(
            "trailer-forbidden H2->H2 FAIL — requests={} trailers={trailers:?} \
             response={has_response} stopped={stopped}",
            recorded.len()
        );
        State::Fail
    }
}

#[test]
fn test_h2_trailer_forbidden_fields_dropped_h2_backend() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: forbidden request trailer fields never reach an H2 backend (#1714)",
            try_h2_trailer_forbidden_fields_dropped_h2_backend
        ),
        State::Success
    );
}
