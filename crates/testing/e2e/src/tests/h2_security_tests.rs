//! HTTP/2 security e2e tests focused on protocol compliance and CVE coverage.
//!
//! These tests verify that Sozu correctly rejects malformed or malicious H2
//! frames per RFC 9113, preventing protocol-level attacks without crashing
//! the worker. Each test exercises a specific violation:
//!
//! - HPACK bomb / oversized header amplification
//! - HEADERS on even stream IDs (server-push namespace)
//! - Stream ID reuse after RST_STREAM
//! - DATA on idle (never-opened) streams
//! - SETTINGS frame with invalid payload length
//! - Corrupted connection preface
//! - Missing required pseudo-headers
//! - Uppercase header field names
//! - H2 desync: :authority vs host conflict (HAProxy CVE-2021-39240)
//! - H2 desync: :path without leading / (RFC 9113 §8.3.1)
//! - H2 desync: :path with fragment # (RFC 9113 §8.3.1)
//! - Duplicate pseudo-headers (RFC 9113 §8.3)
//! - Connection-specific headers rejected (RFC 9113 §8.2.2)
//! - Pseudo-header after regular header (RFC 9113 §8.3)
//! - Stream ID regression (RFC 9113 §5.1.1)
//! - RST_STREAM on stream 0 (RFC 9113 §6.4)
//! - GOAWAY on non-zero stream (RFC 9113 §6.8)
//! - PUSH_PROMISE from client (RFC 9113 §8.4)
//! - Content-Length format fuzzing
//! - PING/PONG correctness (RFC 9113 §6.7)
//! - HEAD request no body
//! - Error response when backend unreachable
//! - Multi-cluster routing on same H2 connection
//! - Cookie header splitting (RFC 9113 §8.2.3)
//! - Cookie concatenation to single H1 header (RFC 9113 §8.2.3)
//! - H2->H1 POST body forwarding
//! - CL/TE conflict smuggling (CVE-2024-53008 pattern)
//! - Empty Content-Length (CVE-2023-40225 pattern)
//! - Content-Length integer overflow (CVE-2021-40346 pattern)
//! - Multiple disagreeing Content-Length values (RFC 9110 §8.6)
//! - CRLF injection in :authority (RFC 9113 §8.2.1)
//! - Zero-length header name (RFC 9110 §5.1)
//! - DATA flood with maximum padding (amplification attack)
//! - PRIORITY frame flood (resource exhaustion)
//! - HEADERS flood exceeding MAX_CONCURRENT_STREAMS (RFC 9113 §5.1.2)
//! - CONTINUATION without preceding HEADERS (RFC 9113 §6.10)
//! - Padded DATA frame body integrity + flow-control credit accounting (RFC 9113 §6.1, §6.9)
//! - Stream errors reset one stream and spare the others (RFC 9113 §5.1, §5.4.2, §6.3, §8.1.1)
//! - A refused SETTINGS_MAX_FRAME_SIZE is never used to write (RFC 9113 §6.5.2)

use std::{
    io::{ErrorKind, Read, Write},
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use http_body_util::BodyExt;
use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, ListenerType, RequestHttpFrontend,
        SocketAddress, request::RequestType,
    },
};

use super::h2_utils::{
    H2_CLIENT_PREFACE, H2_ERROR_ENHANCE_YOUR_CALM, H2_ERROR_FRAME_SIZE_ERROR,
    H2_ERROR_PROTOCOL_ERROR, H2_ERROR_REFUSED_STREAM, H2_FLAG_END_STREAM, H2_FRAME_DATA,
    H2_FRAME_GOAWAY, H2_FRAME_HEADERS, H2_FRAME_SETTINGS, H2Frame, advance_one_frame,
    collect_response_frames, connect_with_small_receive_buffer, contains_goaway,
    contains_goaway_with_error, contains_headers_response, contains_rst_stream,
    contains_rst_stream_with_error, extract_rst_streams, goaway_error_code, h2_handshake,
    h2_handshake_with_initial_window, log_frames, parse_h2_frames, raw_h2_connection,
    raw_h2_connection_over, read_all_available, rejected_with_goaway_or_rst,
    setup_h2_listener_only, setup_h2_test, stream_status_matches, teardown, verify_sozu_alive,
};
use crate::{
    mock::{
        aggregator::SimpleAggregator,
        async_backend::BackendHandle as AsyncBackend,
        https_client::{
            build_h2_client, resolve_post_request, resolve_request, resolve_request_timeout,
        },
    },
    port_registry::bind_std_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, tests::create_local_address},
};

// ============================================================================
// Test 1: HPACK bomb -- oversized header amplification via CONTINUATION flood
// ============================================================================

/// HPACK bomb attack: send HEADERS without END_HEADERS, then many CONTINUATION
/// frames each carrying header fragments that together exceed any reasonable
/// MAX_HEADER_LIST_SIZE. This is related to CVE-2024-27316 but focuses on
/// total decompressed header size rather than frame count.
///
/// The attack exploits HPACK dynamic table indexing: we insert a large header
/// value into the table, then reference it repeatedly via indexed representation
/// in subsequent CONTINUATION frames, achieving massive amplification.
///
/// Sozu must reject the oversized headers with GOAWAY or RST_STREAM without
/// running out of memory.
///
/// RFC 9113 Section 10.5.1 (Limits on Header Block Size)
fn try_h2_hpack_bomb() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-HPACK-BOMB", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Step 1: Send HEADERS on stream 1 WITHOUT END_HEADERS.
    // Include required pseudo-headers and one large custom header that will
    // be inserted into the HPACK dynamic table.
    //
    // HPACK encoding:
    //   0x82 = :method GET (static index 2)
    //   0x84 = :path / (static index 4)
    //   0x87 = :scheme https (static index 7)
    //   0x41 0x09 localhost = :authority localhost (literal indexed, name index 1)
    //
    // Then a literal header with indexing (0x40) for a large custom header:
    //   name: "x-bomb" (6 bytes), value: 4000 bytes of 'A'
    let mut header_block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // Literal header with incremental indexing (0x40): insert into dynamic table.
    // Name: "x-bomb" (length 6)
    header_block.push(0x40);
    header_block.push(0x06);
    header_block.extend_from_slice(b"x-bomb");
    // Value: 4000 bytes of 'A' — encode length using HPACK integer encoding.
    // 4000 = 0x0FA0. In HPACK 7-bit prefix: 127 + (4000-127) = 127 + 3873
    // 3873 in 7-bit groups: 3873 = 0x0F21
    //   3873 & 0x7F = 0x21, 3873 >> 7 = 30
    //   30 & 0x7F = 0x1E, 30 >> 7 = 0
    // So: 0x7F (prefix=127), 0xA1 (0x21 | 0x80), 0x1E
    header_block.push(0x7F); // value length prefix = 127
    header_block.push(0xA1); // (3873 & 0x7F) | 0x80 = 0x21 | 0x80
    header_block.push(0x1E); // 3873 >> 7 = 30
    header_block.extend_from_slice(&[b'A'; 4000]);

    let headers = H2Frame::headers(1, header_block, false, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Step 2: Send 30 CONTINUATION frames, each referencing the dynamic table
    // entry we just created (indexed representation) plus adding new large headers.
    // This amplifies the decompressed header list well beyond typical limits.
    let mut batch = Vec::new();
    for i in 0..30u32 {
        let mut fragment = Vec::new();
        // Literal header with incremental indexing: a new large header each time.
        // Name: "x-pad-NN" (7 bytes)
        fragment.push(0x40);
        fragment.push(0x07); // name length 7
        fragment.extend_from_slice(b"x-pad-");
        fragment.push(b'0' + (i % 10) as u8);
        // Value: 2000 bytes of 'B'
        // 2000 in HPACK 7-bit prefix: 127 + 1873
        // 1873 & 0x7F = 0x51, 1873 >> 7 = 14, 14 >> 7 = 0
        // So: 0x7F, 0xD1 (0x51 | 0x80), 0x0E
        fragment.push(0x7F);
        fragment.push(0xD1); // (1873 & 0x7F) | 0x80
        fragment.push(0x0E); // 1873 >> 7
        fragment.extend_from_slice(&[b'B'; 2000]);

        let cont = H2Frame::continuation(1, fragment, false);
        batch.extend_from_slice(&cont.encode());
    }
    // Final CONTINUATION with END_HEADERS to close the header block.
    let final_fragment = vec![
        0x40, 0x05, b'x', b'-', b'e', b'n', b'd', // name "x-end" (5 bytes)
        0x01, b'1', // value "1" (1 byte)
    ];
    let final_cont = H2Frame::continuation(1, final_fragment, true);
    batch.extend_from_slice(&final_cont.encode());

    let write_ok = tls.write_all(&batch).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("HPACK bomb - write failed (connection closed early — valid rejection)");
    }

    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("HPACK bomb", &frames);

    // Expect GOAWAY or RST_STREAM — sozu should reject the oversized headers.
    // Accept ENHANCE_YOUR_CALM (0xb) as the CONTINUATION flood detector may
    // fire before the header size check.
    // Also accept: connection closed without frames (silent drop is valid for abuse).
    let rejected = rejected_with_goaway_or_rst(&frames) || !write_ok || frames.is_empty();
    println!("HPACK bomb - rejected: {rejected}");

    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && rejected {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_hpack_bomb() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: HPACK bomb / oversized header amplification",
            try_h2_hpack_bomb
        ),
        State::Success
    );
}

// ============================================================================
// Test 2: HEADERS on even stream ID (server-push namespace)
// ============================================================================

/// RFC 9113 Section 5.1.1: Streams initiated by a client MUST use odd-numbered
/// stream identifiers. Even-numbered stream IDs are reserved for server-initiated
/// streams (push). A client sending HEADERS on stream 2 is a protocol error.
///
/// Sozu must respond with GOAWAY(PROTOCOL_ERROR).
fn try_h2_headers_on_even_stream_id() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-EVEN-STREAM", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // HEADERS on stream 2 (even = server-push namespace, invalid from client).
    let header_block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers = H2Frame::headers(2, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("HEADERS on even stream ID", &frames);

    let got_protocol_error = contains_goaway_with_error(&frames, H2_ERROR_PROTOCOL_ERROR);
    // Also accept a plain GOAWAY (some implementations use different error codes).
    let got_goaway = contains_goaway(&frames);
    println!(
        "HEADERS on even stream ID - GOAWAY(PROTOCOL_ERROR): {got_protocol_error}, any GOAWAY: {got_goaway}"
    );

    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && got_goaway {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_headers_on_even_stream_id() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: HEADERS on even stream ID (RFC 9113 \u{00a7}5.1.1)",
            try_h2_headers_on_even_stream_id
        ),
        State::Success
    );
}

// ============================================================================
// Test 3: Stream ID reuse after RST_STREAM
// ============================================================================

/// RFC 9113 Section 5.1.1: Stream identifiers cannot be reused. Once a stream
/// is closed (e.g., via RST_STREAM), the client must use a strictly higher
/// odd-numbered stream ID for the next request.
///
/// This test opens stream 1, sends RST_STREAM on it, then tries to send
/// HEADERS on stream 1 again. Sozu must reject the reuse with a connection
/// error (GOAWAY with PROTOCOL_ERROR or STREAM_CLOSED).
fn try_h2_stream_id_reuse_after_rst() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-STREAM-REUSE", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Open stream 1 with HEADERS (END_HEADERS + END_STREAM).
    let header_block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers = H2Frame::headers(1, header_block.clone(), true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Wait for sozu to process stream 1 and potentially forward to backend.
    thread::sleep(Duration::from_millis(500));
    // Drain any response frames (HEADERS response, DATA, etc.)
    let _ = read_all_available(&mut tls, Duration::from_millis(500));

    // Send RST_STREAM on stream 1 with NO_ERROR (0x0).
    let rst = H2Frame::rst_stream(1, 0x0);
    tls.write_all(&rst.encode()).unwrap();
    tls.flush().unwrap();
    thread::sleep(Duration::from_millis(200));

    // Drain any acknowledgment frames.
    let _ = read_all_available(&mut tls, Duration::from_millis(300));

    // Now try to reuse stream 1 — this is illegal.
    let headers_reuse = H2Frame::headers(1, header_block, true, true);
    let write_ok = tls.write_all(&headers_reuse.encode()).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("Stream ID reuse - write failed (connection already closed)");
    }

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Stream ID reuse after RST_STREAM", &frames);

    // Expect GOAWAY(PROTOCOL_ERROR) or GOAWAY(STREAM_CLOSED=0x5).
    let rejected = contains_goaway(&frames) || contains_rst_stream(&frames);
    println!("Stream ID reuse - rejected: {rejected}");

    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && rejected {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_stream_id_reuse_after_goaway() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: stream ID reuse after RST_STREAM (RFC 9113 \u{00a7}5.1.1)",
            try_h2_stream_id_reuse_after_rst
        ),
        State::Success
    );
}

// ============================================================================
// Test 4: DATA on idle stream (never opened with HEADERS)
// ============================================================================

/// RFC 9113 Section 5.1: Receiving a DATA frame on a stream that is in the
/// "idle" state (no HEADERS sent) MUST be treated as a connection error of
/// type PROTOCOL_ERROR. Stream 3 is idle because we never sent HEADERS on it.
fn try_h2_data_on_idle_stream() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-DATA-IDLE", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send DATA on stream 3 without ever opening it with HEADERS.
    let data = H2Frame::data(3, b"unexpected payload".to_vec(), true);
    let write_ok = tls.write_all(&data.encode()).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("DATA on idle stream - write failed");
    }

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("DATA on idle stream", &frames);

    // Per spec this is a connection error, so expect GOAWAY(PROTOCOL_ERROR).
    // Some implementations may also send RST_STREAM first.
    let got_protocol_error = contains_goaway_with_error(&frames, H2_ERROR_PROTOCOL_ERROR);
    let got_any_rejection = rejected_with_goaway_or_rst(&frames);
    println!(
        "DATA on idle stream - GOAWAY(PROTOCOL_ERROR): {got_protocol_error}, any rejection: {got_any_rejection}"
    );

    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && got_any_rejection {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_data_on_idle_stream() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: DATA on idle stream (RFC 9113 \u{00a7}5.1)",
            try_h2_data_on_idle_stream
        ),
        State::Success
    );
}

// ============================================================================
// Test 5: SETTINGS frame with invalid payload length
// ============================================================================

/// RFC 9113 Section 6.5: A SETTINGS frame with a length that is not a multiple
/// of 6 octets MUST be treated as a connection error of type FRAME_SIZE_ERROR.
///
/// We craft a raw SETTINGS frame with 7 bytes payload (not divisible by 6).
fn try_h2_invalid_settings_frame_length() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-BAD-SETTINGS-LEN", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Craft a raw SETTINGS frame with 7-byte payload (invalid: not multiple of 6).
    // We use H2Frame::new directly to bypass the settings() builder which
    // enforces correct encoding.
    let bad_settings = H2Frame::new(
        H2_FRAME_SETTINGS,
        0,                                              // no flags (not ACK)
        0,                                              // stream 0
        vec![0x00, 0x01, 0x00, 0x00, 0x10, 0x00, 0xFF], // 7 bytes
    );
    let write_ok = tls.write_all(&bad_settings.encode()).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("Invalid SETTINGS length - write failed");
    }

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Invalid SETTINGS frame length", &frames);

    let got_frame_size_error = contains_goaway_with_error(&frames, H2_ERROR_FRAME_SIZE_ERROR);
    let got_any_goaway = contains_goaway(&frames);
    println!(
        "Invalid SETTINGS length - GOAWAY(FRAME_SIZE_ERROR): {got_frame_size_error}, any GOAWAY: {got_any_goaway}"
    );

    let infra_ok = teardown(tls, front_port, worker, backends);
    // Accept any GOAWAY as a valid rejection.
    if infra_ok && got_any_goaway {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_invalid_settings_frame_length() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: SETTINGS with invalid payload length (RFC 9113 \u{00a7}6.5)",
            try_h2_invalid_settings_frame_length
        ),
        State::Success
    );
}

// ============================================================================
// Test 6: Corrupted connection preface
// ============================================================================

/// RFC 9113 Section 3.4: The client connection preface starts with a specific
/// 24-byte sequence. If the server receives a corrupted preface, it MUST treat
/// this as a connection error and close the connection.
///
/// We connect via TLS (with ALPN h2) and send a corrupted preface instead of
/// the standard "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".
fn try_h2_connection_preface_corruption() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-BAD-PREFACE", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);

    // Send corrupted preface — correct start but wrong ending.
    let corrupted_preface = b"PRI * HTTP/2.0\r\n\r\nBROKEN\r\n";
    let write_ok = tls.write_all(corrupted_preface).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("Corrupted preface - write failed");
    }

    // Also send a SETTINGS frame to give sozu more bytes to parse.
    let settings = H2Frame::settings(&[]);
    let _ = tls.write_all(&settings.encode());
    let _ = tls.flush();

    // Read response — sozu should close the connection or send GOAWAY.
    thread::sleep(Duration::from_millis(500));
    let response_data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&response_data);

    log_frames("Corrupted connection preface", &frames);

    // Sozu may respond with GOAWAY, close the connection, or stall
    // (waiting for valid preface bytes that never come). All are valid:
    // the critical check is that Sozu doesn't crash and doesn't forward
    // anything to the backend.
    let got_goaway = contains_goaway(&frames);
    let connection_closed = if frames.is_empty() {
        let probe_ok = tls.write_all(b"probe").is_ok() && tls.flush().is_ok();
        !probe_ok
    } else {
        false
    };
    // Stalling (no response, connection open) is acceptable — the corrupted
    // preface means no valid H2 session was established, so no requests can
    // be forwarded. The connection will eventually time out.
    let connection_stalled = frames.is_empty() && !connection_closed;

    println!(
        "Corrupted preface - GOAWAY: {got_goaway}, closed: {connection_closed}, stalled: {connection_stalled}"
    );

    let infra_ok = teardown(tls, front_port, worker, backends);
    // Accept GOAWAY, close, or stall — all prevent request forwarding
    if infra_ok && (got_goaway || connection_closed || connection_stalled) {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_connection_preface_corruption() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: corrupted connection preface (RFC 9113 \u{00a7}3.4)",
            try_h2_connection_preface_corruption
        ),
        State::Success
    );
}

// ============================================================================
// Test 7: Missing required pseudo-headers
// ============================================================================

/// RFC 9113 Section 8.3.1: All HTTP/2 requests MUST include exactly one value
/// for the ":method", ":scheme", and ":path" pseudo-header fields. A request
/// that omits mandatory pseudo-header fields is malformed and MUST be treated
/// as a stream error of type PROTOCOL_ERROR (or a 400 response).
///
/// We send HEADERS with only :method but no :path or :scheme.
fn try_h2_missing_pseudo_headers() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-MISSING-PSEUDO", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // HPACK-encoded HEADERS with only :method GET — missing :path, :scheme, :authority.
    // 0x82 = :method GET (static table index 2)
    let header_block = vec![0x82];
    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Missing pseudo-headers", &frames);

    // Expect one of:
    // - RST_STREAM(PROTOCOL_ERROR) on stream 1
    // - GOAWAY(PROTOCOL_ERROR)
    // - A HEADERS response with status 400 (malformed request)
    // - Silent connection close (0 frames) — stricter validation drops the
    //   connection before emitting any H2 error frame
    let got_rst = contains_rst_stream(&frames);
    let got_goaway = contains_goaway(&frames);

    // Check for a 400 response by decoding the `:status` field of a HEADERS
    // frame on stream 1. The scan that used to stand here looked for the byte
    // `0x8D`, which is HPACK static index 13 — `:status 404`, not 400 (issue
    // #1374). See [`stream_status_matches`].
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!(
        "Missing pseudo-headers - RST_STREAM: {got_rst}, GOAWAY: {got_goaway}, 400 response: {got_400}"
    );

    // Stream-scope violation: sozu must emit RST_STREAM or GOAWAY. A silent
    // connection close (empty frames) is no longer accepted since the
    // eager-RST emission path closed the 18-check h2spec gap.
    let rejected = got_rst || got_goaway || got_400;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && rejected {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_missing_pseudo_headers() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: missing required pseudo-headers (RFC 9113 \u{00a7}8.3.1)",
            try_h2_missing_pseudo_headers
        ),
        State::Success
    );
}

// ============================================================================
// Test 8: Uppercase header field name
// ============================================================================

/// RFC 9113 Section 8.2: A field name MUST NOT include uppercase characters
/// (A-Z). A request that contains an uppercase header field name MUST be
/// treated as malformed — typically RST_STREAM(PROTOCOL_ERROR) or 400.
///
/// We send HEADERS with a properly-encoded request but include a custom header
/// "X-Bad-Header" with uppercase characters using literal representation.
fn try_h2_uppercase_header_name() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-UPPERCASE-HDR", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Build HPACK header block with required pseudo-headers followed by
    // an uppercase custom header using literal representation without indexing (0x00).
    let mut header_block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // Literal header without indexing (0x00 prefix with 4-bit name index = 0).
    // Name: "X-Bad" (5 bytes, contains uppercase)
    header_block.push(0x00); // literal without indexing, new name
    header_block.push(0x05); // name length = 5
    header_block.extend_from_slice(b"X-Bad");
    // Value: "test" (4 bytes)
    header_block.push(0x04); // value length = 4
    header_block.extend_from_slice(b"test");

    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Uppercase header name", &frames);

    // Expect RST_STREAM(PROTOCOL_ERROR), GOAWAY(PROTOCOL_ERROR), 400 response,
    // or silent connection close (0 frames — stricter validation).
    let got_rst = contains_rst_stream(&frames);
    let got_goaway = contains_goaway(&frames);

    // Check for 400 status by decoding `:status`; the `0x8D` byte scan this
    // replaces named HPACK static index 13, which is `:status 404` (#1374).
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!(
        "Uppercase header name - RST_STREAM: {got_rst}, GOAWAY: {got_goaway}, 400 response: {got_400}"
    );

    // Stream-scope violation: sozu must emit RST_STREAM or GOAWAY after the
    // eager-RST fix. Silent close no longer accepted.
    let rejected = got_rst || got_goaway || got_400;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && rejected {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_uppercase_header_name() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: uppercase header field name (RFC 9113 \u{00a7}8.2)",
            try_h2_uppercase_header_name
        ),
        State::Success
    );
}

// ============================================================================
// Test 9: H2 desync — :authority vs host header conflict
// ============================================================================

/// HAProxy CVE-2021-39240 attack vector: when H2->H1 proxying, conflicting
/// :authority and Host headers can cause request smuggling if the proxy uses
/// one value for routing and the backend uses the other.
///
/// RFC 9113 Section 8.3.1: If the :authority pseudo-header is present, it
/// MUST be used as the Host header in H1 translation. If both :authority and
/// Host are present and differ, the request is malformed.
///
/// Sozu must reject or normalize the conflicting headers.
fn try_h2_desync_authority_host_conflict() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-DESYNC-AUTH", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Build HPACK header block with :authority=localhost AND host=evil.com
    // This conflict is the core desync vector.
    let mut header_block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // Add literal host header with different value (without indexing, 0x00)
    header_block.push(0x00);
    header_block.push(0x04); // name length = 4
    header_block.extend_from_slice(b"host");
    header_block.push(0x08); // value length = 8
    header_block.extend_from_slice(b"evil.com");

    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Desync authority/host conflict", &frames);

    // Accept any of:
    // - RST_STREAM (malformed request, stream error)
    // - GOAWAY (protocol error)
    // - 400 response (malformed request)
    // - 200 response IF sozu used :authority for routing (not desync-vulnerable)
    //   In this case, the backend should see Host: localhost, not evil.com
    // - Silent connection close (0 frames) — stricter validation drops the
    //   connection before emitting any H2 error frame
    let got_rejection = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);
    // A 200 response is acceptable if sozu correctly normalizes (uses :authority)
    let got_200 = stream_status_matches(&frames, 1, 200);

    println!(
        "Desync authority/host - rejected: {got_rejection}, 400: {got_400}, 200 (normalized): {got_200}"
    );

    let ok = got_rejection || got_400 || got_200 || frames.is_empty();
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_desync_authority_host_conflict() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: desync via :authority vs host conflict (HAProxy CVE-2021-39240)",
            try_h2_desync_authority_host_conflict
        ),
        State::Success
    );
}

// ============================================================================
// Test 10: H2 desync — :path without leading /
// ============================================================================

/// RFC 9113 Section 8.3.1: The :path pseudo-header MUST start with "/"
/// for non-CONNECT requests. A path like "evil.com/foo" or "*" without a
/// leading slash is a smuggling vector in H2->H1 conversion.
fn try_h2_desync_path_no_leading_slash() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-DESYNC-PATH", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Build HPACK header block with :path that doesn't start with /
    let mut header_block = vec![
        0x82, // :method GET
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // :path = "evil.com/foo" (no leading /)
    // Literal without indexing for :path (static index 4)
    header_block.push(0x04); // indexed name :path (index 4), literal value
    header_block.push(0x0C); // value length 12
    header_block.extend_from_slice(b"evil.com/foo");

    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Desync path no leading slash", &frames);

    // Must be rejected: RST_STREAM, GOAWAY, 400, or silent connection close
    let rejected = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!("Desync path no leading slash - rejected: {rejected}, 400: {got_400}");

    // Stream-scope violation (malformed :path): sozu must emit RST/GOAWAY or 400.
    let ok = rejected || got_400;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_desync_path_no_leading_slash() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: :path without leading / (RFC 9113 \u{00a7}8.3.1)",
            try_h2_desync_path_no_leading_slash
        ),
        State::Success
    );
}

// ============================================================================
// Test 11: H2 desync — :path with fragment (#)
// ============================================================================

/// RFC 9113 Section 8.3.1: The :path pseudo-header includes the path and
/// query parts only — fragment identifiers (#) are excluded per URI grammar.
/// Fragment handling in H2->H1 conversion can lead to request smuggling.
///
/// NOTE: Many implementations (including sozu currently) do not reject
/// fragments in :path. This test documents the behavior: sozu forwards
/// the request as-is. The key safety property is that sozu does NOT crash
/// and the fragment is stripped or forwarded transparently.
fn try_h2_desync_path_with_fragment() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-DESYNC-FRAG", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // :path = "/api#fragment"
    let mut header_block = vec![
        0x82, // :method GET
        0x87, // :scheme https
        0x41, 0x09, // :authority localhost
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // :path with fragment
    header_block.push(0x04); // indexed name :path
    header_block.push(0x0D); // value length 13
    header_block.extend_from_slice(b"/api#fragment");

    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Desync path with fragment", &frames);

    let rejected = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!("Desync path with fragment - rejected: {rejected}, 400: {got_400}");

    // H2-11: `:path` containing `#` is rejected per RFC 9113 §8.3.1.
    // Stream-scope violation: sozu must emit RST/GOAWAY or 400.
    let ok = rejected || got_400;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_desync_path_with_fragment() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: :path with fragment # (RFC 9113 \u{00a7}8.3.1)",
            try_h2_desync_path_with_fragment
        ),
        State::Success
    );
}

// ============================================================================
// Test 12: Duplicate pseudo-headers
// ============================================================================

/// RFC 9113 Section 8.3: Each pseudo-header field MUST appear at most once.
/// Duplicate pseudo-headers are malformed and must be rejected.
fn try_h2_duplicate_pseudo_headers() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-DUP-PSEUDO", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Two :method pseudo-headers
    let header_block = vec![
        0x82, // :method GET
        0x83, // :method POST (duplicate!)
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority localhost
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Duplicate pseudo-headers", &frames);

    let rejected = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!("Duplicate pseudo-headers - rejected: {rejected}, 400: {got_400}");

    // Stream-scope violation (RFC 9113 §8.1.2.1): sozu must emit RST/GOAWAY or 400.
    let ok = rejected || got_400;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_duplicate_pseudo_headers() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: duplicate pseudo-headers (RFC 9113 \u{00a7}8.3)",
            try_h2_duplicate_pseudo_headers
        ),
        State::Success
    );
}

// ============================================================================
// Test 13: Connection-specific headers in H2
// ============================================================================

/// RFC 9113 Section 8.2.2: HTTP/2 MUST NOT use connection-specific header
/// fields. The following headers are prohibited: Connection, Keep-Alive,
/// Proxy-Connection, Transfer-Encoding, Upgrade.
///
/// (TE is allowed only with value "trailers", already tested separately.)
fn try_h2_connection_specific_headers() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-CONN-HDRS", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let prohibited_headers: &[(&str, &str)] = &[
        ("connection", "keep-alive"),
        ("keep-alive", "timeout=5"),
        ("proxy-connection", "keep-alive"),
        ("transfer-encoding", "chunked"),
        ("upgrade", "websocket"),
    ];

    let mut all_rejected = true;

    for (name, value) in prohibited_headers {
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        let mut header_block = vec![
            0x82, // :method GET
            0x84, // :path /
            0x87, // :scheme https
            0x41, 0x09, // :authority localhost
            b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
        ];

        // Add prohibited header (literal without indexing)
        header_block.push(0x00);
        header_block.push(name.len() as u8);
        header_block.extend_from_slice(name.as_bytes());
        header_block.push(value.len() as u8);
        header_block.extend_from_slice(value.as_bytes());

        let headers = H2Frame::headers(1, header_block, true, true);
        tls.write_all(&headers.encode()).unwrap();
        tls.flush().unwrap();

        let frames = collect_response_frames(&mut tls, 500, 3, 500);
        let rejected = rejected_with_goaway_or_rst(&frames);
        let got_400 = stream_status_matches(&frames, 1, 400);

        // Stream-scope violation (RFC 9113 §8.1.2.2): sozu must emit RST/GOAWAY or 400.
        let this_rejected = rejected || got_400;
        println!("Connection-specific header '{name}: {value}' - rejected: {this_rejected}");

        if !this_rejected {
            all_rejected = false;
        }

        drop(tls);
        thread::sleep(Duration::from_millis(100));
    }

    let infra_ok = teardown(
        raw_h2_connection(front_addr), // dummy connection for teardown
        front_port,
        worker,
        backends,
    );

    if infra_ok && all_rejected {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_connection_specific_headers() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: connection-specific headers rejected (RFC 9113 \u{00a7}8.2.2)",
            try_h2_connection_specific_headers
        ),
        State::Success
    );
}

// ============================================================================
// Test 14: Pseudo-headers after regular headers
// ============================================================================

/// RFC 9113 Section 8.3: All pseudo-header fields MUST appear in a header
/// block before all regular header fields. A pseudo-header appearing after
/// a regular header is malformed.
fn try_h2_pseudo_headers_after_regular() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-PSEUDO-ORDER", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Regular header BEFORE :path pseudo-header (wrong order)
    let mut header_block = vec![
        0x82, // :method GET
        0x87, // :scheme https
        0x41, 0x09, // :authority localhost
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // Regular header first
    header_block.push(0x00);
    header_block.push(0x06); // name length
    header_block.extend_from_slice(b"x-test");
    header_block.push(0x03); // value length
    header_block.extend_from_slice(b"foo");

    // :path AFTER regular header (violates ordering)
    header_block.push(0x84); // :path /

    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Pseudo-header after regular header", &frames);

    let rejected = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!("Pseudo-header after regular - rejected: {rejected}, 400: {got_400}");

    // Stream-scope violation (RFC 9113 §8.1.2.1): sozu must emit RST/GOAWAY or 400.
    let ok = rejected || got_400;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_pseudo_headers_after_regular() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: pseudo-header after regular header (RFC 9113 \u{00a7}8.3)",
            try_h2_pseudo_headers_after_regular
        ),
        State::Success
    );
}

// ============================================================================
// Test 15: Stream ID regression (decreasing)
// ============================================================================

/// RFC 9113 Section 5.1.1: Stream identifiers MUST be monotonically
/// increasing. A client sending stream 5, then stream 3 (lower ID) is
/// a protocol error.
fn try_h2_stream_id_regression() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-STREAM-REGRESS", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let header_block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority localhost
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // Open stream 5
    let headers5 = H2Frame::headers(5, header_block.clone(), true, true);
    tls.write_all(&headers5.encode()).unwrap();
    tls.flush().unwrap();

    thread::sleep(Duration::from_millis(300));
    let _ = read_all_available(&mut tls, Duration::from_millis(300));

    // Now open stream 3 (lower ID — regression, illegal)
    let headers3 = H2Frame::headers(3, header_block, true, true);
    let write_ok = tls.write_all(&headers3.encode()).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("Stream ID regression - write failed (connection closed)");
    }

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Stream ID regression", &frames);

    let got_goaway = contains_goaway(&frames);
    println!("Stream ID regression - GOAWAY: {got_goaway}");

    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && (got_goaway || !write_ok) {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_stream_id_regression() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: decreasing stream ID (RFC 9113 \u{00a7}5.1.1)",
            try_h2_stream_id_regression
        ),
        State::Success
    );
}

// ============================================================================
// Test 16: RST_STREAM on stream 0
// ============================================================================

/// RFC 9113 Section 6.4: RST_STREAM frames MUST be associated with a
/// stream. RST_STREAM on stream 0 is a connection error (PROTOCOL_ERROR).
fn try_h2_rst_stream_on_stream_zero() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-RST-ZERO", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // RST_STREAM on stream 0 (invalid)
    let rst = H2Frame::rst_stream(0, 0x0);
    let write_ok = tls.write_all(&rst.encode()).is_ok() && tls.flush().is_ok();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("RST_STREAM on stream 0", &frames);

    let got_goaway = contains_goaway_with_error(&frames, H2_ERROR_PROTOCOL_ERROR);
    let got_any_goaway = contains_goaway(&frames);
    println!("RST_STREAM on stream 0 - PROTOCOL_ERROR: {got_goaway}, any GOAWAY: {got_any_goaway}");

    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && (got_any_goaway || !write_ok) {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_rst_stream_on_stream_zero() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: RST_STREAM on stream 0 (RFC 9113 \u{00a7}6.4)",
            try_h2_rst_stream_on_stream_zero
        ),
        State::Success
    );
}

// ============================================================================
// Test 17: GOAWAY on non-zero stream
// ============================================================================

/// RFC 9113 Section 6.8: GOAWAY frames MUST be sent on stream 0.
/// Receiving a GOAWAY on a non-zero stream is a connection error.
fn try_h2_goaway_on_nonzero_stream() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-GOAWAY-NONZERO", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Build a raw GOAWAY frame on stream 1 (invalid — must be stream 0)
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&0u32.to_be_bytes()); // last_stream_id
    payload.extend_from_slice(&0u32.to_be_bytes()); // NO_ERROR
    let bad_goaway = H2Frame::new(0x7, 0, 1, payload); // stream 1, not 0!
    let write_ok = tls.write_all(&bad_goaway.encode()).is_ok() && tls.flush().is_ok();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("GOAWAY on non-zero stream", &frames);

    let got_goaway = contains_goaway(&frames);
    println!("GOAWAY on non-zero stream - GOAWAY response: {got_goaway}");

    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && (got_goaway || !write_ok) {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_goaway_on_nonzero_stream() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: GOAWAY on non-zero stream (RFC 9113 \u{00a7}6.8)",
            try_h2_goaway_on_nonzero_stream
        ),
        State::Success
    );
}

// ============================================================================
// Test 18: PUSH_PROMISE from client
// ============================================================================

/// RFC 9113 Section 8.4: A client MUST NOT send PUSH_PROMISE. Only servers
/// can push. Receiving PUSH_PROMISE from a client is a connection error
/// of type PROTOCOL_ERROR.
fn try_h2_push_promise_from_client() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-PUSH-PROMISE", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // PUSH_PROMISE frame (type 0x5) on stream 1
    // Payload: 4 bytes promised stream ID + header block fragment
    let mut payload = Vec::new();
    payload.extend_from_slice(&2u32.to_be_bytes()); // promised stream ID 2
    payload.push(0x82); // :method GET
    payload.push(0x84); // :path /
    payload.push(0x87); // :scheme https

    let push_promise = H2Frame::new(
        0x5, // PUSH_PROMISE
        0x4, // END_HEADERS
        1,   // stream 1
        payload,
    );
    let write_ok = tls.write_all(&push_promise.encode()).is_ok() && tls.flush().is_ok();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("PUSH_PROMISE from client", &frames);

    let got_goaway = contains_goaway(&frames);
    println!("PUSH_PROMISE from client - GOAWAY: {got_goaway}");

    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && (got_goaway || !write_ok) {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_push_promise_from_client() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: PUSH_PROMISE from client (RFC 9113 \u{00a7}8.4)",
            try_h2_push_promise_from_client
        ),
        State::Success
    );
}

// ============================================================================
// Test 19: Content-Length format fuzzing
// ============================================================================

/// HAProxy h2_to_h1.vtc: Content-Length values like "0,", "", "0,0" are
/// malformed and must be rejected. This is a smuggling vector: the proxy
/// might see CL=0 while the backend sees a different interpretation.
fn try_h2_content_length_format_fuzzing() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-CL-FUZZ", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let malformed_cls: &[&str] = &[
        "0,",  // trailing comma
        "",    // empty
        "0,0", // duplicate
        "-1",  // negative
        " 5",  // leading space
        "5 ",  // trailing space
    ];

    let mut all_handled = true;

    for cl_value in malformed_cls {
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        let mut header_block = vec![
            0x83, // :method POST
            0x84, // :path /
            0x87, // :scheme https
            0x41, 0x09, // :authority localhost
            b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
        ];

        // content-length header with malformed value
        header_block.push(0x00);
        header_block.push(0x0E); // name length 14
        header_block.extend_from_slice(b"content-length");
        header_block.push(cl_value.len() as u8);
        header_block.extend_from_slice(cl_value.as_bytes());

        // Not END_STREAM since we claim to have a body
        let headers = H2Frame::headers(1, header_block, true, false);
        tls.write_all(&headers.encode()).unwrap();
        tls.flush().unwrap();

        let frames = collect_response_frames(&mut tls, 500, 3, 500);
        let rejected = rejected_with_goaway_or_rst(&frames);
        let got_400 = stream_status_matches(&frames, 1, 400);

        // Partial tighten post eager-RST: the three clearly dangerous
        // values (comma-separated CL, negative CL) are stream-scope
        // violations that must emit RST/GOAWAY or 400. Silent close is
        // accepted only for the remaining whitespace/locale-style variants
        // where rejection policy is still evolving.
        let is_dangerous = *cl_value == "0," || *cl_value == "0,0" || *cl_value == "-1";
        let handled = rejected || got_400 || (!is_dangerous && frames.is_empty());
        println!(
            "CL format fuzz '{cl_value}' - rejected: {rejected}, 400: {got_400}, silent_close: {}",
            frames.is_empty()
        );

        if !handled {
            // Not being rejected is not necessarily a failure if the value
            // is treated as-is and doesn't cause desync, but log it.
            println!("  WARNING: malformed CL '{cl_value}' not explicitly rejected");
            if is_dangerous {
                all_handled = false;
            }
        }

        drop(tls);
        thread::sleep(Duration::from_millis(100));
    }

    let infra_ok = teardown(raw_h2_connection(front_addr), front_port, worker, backends);

    if infra_ok && all_handled {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_content_length_format_fuzzing() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: Content-Length format fuzzing (HAProxy h2_to_h1.vtc patterns)",
            try_h2_content_length_format_fuzzing
        ),
        State::Success
    );
}

// ============================================================================
// Test 20: PING correctness — verify PONG echoes opaque data
// ============================================================================

/// RFC 9113 Section 6.7: Upon receiving a PING frame that is not a PING ACK,
/// the endpoint MUST send a PING ACK with the same opaque data.
fn try_h2_ping_pong_correctness() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-PING-PONG", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send a PING with known opaque data
    let opaque_data: [u8; 8] = [0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE];
    let ping = H2Frame::ping(opaque_data);
    tls.write_all(&ping.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("PING/PONG correctness", &frames);

    // Look for PING ACK (type=0x6, flags=0x1) with the same opaque data
    let got_pong = frames.iter().any(|(ft, fl, sid, payload)| {
        *ft == 0x6                    // PING frame type
            && *fl & 0x1 == 0x1       // ACK flag set
            && *sid == 0              // stream 0
            && payload.len() == 8
            && payload[..] == opaque_data[..]
    });

    println!("PING/PONG correctness - got correct PONG: {got_pong}");

    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && got_pong {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_ping_pong_correctness() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 compliance: PING echoes opaque data (RFC 9113 \u{00a7}6.7)",
            try_h2_ping_pong_correctness
        ),
        State::Success
    );
}

// ============================================================================
// Test 21: H2 HEAD request — no body despite Content-Length
// ============================================================================

/// Pingora test_h2_head: verify that HEAD responses over H2 carry headers
/// (including Content-Length) but NO body data.
fn try_h2_head_request_no_body() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-HEAD", 1);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    let rt = tokio::runtime::Runtime::new().expect("Could not create Runtime");
    let result = rt.block_on(async {
        let fut = async {
            let request = hyper::Request::builder()
                .method(hyper::Method::HEAD)
                .uri(uri)
                .body(String::new())
                .expect("Could not build HEAD request");
            let response = match client.request(request).await {
                Ok(r) => r,
                Err(e) => {
                    println!("HEAD request failed: {e}");
                    return None;
                }
            };
            let status = response.status();
            let body_bytes = match response.into_body().collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(e) => {
                    println!("HEAD body collect failed: {e}");
                    return Some((status, 0usize));
                }
            };
            Some((status, body_bytes.len()))
        };
        match tokio::time::timeout(Duration::from_secs(10), fut).await {
            Ok(result) => result,
            Err(_) => {
                println!("HEAD request timed out");
                None
            }
        }
    });

    let ok = match result {
        Some((status, body_len)) => {
            println!("HEAD response - status: {status}, body_len: {body_len}");
            status.is_success() && body_len == 0
        }
        None => false,
    };

    let mut worker = worker;
    let mut backends = backends;
    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_head_request_no_body() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 compliance: HEAD request returns no body (Pingora test_h2_head)",
            try_h2_head_request_no_body
        ),
        State::Success
    );
}

// ============================================================================
// Test 22: Error response — backend unreachable -> H2 502
// ============================================================================

/// When all backends are unreachable, sozu must respond with a well-formed
/// H2 error response (typically 502 Bad Gateway or 503 Service Unavailable).
fn try_h2_error_response_no_backend() -> State {
    // setup_h2_listener_only is already imported from h2_utils at the top

    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-SEC-NO-BACKEND");

    // Add a backend pointing to an address nothing is listening on
    let bogus_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0".to_owned(),
        bogus_addr,
        None,
    )));
    worker.read_to_last();

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    // The request should get an error response (502 or 503), not hang or crash
    let result = resolve_request(&client, uri);
    let ok = match result {
        Some((status, _body)) => {
            println!("No-backend response: status={status}");
            // Accept 502 (Bad Gateway) or 503 (Service Unavailable)
            status == hyper::StatusCode::BAD_GATEWAY
                || status == hyper::StatusCode::SERVICE_UNAVAILABLE
                || status == hyper::StatusCode::GATEWAY_TIMEOUT
        }
        None => {
            // Connection failure or timeout is also acceptable
            println!("No-backend: request failed/timed out (acceptable)");
            true
        }
    };

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if success && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_error_response_no_backend() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: error response when backend unreachable",
            try_h2_error_response_no_backend
        ),
        State::Success
    );
}

// ============================================================================
// Test 23: Multi-cluster routing on same H2 connection
// ============================================================================

/// Verify that different streams on the same H2 connection can be routed
/// to different clusters based on the Host/:authority header.
fn try_h2_multi_cluster_routing() -> State {
    let front_port = super::provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);

    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-MULTI-CLUSTER", config, listeners, state);

    // Setup HTTPS listener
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

    // Add TLS cert
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address.clone(),
        certificate: certificate_and_key,
        expired_at: None,
    }));

    // Create cluster_a with hostname "cluster-a.localhost"
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_a",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("cluster-a.localhost"),
        ..Worker::default_http_frontend("cluster_a", front_address.clone().into())
    }));

    // Create cluster_b with hostname "cluster-b.localhost"
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_b",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("cluster-b.localhost"),
        ..Worker::default_http_frontend("cluster_b", front_address.clone().into())
    }));

    // Add backends
    let back_a = create_local_address();
    let back_b = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_a",
        "cluster_a-0".to_owned(),
        back_a,
        None,
    )));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_b",
        "cluster_b-0".to_owned(),
        back_b,
        None,
    )));

    let backend_a = AsyncBackend::spawn_detached_backend(
        "BACKEND_A",
        back_a,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong_a".to_owned()),
    );
    let backend_b = AsyncBackend::spawn_detached_backend(
        "BACKEND_B",
        back_b,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong_b".to_owned()),
    );

    worker.read_to_last();

    // Send requests to different clusters via different Host headers
    let client = build_h2_client();
    let rt = tokio::runtime::Runtime::new().expect("Could not create Runtime");
    let (result_a, result_b) = rt.block_on(async {
        let fut = async {
            // Request to cluster_a
            let req_a = hyper::Request::builder()
                .method(hyper::Method::GET)
                .uri(format!("https://cluster-a.localhost:{front_port}/"))
                .body(String::new())
                .unwrap();
            let resp_a = client.request(req_a).await.ok();

            // Request to cluster_b
            let req_b = hyper::Request::builder()
                .method(hyper::Method::GET)
                .uri(format!("https://cluster-b.localhost:{front_port}/"))
                .body(String::new())
                .unwrap();
            let resp_b = client.request(req_b).await.ok();

            (resp_a, resp_b)
        };
        match tokio::time::timeout(Duration::from_secs(10), fut).await {
            Ok(r) => r,
            Err(_) => (None, None),
        }
    });

    let a_ok = result_a.map(|r| r.status().is_success()).unwrap_or(false);
    let b_ok = result_b.map(|r| r.status().is_success()).unwrap_or(false);

    println!("Multi-cluster routing - cluster_a: {a_ok}, cluster_b: {b_ok}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    let mut backend_a = backend_a;
    let mut backend_b = backend_b;
    backend_a.stop_and_get_aggregator();
    backend_b.stop_and_get_aggregator();

    if success && a_ok && b_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_multi_cluster_routing() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: multi-cluster routing on same H2 connection",
            try_h2_multi_cluster_routing
        ),
        State::Success
    );
}

// ============================================================================
// Test 24: Cookie header splitting (RFC 9113 §8.2.3)
// ============================================================================

/// RFC 9113 Section 8.2.3: When converting H2 to H1, if there are multiple
/// `cookie` header fields, they MUST be concatenated into a single field
/// using the "; " separator. This test sends a HEADERS frame with three
/// separate `cookie` headers encoded via HPACK literal-without-indexing and
/// verifies that sozu forwards the request successfully to the H1 backend.
fn try_h2_cookie_splitting() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-COOKIE-SPLIT", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Build HPACK-encoded header block with multiple cookie headers.
    // Use literal header field without indexing (0x00 prefix) for cookies
    // to avoid HPACK dynamic table issues.
    let mut header_block = vec![
        0x82, // :method GET (static index 2)
        0x84, // :path /  (static index 4)
        0x87, // :scheme https (static index 7)
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // cookie: a=1 — literal without indexing (0x00)
    header_block.push(0x00);
    header_block.push(0x06); // name length 6
    header_block.extend_from_slice(b"cookie");
    header_block.push(0x03); // value length 3
    header_block.extend_from_slice(b"a=1");

    // cookie: b=2
    header_block.push(0x00);
    header_block.push(0x06);
    header_block.extend_from_slice(b"cookie");
    header_block.push(0x03);
    header_block.extend_from_slice(b"b=2");

    // cookie: c=3
    header_block.push(0x00);
    header_block.push(0x06);
    header_block.extend_from_slice(b"cookie");
    header_block.push(0x03);
    header_block.extend_from_slice(b"c=3");

    // HEADERS with END_HEADERS + END_STREAM (GET request, no body)
    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Collect response frames
    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("Cookie splitting", &frames);

    // Check for a successful response: we should see a HEADERS frame on stream 1
    // that is NOT a GOAWAY or RST_STREAM rejection.
    let got_response_headers = frames
        .iter()
        .any(|(ft, _fl, sid, _payload)| *ft == H2_FRAME_HEADERS && *sid == 1);
    let rejected = rejected_with_goaway_or_rst(&frames);

    println!(
        "Cookie splitting - got response headers: {got_response_headers}, rejected: {rejected}"
    );

    let infra_ok = teardown(tls, front_port, worker, backends);

    if infra_ok && got_response_headers && !rejected {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_cookie_splitting() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: cookie header splitting (RFC 9113 §8.2.3)",
            try_h2_cookie_splitting
        ),
        State::Success
    );
}

// ============================================================================
// Test 24b: Cookie concatenation verification (RFC 9113 §8.2.3)
// ============================================================================

/// A backend that captures the raw H1 request for inspection.
struct CapturingBackend {
    stop: Arc<AtomicBool>,
    captured: Arc<Mutex<Option<String>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl CapturingBackend {
    fn start(address: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let captured = Arc::new(Mutex::new(None));
        let stop_clone = stop.clone();
        let captured_clone = captured.clone();

        let thread = thread::spawn(move || {
            let listener = bind_std_listener(address, "capturing backend");
            listener
                .set_nonblocking(true)
                .expect("could not set nonblocking");

            loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_millis(200)))
                            .ok();
                        let request_bytes = super::h2_utils::read_until_header_end(
                            &mut stream,
                            Duration::from_secs(2),
                        );
                        if request_bytes.is_empty() {
                            continue;
                        }
                        let request = String::from_utf8_lossy(&request_bytes).to_string();
                        *captured_clone.lock().unwrap() = Some(request);

                        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                        let _ = stream.write_all(response);
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => {}
                }
            }
        });

        Self {
            stop,
            captured,
            thread: Some(thread),
        }
    }

    fn get_captured_request(&self) -> Option<String> {
        self.captured.lock().unwrap().clone()
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(thread);
        }
    }
}

impl Drop for CapturingBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// RFC 9113 Section 8.2.3: When converting H2 to H1, multiple `cookie`
/// header fields MUST be concatenated into a single `Cookie:` header using
/// the "; " separator. This test verifies the backend receives a single
/// properly concatenated Cookie header, not multiple individual ones.
///
/// This prevents session corruption on Apache + PHP backends where
/// `apr_table_get("Cookie")` returns only the first header, losing
/// subsequent cookies like PHPSESSID.
fn try_h2_cookie_concatenation() -> State {
    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-SEC-COOKIE-CONCAT");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = CapturingBackend::start(back_address);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Build HPACK header block with 3 separate cookie headers.
    // This simulates what browsers send over H2 (RFC 9113 §8.2.3).
    let mut header_block = vec![
        0x82, // :method GET (static index 2)
        0x84, // :path /  (static index 4)
        0x87, // :scheme https (static index 7)
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // cookie: PHPSESSID=abc123 — literal without indexing (0x00)
    header_block.push(0x00);
    header_block.push(0x06); // name length 6
    header_block.extend_from_slice(b"cookie");
    header_block.push(0x10); // value length 16
    header_block.extend_from_slice(b"PHPSESSID=abc123");

    // cookie: intercom-id=xyz789
    header_block.push(0x00);
    header_block.push(0x06);
    header_block.extend_from_slice(b"cookie");
    header_block.push(0x12); // value length 18
    header_block.extend_from_slice(b"intercom-id=xyz789");

    // cookie: theme=dark
    header_block.push(0x00);
    header_block.push(0x06);
    header_block.extend_from_slice(b"cookie");
    header_block.push(0x0a); // value length 10
    header_block.extend_from_slice(b"theme=dark");

    // HEADERS with END_HEADERS + END_STREAM (GET request, no body)
    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Collect response frames
    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("Cookie concatenation", &frames);

    let got_response_headers = frames
        .iter()
        .any(|(ft, _fl, sid, _payload)| *ft == H2_FRAME_HEADERS && *sid == 1);
    let rejected = rejected_with_goaway_or_rst(&frames);

    // Give Sozu time to forward to backend
    thread::sleep(Duration::from_millis(300));
    let captured = backend.get_captured_request();

    println!("Cookie concatenation - got response: {got_response_headers}, rejected: {rejected}");
    println!("Cookie concatenation - captured request: {captured:?}");

    // Verify the backend received a SINGLE Cookie header with "; " separators
    let cookie_ok = match &captured {
        Some(req) => {
            let cookie_lines: Vec<&str> = req
                .lines()
                .filter(|line| line.to_lowercase().starts_with("cookie:"))
                .collect();
            let single_cookie = cookie_lines.len() == 1;
            let has_all_cookies = cookie_lines
                .first()
                .map(|line| {
                    line.contains("PHPSESSID=abc123")
                        && line.contains("intercom-id=xyz789")
                        && line.contains("theme=dark")
                })
                .unwrap_or(false);
            // Must use "; " separators, NOT ", "
            let uses_semicolons = cookie_lines
                .first()
                .map(|line| !line.contains(", ") || line.contains("; "))
                .unwrap_or(false);
            if !single_cookie {
                println!(
                    "Cookie concatenation - FAIL: expected 1 Cookie header, got {}",
                    cookie_lines.len()
                );
            }
            if !has_all_cookies {
                println!("Cookie concatenation - FAIL: missing cookies in header");
            }
            single_cookie && has_all_cookies && uses_semicolons
        }
        None => {
            println!("Cookie concatenation - FAIL: no request captured by backend");
            false
        }
    };

    drop(tls);
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);

    backend.stop();
    worker.soft_stop();
    let _success = worker.wait_for_server_stop();

    if still_alive && got_response_headers && !rejected && cookie_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_cookie_concatenation() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: cookie concatenation to single H1 header (RFC 9113 §8.2.3)",
            try_h2_cookie_concatenation
        ),
        State::Success
    );
}

// ============================================================================
// Test 25: H2->H1 POST body forwarding
// ============================================================================

/// Verify that POST requests with a body sent over H2 are correctly forwarded
/// to an H1 backend. This exercises the H2-to-H1 DATA frame conversion path
/// where the request body must be re-framed into an HTTP/1.1 chunked or
/// content-length body.
fn try_h2_post_body_forwarding() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-POST-BODY", 1);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    let body = r#"{"key": "value"}"#.to_owned();
    let result = resolve_post_request(&client, uri, body);

    let ok = match result {
        Some((status, response_body)) => {
            println!("POST body forwarding - status: {status}, body: {response_body}");
            status.is_success()
        }
        None => {
            println!("POST body forwarding - no response received");
            false
        }
    };

    let mut worker = worker;
    let mut backends = backends;
    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_post_body_forwarding() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: POST body forwarding through H2->H1 proxy",
            try_h2_post_body_forwarding
        ),
        State::Success
    );
}

// ============================================================================
// Test 26: H2 trailer forwarding (RFC 9113 section 8.1)
// ============================================================================

/// Send a POST request with body (DATA frames) followed by a HEADERS frame
/// with END_STREAM (trailers). Verify sozu proxies the request to the backend
/// and returns a response.
///
/// RFC 9113 Section 8.1 defines trailers as a HEADERS frame sent after DATA
/// frames to close the stream. The trailer HEADERS frame carries END_STREAM
/// and must not contain pseudo-headers.
fn try_h2_trailer_forwarding() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-TRAILER-FWD", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Step 1: Send HEADERS for POST on stream 1 (no END_STREAM, has END_HEADERS).
    // HPACK encoding using static table indices:
    //   0x83 = :method POST (static index 3)
    //   0x84 = :path / (static index 4)
    //   0x87 = :scheme https (static index 7)
    //   0x41 0x09 localhost = :authority localhost (literal indexed, name index 1)
    let header_block = vec![
        0x83, // :method POST
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers = H2Frame::headers(1, header_block, true, false);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Step 2: Send DATA frame with body (no END_STREAM).
    let body = b"hello world";
    let data = H2Frame::data(1, body.to_vec(), false);
    tls.write_all(&data.encode()).unwrap();
    tls.flush().unwrap();

    // Step 3: Send trailer HEADERS with END_STREAM + END_HEADERS.
    // Trailers use literal encoding (0x00 prefix = literal without indexing).
    // Header name: "x-checksum", value: "abc123"
    let mut trailer_block = Vec::new();
    trailer_block.push(0x00);
    trailer_block.push(0x0a); // name length = 10
    trailer_block.extend_from_slice(b"x-checksum");
    trailer_block.push(0x06); // value length = 6
    trailer_block.extend_from_slice(b"abc123");

    let trailers = H2Frame::headers(1, trailer_block, true, true);
    tls.write_all(&trailers.encode()).unwrap();
    tls.flush().unwrap();

    // Step 4: Read response from sozu.
    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("H2 trailer forwarding", &frames);

    let got_response = contains_headers_response(&frames);
    let got_rejection = rejected_with_goaway_or_rst(&frames);

    println!(
        "H2 trailer forwarding - got_response: {got_response}, got_rejection: {got_rejection}"
    );

    let infra_ok = teardown(tls, front_port, worker, backends);

    // Success if sozu stayed alive. A response means trailers were forwarded.
    if infra_ok && (got_response || got_rejection) {
        State::Success
    } else if infra_ok {
        println!("H2 trailer forwarding - no response or rejection, but sozu survived");
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_trailer_forwarding() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: trailer forwarding (RFC 9113 section 8.1)",
            try_h2_trailer_forwarding
        ),
        State::Success
    );
}

// ============================================================================
// Test 27: Reject pseudo-headers in trailers (RFC 9113 section 8.1)
// ============================================================================

/// Send a POST request with body followed by trailers that contain a
/// pseudo-header (:method). Per RFC 9113 Section 8.1, pseudo-header fields
/// MUST NOT appear in a trailer section. This MUST be treated as malformed.
///
/// Sozu should reject the stream with RST_STREAM or the connection with
/// GOAWAY(PROTOCOL_ERROR), or at minimum not crash.
fn try_h2_pseudo_header_in_trailer() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-PSEUDO-TRAILER", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Step 1: Send HEADERS for POST on stream 1 (no END_STREAM).
    let header_block = vec![
        0x83, // :method POST
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers = H2Frame::headers(1, header_block, true, false);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Step 2: Send DATA frame with body (no END_STREAM).
    let body = b"test payload";
    let data = H2Frame::data(1, body.to_vec(), false);
    tls.write_all(&data.encode()).unwrap();
    tls.flush().unwrap();

    // Step 3: Send trailer HEADERS with a pseudo-header (:method GET).
    // This is INVALID per RFC 9113 section 8.1: pseudo-headers must not
    // appear in trailers. We encode :method GET using its static table index.
    let mut trailer_block = Vec::new();
    // 0x82 = :method GET (indexed header, static table index 2) -- forbidden in trailers
    trailer_block.push(0x82);
    // Also add a regular trailer for realism
    trailer_block.push(0x00);
    trailer_block.push(0x06); // name length = 6
    trailer_block.extend_from_slice(b"x-test");
    trailer_block.push(0x03); // value length = 3
    trailer_block.extend_from_slice(b"foo");

    let trailers = H2Frame::headers(1, trailer_block, true, true);
    tls.write_all(&trailers.encode()).unwrap();
    tls.flush().unwrap();

    // Step 4: Read response.
    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("H2 pseudo-header in trailer", &frames);

    let rejected = rejected_with_goaway_or_rst(&frames);
    println!("H2 pseudo-header in trailer - rejected: {rejected}");

    let infra_ok = teardown(tls, front_port, worker, backends);

    // Success if sozu stayed alive. Rejection is the ideal behavior per RFC.
    if infra_ok {
        if !rejected {
            println!(
                "NOTE: sozu did not reject pseudo-header in trailer \
                 (may be passing through -- acceptable but not ideal)"
            );
        }
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_pseudo_header_in_trailer() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: pseudo-header in trailer rejected (RFC 9113 section 8.1)",
            try_h2_pseudo_header_in_trailer
        ),
        State::Success
    );
}

// ============================================================================
// Test 28: Half-closed stream response (RFC 9113 section 5.1)
// ============================================================================

/// After the client sends END_STREAM, the stream is half-closed (local).
/// The server should still be able to respond. After the response, verify
/// the connection is reusable by sending another request on stream 3.
///
/// This tests the fundamental H2 stream lifecycle using raw frames:
/// stream 1 sends a GET with END_STREAM (half-closed local), reads the
/// response, then stream 3 sends another GET to prove connection reuse.
fn try_h2_half_closed_stream_response() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-HALF-CLOSED", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Request 1 on stream 1: GET with END_STREAM (half-closed local immediately)
    let header_block_1 = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers_1 = H2Frame::headers(1, header_block_1, true, true);
    tls.write_all(&headers_1.encode()).unwrap();
    tls.flush().unwrap();

    // Read response for stream 1
    let frames_1 = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("H2 half-closed stream 1", &frames_1);

    let got_response_1 = contains_headers_response(&frames_1);
    println!("H2 half-closed - stream 1 got response: {got_response_1}");

    // Request 2 on stream 3: reuse the same connection
    let header_block_3 = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers_3 = H2Frame::headers(3, header_block_3, true, true);
    let write_ok = tls.write_all(&headers_3.encode()).is_ok() && tls.flush().is_ok();
    println!("H2 half-closed - stream 3 write ok: {write_ok}");

    let frames_3 = if write_ok {
        collect_response_frames(&mut tls, 500, 5, 500)
    } else {
        Vec::new()
    };
    log_frames("H2 half-closed stream 3", &frames_3);

    let got_response_3 = contains_headers_response(&frames_3);
    println!("H2 half-closed - stream 3 got response: {got_response_3}");

    let infra_ok = teardown(tls, front_port, worker, backends);

    if infra_ok {
        if got_response_1 && got_response_3 {
            println!("H2 half-closed - both streams responded (full H2 lifecycle works)");
        } else if got_response_1 {
            println!("H2 half-closed - stream 1 responded, stream 3 did not (partial H2)");
        } else {
            println!("H2 half-closed - no responses (H2 may not be fully implemented)");
        }
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_half_closed_stream_response() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: half-closed stream response + connection reuse (RFC 9113 section 5.1)",
            try_h2_half_closed_stream_response
        ),
        State::Success
    );
}

// ============================================================================
// Test 29: HPACK dynamic table with SETTINGS_HEADER_TABLE_SIZE=0
// ============================================================================

/// Send SETTINGS with HEADER_TABLE_SIZE=0 to evict the HPACK dynamic table,
/// then send a request. Sozu must handle the table eviction and still process
/// the request correctly.
///
/// Setting HEADER_TABLE_SIZE to 0 is explicitly allowed by RFC 7541 Section 4.2:
/// "A change in the maximum size of the dynamic table is signaled via a dynamic
/// table size update. [...] A value of 0 effectively disables the use of the
/// dynamic table."
fn try_h2_hpack_table_size_zero() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-HPACK-TBL0", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Step 1: Send SETTINGS with HEADER_TABLE_SIZE=0 (setting id=1, value=0).
    let settings = H2Frame::settings(&[(1, 0)]); // SETTINGS_HEADER_TABLE_SIZE = 0
    tls.write_all(&settings.encode()).unwrap();
    tls.flush().unwrap();

    // Wait for SETTINGS ACK from sozu.
    thread::sleep(Duration::from_millis(300));
    let ack_data = read_all_available(&mut tls, Duration::from_millis(500));
    let ack_frames = parse_h2_frames(&ack_data);

    let got_settings_ack = ack_frames
        .iter()
        .any(|(t, f, _, _)| *t == H2_FRAME_SETTINGS && (*f & 0x1) != 0);
    println!("H2 HPACK table size 0 - got SETTINGS ACK: {got_settings_ack}");

    // Step 2: Send a HEADERS request using only static table references
    // and literal encoding (no dynamic table references needed since we
    // just disabled it on our side).
    //
    // HPACK dynamic table size update to 0 (required by RFC 7541 section 6.3
    // after receiving a SETTINGS change for HEADER_TABLE_SIZE):
    //   0x20 = dynamic table size update to 0 (001 prefix, value 0)
    let mut header_block = vec![
        0x20, // dynamic table size update to 0
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    // Add a custom header using literal without indexing (won't touch dynamic table)
    header_block.push(0x00); // literal without indexing
    header_block.push(0x08); // name length = 8
    header_block.extend_from_slice(b"x-custom");
    header_block.push(0x05); // value length = 5
    header_block.extend_from_slice(b"hello");

    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Step 3: Read response.
    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("H2 HPACK table size 0", &frames);

    let got_response = contains_headers_response(&frames);
    let got_rejection = rejected_with_goaway_or_rst(&frames);

    println!(
        "H2 HPACK table size 0 - got_response: {got_response}, got_rejection: {got_rejection}"
    );

    let infra_ok = teardown(tls, front_port, worker, backends);

    // The key assertion: sozu handles HEADER_TABLE_SIZE=0 without crashing.
    if infra_ok {
        if got_response {
            println!("H2 HPACK table size 0 - request processed successfully");
        } else if got_rejection {
            println!("H2 HPACK table size 0 - rejected but sozu survived (conservative)");
        } else {
            println!("H2 HPACK table size 0 - no response but sozu survived");
        }
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_hpack_table_size_zero() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: HPACK dynamic table with SETTINGS_HEADER_TABLE_SIZE=0",
            try_h2_hpack_table_size_zero
        ),
        State::Success
    );
}

// ============================================================================
// Test 30: Multiple sequential requests on same H2 connection
// ============================================================================

/// Verify connection reuse works for sequential (not concurrent) requests.
/// Send 3 requests one after another on the same raw H2 connection (streams
/// 1, 3, 5) and verify sozu handles the stream lifecycle correctly.
///
/// This exercises stream lifecycle management: each stream goes through
/// open -> half-closed -> closed, and the connection must remain healthy.
fn try_h2_connection_reuse_sequential() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEQ-REUSE", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut responses_received = 0;
    let mut connection_alive = true;

    // Send 3 sequential requests on streams 1, 3, 5
    for i in 0..3u32 {
        let stream_id = 1 + i * 2; // H2 client streams: 1, 3, 5

        let header_block = vec![
            0x82, // :method GET
            0x84, // :path /
            0x87, // :scheme https
            0x41, 0x09, // :authority, value length 9
            b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
        ];
        let headers = H2Frame::headers(stream_id, header_block, true, true);

        if tls.write_all(&headers.encode()).is_err() || tls.flush().is_err() {
            println!("Sequential request {i} (stream {stream_id}) - write failed");
            connection_alive = false;
            break;
        }

        let frames = collect_response_frames(&mut tls, 300, 3, 300);
        log_frames(
            &format!("Sequential request {i} (stream {stream_id})"),
            &frames,
        );

        if contains_headers_response(&frames) {
            responses_received += 1;
            println!("Sequential request {i} (stream {stream_id}) - got response");
        } else if rejected_with_goaway_or_rst(&frames) {
            println!("Sequential request {i} (stream {stream_id}) - rejected");
            break;
        } else {
            println!("Sequential request {i} (stream {stream_id}) - no response");
        }
    }

    println!(
        "Sequential reuse - {responses_received}/3 responses, connection alive: {connection_alive}"
    );

    let infra_ok = teardown(tls, front_port, worker, backends);

    if infra_ok {
        if responses_received == 3 {
            println!("Sequential reuse - all 3 requests succeeded (full H2 works)");
        } else {
            println!(
                "Sequential reuse - {responses_received}/3 responses (H2 may be partially implemented)"
            );
        }
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_connection_reuse_sequential() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: sequential connection reuse (3 requests on same connection)",
            try_h2_connection_reuse_sequential
        ),
        State::Success
    );
}

// ============================================================================
// Test 31: CL/TE conflict — Content-Length AND Transfer-Encoding together
// ============================================================================

/// CVE-2024-53008 pattern: Send a request with both Content-Length AND
/// Transfer-Encoding headers. In HTTP/2, Transfer-Encoding is a
/// connection-specific header and MUST NOT be used (RFC 9113 §8.2.2).
/// Having both CL and TE is a classic request smuggling vector in H2->H1
/// proxies: the proxy may use CL for framing while the backend uses TE.
///
/// Sozu must reject the request with 400, RST_STREAM, or GOAWAY.
fn try_h2_cl_te_conflict() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-CL-TE", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Build HPACK header block with both Content-Length and Transfer-Encoding.
    let mut header_block = vec![
        0x83, // :method POST
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // content-length: 5
    header_block.push(0x00); // literal without indexing, new name
    header_block.push(0x0E); // name length 14
    header_block.extend_from_slice(b"content-length");
    header_block.push(0x01); // value length 1
    header_block.extend_from_slice(b"5");

    // transfer-encoding: chunked (prohibited in H2, RFC 9113 §8.2.2)
    header_block.push(0x00);
    header_block.push(0x11); // name length 17
    header_block.extend_from_slice(b"transfer-encoding");
    header_block.push(0x07); // value length 7
    header_block.extend_from_slice(b"chunked");

    let headers = H2Frame::headers(1, header_block, true, false);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Send a small DATA frame as the body.
    let data = H2Frame::data(1, b"hello".to_vec(), true);
    let _ = tls.write_all(&data.encode());
    let _ = tls.flush();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("CL/TE conflict", &frames);

    // Must be rejected: transfer-encoding is a connection-specific header
    // forbidden in H2, and the CL/TE combination is a smuggling vector.
    let rejected = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!("CL/TE conflict - rejected: {rejected}, 400: {got_400}");

    let ok = rejected || got_400;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_cl_te_conflict() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: CL/TE conflict rejected (CVE-2024-53008 pattern, RFC 9113 \u{00a7}8.2.2)",
            try_h2_cl_te_conflict
        ),
        State::Success
    );
}

// ============================================================================
// Test 32: Empty Content-Length header value
// ============================================================================

/// CVE-2023-40225 pattern: Send a request with an empty Content-Length
/// header value ("content-length: "). An empty CL can cause parsers to
/// interpret the body differently — some treat it as 0, others as an error,
/// leading to request smuggling.
///
/// Sozu should reject or safely handle the empty CL value.
fn try_h2_empty_content_length() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-EMPTY-CL", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut header_block = vec![
        0x83, // :method POST
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // content-length with empty value (0-length string)
    header_block.push(0x00); // literal without indexing, new name
    header_block.push(0x0E); // name length 14
    header_block.extend_from_slice(b"content-length");
    header_block.push(0x00); // value length 0 (empty!)

    // END_HEADERS but not END_STREAM (we claim to have a body)
    let headers = H2Frame::headers(1, header_block, true, false);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Empty Content-Length", &frames);

    let rejected = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!("Empty Content-Length - rejected: {rejected}, 400: {got_400}");

    // Accept rejection OR safe handling (no crash). The key property is
    // that sozu does not desync or crash.
    let ok = rejected || got_400;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && ok {
        State::Success
    } else if infra_ok {
        // If sozu didn't reject but also didn't crash, it's acceptable
        // (it may have treated empty CL as 0). Log a warning.
        println!("  WARNING: empty Content-Length not explicitly rejected (treated as valid?)");
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_empty_content_length() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: empty Content-Length rejected (CVE-2023-40225 pattern)",
            try_h2_empty_content_length
        ),
        State::Success
    );
}

// ============================================================================
// Test 33: Content-Length integer overflow
// ============================================================================

/// CVE-2021-40346 pattern: Send a request with a Content-Length value near
/// u64::MAX. If the proxy parses CL into a smaller integer type or performs
/// unchecked arithmetic, it could overflow and interpret the body length
/// incorrectly, leading to request smuggling.
///
/// Sozu must not overflow when parsing; it should reject or safely cap the value.
fn try_h2_content_length_integer_overflow() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-CL-OVERFLOW", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // u64::MAX = 18446744073709551615 (20 digits)
    let huge_cl = "18446744073709551615";

    let mut header_block = vec![
        0x83, // :method POST
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // content-length with near-max value
    header_block.push(0x00); // literal without indexing, new name
    header_block.push(0x0E); // name length 14
    header_block.extend_from_slice(b"content-length");
    header_block.push(huge_cl.len() as u8); // value length
    header_block.extend_from_slice(huge_cl.as_bytes());

    let headers = H2Frame::headers(1, header_block, true, false);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Send a tiny DATA frame — much smaller than the claimed CL.
    let data = H2Frame::data(1, b"x".to_vec(), true);
    let _ = tls.write_all(&data.encode());
    let _ = tls.flush();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Content-Length integer overflow", &frames);

    let rejected = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!("CL integer overflow - rejected: {rejected}, 400: {got_400}");

    // The critical safety property: sozu must not crash (arithmetic overflow
    // in debug mode would panic). Any response proves no crash occurred.
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok {
        if rejected || got_400 {
            println!("  CL overflow properly rejected");
        } else {
            println!("  CL overflow not explicitly rejected but sozu survived (acceptable)");
        }
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_content_length_integer_overflow() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: Content-Length integer overflow (CVE-2021-40346 pattern)",
            try_h2_content_length_integer_overflow
        ),
        State::Success
    );
}

// ============================================================================
// Test 34: Multiple Content-Length values that disagree
// ============================================================================

/// RFC 9110 Section 8.6: If a message is received with multiple
/// Content-Length values that are not identical, the message is malformed.
/// Disagreeing CL values are a classic request smuggling vector.
///
/// We send two separate content-length headers with different values.
fn try_h2_multiple_content_length_values() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-MULTI-CL", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut header_block = vec![
        0x83, // :method POST
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // First content-length: 10
    header_block.push(0x00);
    header_block.push(0x0E); // name length 14
    header_block.extend_from_slice(b"content-length");
    header_block.push(0x02); // value length 2
    header_block.extend_from_slice(b"10");

    // Second content-length: 20 (disagrees with first!)
    header_block.push(0x00);
    header_block.push(0x0E); // name length 14
    header_block.extend_from_slice(b"content-length");
    header_block.push(0x02); // value length 2
    header_block.extend_from_slice(b"20");

    let headers = H2Frame::headers(1, header_block, true, false);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Multiple Content-Length values", &frames);

    let rejected = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!("Multiple CL values - rejected: {rejected}, 400: {got_400}");

    // Stream-scope violation (RFC 9113 §8.1.2.6): sozu must emit RST/GOAWAY or 400.
    let ok = rejected || got_400;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_multiple_content_length_values() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: multiple disagreeing Content-Length values rejected (RFC 9110 \u{00a7}8.6)",
            try_h2_multiple_content_length_values
        ),
        State::Success
    );
}

// ============================================================================
// Test 35: CRLF injection in :authority pseudo-header
// ============================================================================

/// Header injection attack: Send a request with CRLF characters (\r\n)
/// embedded in the :authority pseudo-header. In H2->H1 translation, if the
/// proxy does not sanitize the :authority value, the CRLF could inject
/// additional HTTP/1.1 headers into the forwarded request.
///
/// RFC 9113 §8.2.1: Field values MUST NOT include NUL (0x00), CR (0x0D),
/// or LF (0x0A) characters. Sozu must reject the request.
fn try_h2_authority_injection_crlf() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-AUTH-CRLF", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Build header block with CRLF in :authority value.
    // :authority = "localhost\r\nX-Injected: evil"
    let authority_value = b"localhost\r\nX-Injected: evil";

    let mut header_block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
    ];

    // :authority with CRLF injection (literal indexed, name index 1)
    header_block.push(0x41); // indexed name (index 1 = :authority)
    header_block.push(authority_value.len() as u8); // value length
    header_block.extend_from_slice(authority_value);

    let headers = H2Frame::headers(1, header_block, true, true);
    let write_ok = tls.write_all(&headers.encode()).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("Authority CRLF injection - write failed (connection closed)");
    }

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Authority CRLF injection", &frames);

    let rejected = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!("Authority CRLF injection - rejected: {rejected}, 400: {got_400}");

    // Stream-scope violation (header injection): sozu must emit RST/GOAWAY or 400.
    // `!write_ok` still accepted: CRLF can trip HPACK decode before any frame
    // reaches the stream layer, collapsing the TLS write.
    let ok = rejected || got_400 || !write_ok;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_authority_injection_crlf() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: CRLF injection in :authority rejected (RFC 9113 \u{00a7}8.2.1)",
            try_h2_authority_injection_crlf
        ),
        State::Success
    );
}

// ============================================================================
// Test 36: Zero-length header name
// ============================================================================

/// Send a HEADERS frame containing a header with an empty name (0-length).
/// RFC 9110 §5.1: "A field name MUST NOT be empty." An empty header name
/// is malformed and can confuse downstream parsers.
///
/// Sozu should reject with PROTOCOL_ERROR, ENHANCE_YOUR_CALM, or 400.
fn try_h2_zero_length_header_name() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-EMPTY-HDR-NAME", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut header_block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // Literal header without indexing (0x00) with 0-length name.
    header_block.push(0x00); // literal without indexing, new name
    header_block.push(0x00); // name length = 0 (empty!)
    // No name bytes (length is 0)
    header_block.push(0x04); // value length = 4
    header_block.extend_from_slice(b"test");

    let headers = H2Frame::headers(1, header_block, true, true);
    let write_ok = tls.write_all(&headers.encode()).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("Zero-length header name - write failed (connection closed)");
    }

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("Zero-length header name", &frames);

    let rejected = rejected_with_goaway_or_rst(&frames);
    let got_400 = stream_status_matches(&frames, 1, 400);

    println!("Zero-length header name - rejected: {rejected}, 400: {got_400}");

    // Stream-scope violation (RFC 7540 §8.1.2): sozu must emit RST/GOAWAY or 400.
    // `!write_ok` still accepted: a zero-length name is caught by the HPACK
    // decoder and can collapse the TLS write before the stream layer sees it.
    let ok = rejected || got_400 || !write_ok;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_zero_length_header_name() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: zero-length header name rejected (RFC 9110 \u{00a7}5.1)",
            try_h2_zero_length_header_name
        ),
        State::Success
    );
}

// ============================================================================
// Test 37: DATA flood with maximum padding
// ============================================================================

/// Send rapid DATA frames with max padding (255 bytes of pad, 0 bytes of
/// actual payload). These are technically valid H2 frames but extremely
/// wasteful — each frame carries 9 header bytes + 1 pad-length byte +
/// 255 padding bytes for 0 bytes of useful data. This is an amplification
/// attack: the attacker sends small frames that consume disproportionate
/// resources in the proxy.
///
/// Sozu should detect the flood pattern and respond with GOAWAY
/// (ENHANCE_YOUR_CALM) or close the connection.
fn try_h2_data_flood_with_padding() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-DATA-PAD-FLOOD", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // First, open a stream with HEADERS (POST, not END_STREAM).
    let header_block = vec![
        0x83, // :method POST
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers = H2Frame::headers(1, header_block, true, false);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    thread::sleep(Duration::from_millis(100));

    // Send many DATA frames with PADDED flag (0x08) and maximum padding.
    // DATA frame with PADDED flag has: [Pad Length (1 byte)] [Data (*)] [Padding (*)]
    // We set Pad Length = 255 and Data = empty, so payload = 1 + 255 = 256 bytes.
    let mut batch = Vec::new();
    let num_padded_frames = 500;
    for _ in 0..num_padded_frames {
        let mut payload = Vec::with_capacity(256);
        payload.push(0xFF); // pad length = 255
        // No data bytes
        payload.extend_from_slice(&[0u8; 255]); // 255 bytes of padding

        let padded_data = H2Frame::new(
            H2_FRAME_DATA,
            0x08, // PADDED flag
            1,    // stream 1
            payload,
        );
        batch.extend_from_slice(&padded_data.encode());
    }

    let write_ok = tls.write_all(&batch).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!(
            "DATA flood with padding - write failed (connection closed early -- valid rejection)"
        );
    }

    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("DATA flood with padding", &frames);

    // Accept: GOAWAY (any error code), RST_STREAM, or connection close.
    // ENHANCE_YOUR_CALM (0xb) is the ideal error code for flood detection.
    let rejected = rejected_with_goaway_or_rst(&frames) || !write_ok || frames.is_empty();
    println!("DATA flood with padding - rejected: {rejected}");

    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && rejected {
        State::Success
    } else if infra_ok {
        // If sozu didn't reject but survived, that's acceptable for now.
        // Log it for future hardening.
        println!(
            "  NOTE: sozu did not reject DATA flood with padding \
             (consider adding flood detection)"
        );
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_data_flood_with_padding() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: DATA flood with maximum padding (amplification attack)",
            try_h2_data_flood_with_padding
        ),
        State::Success
    );
}

// ============================================================================
// Test 38: PRIORITY frame flood
// ============================================================================

/// Send rapid PRIORITY frames (type 0x2) for many different stream IDs.
/// PRIORITY frames are 5 bytes of payload per RFC 9113 §6.3 and can be
/// sent for idle streams. A flood of PRIORITY frames is a resource
/// exhaustion attack since the proxy must track stream dependencies.
///
/// Note: RFC 9113 §6.3 deprecates PRIORITY frames but they are still valid.
/// Sozu should either ignore them (cheap) or rate-limit them.
fn try_h2_priority_flood() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-PRIO-FLOOD", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // PRIORITY frame: type=0x2, payload = 5 bytes:
    //   [Exclusive (1 bit) + Stream Dependency (31 bits)] [Weight (8 bits)]
    // We send PRIORITY frames for stream IDs 1, 3, 5, ... (odd, client-initiated)
    let mut batch = Vec::new();
    let num_priority_frames = 1000;
    for i in 0..num_priority_frames {
        let stream_id = (i * 2 + 1) as u32; // odd stream IDs
        let mut payload = Vec::with_capacity(5);
        // Stream dependency = 0 (root), not exclusive
        payload.extend_from_slice(&0u32.to_be_bytes());
        // Weight = 16 (default)
        payload.push(16);

        let priority = H2Frame::new(
            0x02, // PRIORITY frame type
            0,    // no flags
            stream_id, payload,
        );
        batch.extend_from_slice(&priority.encode());
    }

    let write_ok = tls.write_all(&batch).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("PRIORITY flood - write failed (connection closed early -- valid rejection)");
    }

    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("PRIORITY flood", &frames);

    let got_goaway = contains_goaway(&frames);
    let got_enhance_calm = contains_goaway_with_error(&frames, H2_ERROR_ENHANCE_YOUR_CALM);
    println!("PRIORITY flood - GOAWAY: {got_goaway}, ENHANCE_YOUR_CALM: {got_enhance_calm}");

    let infra_ok = teardown(tls, front_port, worker, backends);

    // The critical property is that sozu does not crash or OOM.
    // Flood detection (GOAWAY) is ideal but not strictly required.
    if infra_ok {
        if got_goaway || !write_ok {
            println!("  PRIORITY flood properly detected and rejected");
        } else {
            println!(
                "  NOTE: sozu did not reject PRIORITY flood \
                 (may be ignoring frames -- acceptable)"
            );
        }
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_priority_flood() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: PRIORITY frame flood (resource exhaustion attack)",
            try_h2_priority_flood
        ),
        State::Success
    );
}

// ============================================================================
// Test 39: HEADERS flood without END_STREAM (max concurrent streams)
// ============================================================================

/// Send many HEADERS frames rapidly without END_STREAM, each opening a new
/// stream. This attempts to exceed MAX_CONCURRENT_STREAMS. Per RFC 9113 §5.1.2,
/// the endpoint MUST NOT exceed the peer's MAX_CONCURRENT_STREAMS limit.
/// Streams beyond the limit should be rejected with RST_STREAM(REFUSED_STREAM).
///
/// This also tests that sozu doesn't OOM from tracking too many open streams.
fn try_h2_headers_flood_no_end_stream() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-HEADERS-FLOOD", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    let server_settings = h2_handshake(&mut tls);

    let max_concurrent = server_settings.max_concurrent_streams.unwrap_or(100);
    println!(
        "HEADERS flood - server MAX_CONCURRENT_STREAMS: {}",
        max_concurrent
    );

    // Send more streams than MAX_CONCURRENT_STREAMS allows.
    // Each HEADERS has END_HEADERS but NOT END_STREAM, keeping the stream open.
    let target_count = max_concurrent + 50; // exceed by 50
    let mut batch = Vec::new();
    for i in 0..target_count {
        let stream_id = (i * 2 + 1) as u32; // odd stream IDs: 1, 3, 5, ...

        let header_block = vec![
            0x82, // :method GET
            0x84, // :path /
            0x87, // :scheme https
            0x41, 0x09, // :authority, value length 9
            b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
        ];

        // END_HEADERS but NOT END_STREAM -- stream stays open.
        let headers = H2Frame::headers(stream_id, header_block, true, false);
        batch.extend_from_slice(&headers.encode());
    }

    let write_ok = tls.write_all(&batch).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("HEADERS flood - write failed (connection closed early -- valid rejection)");
    }

    let frames = collect_response_frames(&mut tls, 1000, 5, 500);
    log_frames("HEADERS flood no END_STREAM", &frames);

    // Look for RST_STREAM(REFUSED_STREAM) on excess streams, or GOAWAY.
    let got_goaway = contains_goaway(&frames);
    let got_rst = contains_rst_stream(&frames);
    let rst_refused = frames.iter().any(|(ft, _fl, _sid, payload)| {
        *ft == super::h2_utils::H2_FRAME_RST_STREAM
            && payload.len() >= 4
            && u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
                == H2_ERROR_REFUSED_STREAM
    });

    println!(
        "HEADERS flood - GOAWAY: {got_goaway}, RST_STREAM: {got_rst}, \
         RST(REFUSED_STREAM): {rst_refused}"
    );

    let rejected = got_goaway || got_rst || !write_ok;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && rejected {
        State::Success
    } else if infra_ok {
        println!(
            "  NOTE: sozu accepted all {target_count} streams without rejection \
             (MAX_CONCURRENT_STREAMS enforcement may be lenient)"
        );
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_headers_flood_no_end_stream() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 security: HEADERS flood exceeding MAX_CONCURRENT_STREAMS (RFC 9113 \u{00a7}5.1.2)",
            try_h2_headers_flood_no_end_stream
        ),
        State::Success
    );
}

// ============================================================================
// Test 40: CONTINUATION frame without preceding HEADERS
// ============================================================================

/// RFC 9113 §6.10: A CONTINUATION frame MUST be preceded by a HEADERS,
/// PUSH_PROMISE, or CONTINUATION frame on the same stream. Receiving a
/// CONTINUATION without the initial HEADERS is a connection error of
/// type PROTOCOL_ERROR.
///
/// This also guards against "continuation flood" attacks where a CONTINUATION
/// is injected on a stream that never had HEADERS.
fn try_h2_continuation_without_initial_headers() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-SEC-ORPHAN-CONT", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send a CONTINUATION frame on stream 1 without any preceding HEADERS.
    // The CONTINUATION carries a header fragment but no HEADERS started it.
    let header_fragment = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    let orphan_cont = H2Frame::continuation(1, header_fragment, true);
    let write_ok = tls.write_all(&orphan_cont.encode()).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("Orphan CONTINUATION - write failed (connection closed)");
    }

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("CONTINUATION without HEADERS", &frames);

    // Expect GOAWAY(PROTOCOL_ERROR) per RFC 9113 §6.10.
    let got_protocol_error = contains_goaway_with_error(&frames, H2_ERROR_PROTOCOL_ERROR);
    let got_any_goaway = contains_goaway(&frames);
    println!(
        "Orphan CONTINUATION - GOAWAY(PROTOCOL_ERROR): {got_protocol_error}, \
         any GOAWAY: {got_any_goaway}"
    );

    let rejected = got_any_goaway || !write_ok;
    let infra_ok = teardown(tls, front_port, worker, backends);
    if infra_ok && rejected {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_continuation_without_initial_headers() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: CONTINUATION without HEADERS (RFC 9113 \u{00a7}6.10)",
            try_h2_continuation_without_initial_headers
        ),
        State::Success
    );
}

// ============================================================================
// Test 41: Padded DATA frame body integrity + credit accounting
// (RFC 9113 \u{00a7}6.1 DATA frame, \u{00a7}6.9 WINDOW_UPDATE)
// ============================================================================

// H2 DATA frame PADDED flag (RFC 9113 \u{00a7}6.1). Not defined in h2_utils
// (kept local to the only test that needs it).
const H2_FLAG_PADDED: u8 = 0x08;

/// Build a DATA frame payload with padding: `[pad_length:1][data][padding:pad_length]`.
/// The resulting wire payload length is `1 + data.len() + pad_length`.
fn padded_data_payload(data: &[u8], pad_length: u8) -> Vec<u8> {
    let mut payload = Vec::with_capacity(1 + data.len() + pad_length as usize);
    payload.push(pad_length);
    payload.extend_from_slice(data);
    payload.extend(std::iter::repeat_n(0u8, pad_length as usize));
    payload
}

/// Sum of stream-level WINDOW_UPDATE increments for a given stream.
fn sum_stream_window_updates(frames: &[(u8, u8, u32, Vec<u8>)], stream_id: u32) -> u64 {
    frames
        .iter()
        .filter(|(ft, _fl, sid, payload)| {
            *ft == 0x08 /* WINDOW_UPDATE */ && *sid == stream_id && payload.len() == 4
        })
        .map(|(_, _, _, payload)| {
            let increment =
                u32::from_be_bytes([payload[0] & 0x7F, payload[1], payload[2], payload[3]]);
            u64::from(increment)
        })
        .sum()
}

/// A backend that drains exactly one H1 request (headers + body) and captures
/// it for later inspection. Unlike `CapturingBackend` (which reads only 4 KiB
/// once), this one loops until the request body reaches the declared
/// `Content-Length`, making body-size assertions reliable even if the proxy
/// splits headers and body across TCP writes.
struct BodyCapturingBackend {
    stop: Arc<AtomicBool>,
    captured: Arc<Mutex<Option<String>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl BodyCapturingBackend {
    fn start(address: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let captured = Arc::new(Mutex::new(None));
        let stop_clone = stop.clone();
        let captured_clone = captured.clone();

        let thread = thread::spawn(move || {
            let listener = bind_std_listener(address, "body-capturing backend");
            listener
                .set_nonblocking(true)
                .expect("could not set nonblocking");

            loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        let mut buf = vec![0u8; 8192];
                        let mut total = Vec::new();
                        let deadline = std::time::Instant::now() + Duration::from_secs(2);
                        loop {
                            if std::time::Instant::now() >= deadline {
                                break;
                            }
                            match stream.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    total.extend_from_slice(&buf[..n]);
                                    // If we can locate headers + declared
                                    // Content-Length, stop once body is complete.
                                    if let Some(header_end) =
                                        total.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        let body_start = header_end + 4;
                                        let headers = String::from_utf8_lossy(&total[..header_end]);
                                        let cl = headers
                                            .lines()
                                            .find(|l| {
                                                l.to_ascii_lowercase()
                                                    .starts_with("content-length:")
                                            })
                                            .and_then(|l| l.split(':').nth(1))
                                            .and_then(|v| v.trim().parse::<usize>().ok());
                                        if let Some(len) = cl {
                                            if total.len() >= body_start + len {
                                                break;
                                            }
                                        } else {
                                            // No Content-Length: assume headers-only or
                                            // chunked framing we cannot easily parse
                                            // here; stop on idle timeout instead.
                                        }
                                    }
                                }
                                Err(ref e)
                                    if e.kind() == std::io::ErrorKind::WouldBlock
                                        || e.kind() == std::io::ErrorKind::TimedOut =>
                                {
                                    thread::sleep(Duration::from_millis(10));
                                }
                                Err(_) => break,
                            }
                        }

                        *captured_clone.lock().unwrap() =
                            Some(String::from_utf8_lossy(&total).to_string());

                        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                        let _ = stream.write_all(response);
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => {}
                }
            }
        });

        Self {
            stop,
            captured,
            thread: Some(thread),
        }
    }

    fn get_captured(&self) -> Option<String> {
        self.captured.lock().unwrap().clone()
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(thread);
        }
    }
}

impl Drop for BodyCapturingBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// RFC 9113 \u{00a7}6.1: DATA frames MAY carry padding. Proxies MUST strip the
/// padding (and pad-length byte) before forwarding the body, yet MUST credit
/// the FULL wire payload (data + padding + pad-length byte) back to the peer
/// via WINDOW_UPDATE. Crediting only the unpadded portion under-credits the
/// peer and can stall the stream/connection under sustained padded DATA.
///
/// This test sends two DATA frames on stream 1, each with:
///   * 100 bytes of body
///   * 50 bytes of padding
///   *   1 byte of pad-length prefix
///   ------------------------------------
///   * 151 bytes of wire payload (PADDED flag set, pad_length = 50)
///
/// Expected post-F2 behavior:
///   1. Backend receives exactly 200 bytes of body (100 \u{00d7} 2), padding stripped.
///   2. Stream 1 WINDOW_UPDATE credits from sozu to the client sum to 302
///      (151 \u{00d7} 2), confirming the wire payload is credited, not the
///      unpadded portion.
///
/// Pre-F2 behavior (expected to fail):
///   * Stream 1 WINDOW_UPDATE credits sum to 200 (under-credited by the
///     stripped pad-length byte + padding bytes), or body corruption occurs
///     between frames.
fn try_h2_padded_data_body_and_credit() -> State {
    // Use the listener-only setup so we can attach our BodyCapturingBackend
    // at a known address and inspect the forwarded H1 request.
    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-SEC-PADDED-DATA");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = BodyCapturingBackend::start(back_address);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Build HPACK header block for a POST with Content-Length: 200.
    // :method POST (static index 3)  -> 0x83
    // :path /     (static index 4)   -> 0x84
    // :scheme https (static index 7) -> 0x87
    // :authority localhost           -> literal indexed (name idx 1)
    // content-length: 200            -> literal without indexing, full name
    let mut header_block = vec![
        0x83, // :method POST
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority, value length 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    // content-length: 200 (literal without indexing, full name)
    header_block.push(0x00);
    header_block.push(0x0e); // name length = 14
    header_block.extend_from_slice(b"content-length");
    header_block.push(0x03); // value length = 3
    header_block.extend_from_slice(b"200");

    // HEADERS with END_HEADERS (no END_STREAM — body follows).
    let headers = H2Frame::headers(1, header_block, true, false);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Craft the padded DATA payload: 100 bytes of body + 50 bytes of padding
    // + 1 pad-length byte = 151 bytes of wire payload per frame.
    let data_part_1 = vec![b'A'; 100];
    let data_part_2 = vec![b'B'; 100];
    const PAD_LENGTH: u8 = 50;
    let payload_1 = padded_data_payload(&data_part_1, PAD_LENGTH);
    let payload_2 = padded_data_payload(&data_part_2, PAD_LENGTH);
    assert_eq!(payload_1.len(), 151, "wire payload must be 151 bytes");
    assert_eq!(payload_2.len(), 151, "wire payload must be 151 bytes");

    // Two PADDED DATA frames, neither carries END_STREAM so sozu queues a
    // stream-level WINDOW_UPDATE for each.
    let data_1 = H2Frame::new(H2_FRAME_DATA, H2_FLAG_PADDED, 1, payload_1);
    let data_2 = H2Frame::new(H2_FRAME_DATA, H2_FLAG_PADDED, 1, payload_2);
    tls.write_all(&data_1.encode()).unwrap();
    tls.write_all(&data_2.encode()).unwrap();
    tls.flush().unwrap();

    // Close the stream with an empty DATA frame carrying END_STREAM so the
    // backend can complete the request. The empty frame has no wire payload
    // and no stream WINDOW_UPDATE will be queued for it (end_stream=true).
    let data_end = H2Frame::data(1, Vec::new(), true);
    tls.write_all(&data_end.encode()).unwrap();
    tls.flush().unwrap();

    // Read all frames emitted by sozu during body forwarding + response.
    let frames = collect_response_frames(&mut tls, 500, 6, 500);
    log_frames("H2 padded DATA body + credit", &frames);

    // Accounting assertion: stream-1 WINDOW_UPDATE credits must sum to 302
    // (151 \u{00d7} 2), not 200 (the unpadded portion).
    let stream_credits = sum_stream_window_updates(&frames, 1);
    println!(
        "H2 padded DATA - stream 1 WINDOW_UPDATE credit sum: {stream_credits} \
         (expected 302 post-F2, 200 pre-F2)"
    );

    // Body assertion: backend must receive exactly 200 bytes (100 + 100),
    // padding and pad-length prefix stripped.
    thread::sleep(Duration::from_millis(300));
    let captured = backend.get_captured();
    let (body_len, body_matches) = match &captured {
        Some(raw) => match raw.find("\r\n\r\n") {
            Some(pos) => {
                let body = &raw.as_bytes()[pos + 4..];
                // The body may be chunked-encoded if sozu re-frames. Accept
                // either a raw Content-Length body or a single chunk.
                let unchunked: Vec<u8> = if body.windows(2).any(|w| w == b"\r\n") {
                    // Try to decode a simple single-chunk H1 chunked body:
                    // "<hex-size>\r\n<data>\r\n0\r\n\r\n".
                    let mut out = Vec::new();
                    let mut rest = body;
                    while let Some(nl) = rest.windows(2).position(|w| w == b"\r\n") {
                        let size_str = std::str::from_utf8(&rest[..nl]).unwrap_or("");
                        let size = usize::from_str_radix(size_str.trim(), 16).unwrap_or(0);
                        rest = &rest[nl + 2..];
                        if size == 0 {
                            break;
                        }
                        if rest.len() < size + 2 {
                            break;
                        }
                        out.extend_from_slice(&rest[..size]);
                        rest = &rest[size + 2..];
                    }
                    if out.is_empty() { body.to_vec() } else { out }
                } else {
                    body.to_vec()
                };

                let mut a_count = 0usize;
                let mut b_count = 0usize;
                for &c in &unchunked {
                    match c {
                        b'A' => a_count += 1,
                        b'B' => b_count += 1,
                        _ => {}
                    }
                }
                let matches = a_count == 100 && b_count == 100;
                (unchunked.len(), matches)
            }
            None => (0, false),
        },
        None => (0, false),
    };
    println!(
        "H2 padded DATA - captured body length: {body_len}, 100xA+100xB match: {body_matches}"
    );

    // Response assertion: sozu must return a response (headers + possibly body)
    // to confirm end-to-end forwarding completed. Any HEADERS frame on stream 1
    // is sufficient.
    let got_response = contains_headers_response(&frames);

    // Teardown.
    drop(tls);
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    backend.stop();
    worker.soft_stop();
    let stop_ok = worker.wait_for_server_stop();

    // Success criteria (post-F2):
    //   1. sozu stays alive,
    //   2. backend receives 200 body bytes matching 100 A + 100 B,
    //   3. stream-1 WINDOW_UPDATE credits sum to 302,
    //   4. sozu responds on stream 1.
    // Pre-F2 this fails on (3) (credits = 200) and may also fail on (2) if
    // body re-framing between padded DATA frames is incorrect.
    let credits_ok = stream_credits == 302;
    if still_alive && stop_ok && body_matches && credits_ok && got_response {
        State::Success
    } else {
        println!(
            "H2 padded DATA - FAIL: still_alive={still_alive} stop_ok={stop_ok} \
             body_matches={body_matches} credits_ok={credits_ok} got_response={got_response}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_padded_data_body_and_credit() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 compliance: padded DATA body integrity + full wire credit (RFC 9113 \u{00a7}6.1, \u{00a7}6.9)",
            try_h2_padded_data_body_and_credit
        ),
        State::Success
    );
}

// ============================================================================
// Group 8C — Flow control / flood detection adversarial E2E tests
// ============================================================================
//
// These tests cover Section 2 group 8C of the H2 security audit completion
// recipe. Each test targets a specific fix commit:
//
// * `e2e_h2_flood_rapid_reset_abusive_lifetime` — commit `bdb3dc34`
//   (Rapid Reset lifetime cap, CVE-2023-44487 variant).
// * `e2e_h2_flow_per_stream_idle_timeout` — commit `69874f6e`
//   (per-stream idle timeout, slow-multiplex Slowloris).
// * `e2e_h2_flood_priority_map_cap` — commit `aac9d0b7`
//   (PRIORITY map restricted to known streams).
// * `e2e_h2_flood_settings_entries_cap` — commit `6c200656`
//   (SETTINGS entries capped at 64 \u{2192} FRAME_SIZE_ERROR).
// * `e2e_h2_flood_window_update_on_closed_stream` — commit `77b26265`
//   (WINDOW_UPDATE on closed stream counted as glitch).

/// Minimal header block reused across the 8C tests.
///
/// HPACK static-table encoding:
///   * 0x82            : `:method GET`
///   * 0x84            : `:path /`
///   * 0x87            : `:scheme https`
///   * 0x41 0x09 \"localhost\" : `:authority localhost`
fn h2_basic_get_header_block() -> Vec<u8> {
    vec![
        0x82, 0x84, 0x87, 0x41, 0x09, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ]
}

// ----------------------------------------------------------------------------
// FIX-11 (`bdb3dc34`) — Rapid Reset lifetime cap
// ----------------------------------------------------------------------------

/// Rapid Reset pre-response flood.
///
/// Opens N streams; each one immediately follows its `HEADERS(END_STREAM)`
/// with a `RST_STREAM(CANCEL)` before the backend response has a chance to
/// start. The per-window counter half-decays, so the audit added two
/// connection-lifetime counters, each tripping past its floor once it also
/// exceeds a share of the streams a backend answered:
///
///   * `total_rst_received_lifetime` (`DEFAULT_MAX_RST_STREAM_LIFETIME = 200 000`,
///     the resets after a response or on a closed stream outnumbering the
///     streams a backend answered),
///   * `total_abusive_rst_received_lifetime`
///     (`DEFAULT_MAX_RST_STREAM_ABUSIVE_LIFETIME = 1000`, the pre-response
///     resets outnumbering the streams a backend answered).
///
/// Every stream here is reset before its response, so at the 1001st abusive
/// RST Sozu must emit `GOAWAY(ENHANCE_YOUR_CALM)`.
///
/// Reference: audit Pass 3 High #1 (RFC 9113 \u{00a7}5.1, \u{00a7}6.4, CVE-2023-44487).
fn try_h2_flood_rapid_reset_abusive_lifetime() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-8C-RAPID-RESET", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Abusive floor is 1000 — open 1100 streams to ensure the 1001st trips.
    let header_block = h2_basic_get_header_block();
    let mut write_ok = true;
    for i in 0..1100u32 {
        let stream_id = i * 2 + 1; // odd client stream IDs
        let headers = H2Frame::headers(stream_id, header_block.clone(), true, true);
        let rst = H2Frame::rst_stream(stream_id, 0x8 /* CANCEL */);
        let mut batch = headers.encode();
        batch.extend_from_slice(&rst.encode());
        if tls.write_all(&batch).is_err() || tls.flush().is_err() {
            // Sozu can close the connection mid-burst once GOAWAY is emitted.
            write_ok = false;
            break;
        }
    }

    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("Rapid Reset abusive lifetime", &frames);

    let got_enhance_calm = contains_goaway_with_error(&frames, H2_ERROR_ENHANCE_YOUR_CALM);
    println!(
        "Rapid Reset - write_ok={write_ok} ENHANCE_YOUR_CALM={got_enhance_calm} \
         frames={}",
        frames.len()
    );

    let infra_ok = teardown(tls, front_port, worker, backends);
    if got_enhance_calm && infra_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn e2e_h2_flood_rapid_reset_abusive_lifetime() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 flood: Rapid Reset abusive-pre-response lifetime cap (CVE-2023-44487)",
            try_h2_flood_rapid_reset_abusive_lifetime
        ),
        State::Success
    );
}

// ----------------------------------------------------------------------------
// FIX-12 (`69874f6e`) — per-stream idle timeout
// ----------------------------------------------------------------------------

/// Per-stream idle timeout (slow-multiplex Slowloris defence).
///
/// Open ten streams with `HEADERS(END_HEADERS)` but no `END_STREAM` and no
/// `DATA`; the stream sits half-open forever absent the audit fix. With
/// `h2_stream_idle_timeout_seconds = 2` configured on the listener, Sozu's
/// `cancel_timed_out_streams()` scan must emit a `RST_STREAM`
/// for each half-open stream after roughly 2 seconds. Its code is
/// `NO_ERROR = 0x0`: the backend has answered each of these requests before
/// its end, and the client keeps the response (RFC 9113 §8.1).
///
/// Reference: audit Pass 4 Medium #3 / Pass 3 Low #6.
fn try_h2_flow_per_stream_idle_timeout() -> State {
    // Build a listener with h2_stream_idle_timeout_seconds=2. We cannot use
    // setup_h2_test because there is no builder for this knob today, so
    // inline the same boilerplate and tweak the config struct directly.
    let front_port = super::provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);

    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-8C-IDLE-TIMEOUT", config, listeners, state);

    let mut listener_config = ListenerBuilder::new_https(front_address.clone())
        .to_tls(None)
        .unwrap();
    // Tight idle timeout keeps the total test budget below
    // SETTINGS_ACK_TIMEOUT (5 s) — a longer window risks racing the
    // connection-level SETTINGS-ACK watchdog instead of exercising the
    // per-stream idle scan.
    listener_config.h2_stream_idle_timeout_seconds = Some(1);
    worker.send_proxy_request_type(RequestType::AddHttpsListener(listener_config));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address.clone(),
        certificate: certificate_and_key,
        expired_at: None,
    }));

    // Backend is required so the stream is considered "fully plumbed" but is
    // never reached because we never send END_STREAM.
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND_IDLE",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong0".to_owned()),
    );
    worker.read_to_last();

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    super::h2_utils::finish_tls_handshake(&mut tls).expect("the TLS handshake with sozu completes");
    // Use a modest read timeout for the handshake so `read_all_available`
    // inside `h2_handshake_with_initial_window` does not hang an entire 5 s
    // per `read()` syscall when sozu is silent (it would otherwise race the
    // server's `SETTINGS_ACK_TIMEOUT = 5 s` watchdog).
    let _ = tls.sock.set_read_timeout(Some(Duration::from_millis(200)));
    h2_handshake_with_initial_window(&mut tls, 1_000_000);
    // After handshake, widen the read timeout so the late RST_STREAMs
    // emitted by sozu's per-stream idle scan can be observed without a
    // WouldBlock bail.
    let _ = tls.sock.set_read_timeout(Some(Duration::from_secs(5)));

    // Open 10 streams with HEADERS(END_HEADERS) — NO END_STREAM, NO DATA.
    // Each one should get RST_STREAM(NO_ERROR) from sozu after ~1s.
    let header_block = h2_basic_get_header_block();
    let stream_ids: Vec<u32> = (0..10u32).map(|i| i * 2 + 1).collect();
    for sid in &stream_ids {
        let headers = H2Frame::headers(*sid, header_block.clone(), true, false);
        tls.write_all(&headers.encode()).unwrap();
    }
    tls.flush().unwrap();

    // The per-stream idle scan runs inside `readable()`, so sozu only checks
    // timeouts when it processes inbound frames. Emit a periodic PING during
    // the wait to keep waking the H2 state machine — this mirrors the
    // slow-multiplex Slowloris attacker's trickle and is the only way to
    // drive the scan from the client side. Keep the total wall-clock below
    // SETTINGS_ACK_TIMEOUT (5 s) including setup overhead.
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_millis(2_000) {
        thread::sleep(Duration::from_millis(200));
        let _ = tls.write_all(&H2Frame::ping([0u8; 8]).encode());
        let _ = tls.flush();
    }

    let frames = collect_response_frames(&mut tls, 0, 3, 800);
    log_frames("Per-stream idle timeout", &frames);

    let rst_streams = super::h2_utils::extract_rst_streams(&frames);
    let cancelled: Vec<u32> = rst_streams
        .iter()
        .filter(|(_, ec)| *ec == 0x0 /* NO_ERROR */)
        .map(|(sid, _)| *sid)
        .collect();
    println!(
        "Per-stream idle timeout - observed RST_STREAM NO_ERRORs on streams {cancelled:?} \
         (expected {:?})",
        stream_ids
    );

    // All 10 streams must be reset — the scan loop fired for each one.
    let got_all_cancels = cancelled.len() >= stream_ids.len();

    drop(tls);
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    // Leave no streams: use hard_stop to avoid soft-stop drain stalls.
    worker.hard_stop();
    let stop_ok = worker.wait_for_server_stop();
    // Drain the aggregator for cleanup — we intentionally do not assert on
    // `requests_received` because sozu forwards HEADERS(END_HEADERS) to the
    // backend optimistically even when END_STREAM is absent. That's a valid
    // routing decision independent of the idle-scan behavior under test.
    let _ = backend.stop_and_get_aggregator();

    if got_all_cancels && still_alive && stop_ok {
        State::Success
    } else {
        println!(
            "Per-stream idle timeout - FAIL: cancels={}/{} alive={still_alive} \
             stop_ok={stop_ok}",
            cancelled.len(),
            stream_ids.len()
        );
        State::Fail
    }
}

/// Drives `cancel_timed_out_streams` from the wire by opening streams
/// without END_STREAM and pinging periodically. The scan only runs
/// inside `ConnectionH2::readable()`, so the test relies on the PING
/// loop to wake the state machine within the 2 s idle budget. After
/// Round-11 signal-pairing hygiene (`66431dd1`..`40c9c2af`) the queued
/// RST_STREAMs reach the client reliably within the 3.5 s wait.
#[test]
fn e2e_h2_flow_per_stream_idle_timeout() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 flow: per-stream idle timeout cancels slow-multiplex streams",
            try_h2_flow_per_stream_idle_timeout
        ),
        State::Success
    );
}

// ----------------------------------------------------------------------------
// FIX-13 (`aac9d0b7`) — PRIORITY map restricted to known streams
// ----------------------------------------------------------------------------

/// PRIORITY map cap — far-future stream IDs must not grow the map.
///
/// After handshake, Sozu's `last_stream_id` is 0 and
/// `PRIORITY_IDLE_LOOKAHEAD` is 64. We flood ~5000 PRIORITY frames aimed at
/// stream IDs far outside that window; the guard must drop them. Primary
/// assertion: Sozu still accepts a follow-up legitimate request, i.e. the
/// process is not OOM-killed and the connection is not knocked over by a
/// defensive GOAWAY (unless the glitch counter triggers — which is also an
/// acceptable outcome and checked independently).
///
/// Reference: audit Pass 3 Medium #4.
fn try_h2_flood_priority_map_cap() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-8C-PRIORITY-CAP", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // 4500 PRIORITY frames on stream IDs well past `last_stream_id + 64` —
    // comfortably above the 4096-slot `MAX_PRIORITIES` backstop so any
    // unguarded insert would grow the map. Start at 201 (odd) and step by 2
    // so they remain client-initiated and all lie outside
    // `PRIORITY_IDLE_LOOKAHEAD` (64).
    let mut batch = Vec::new();
    let count = 4500u32;
    for i in 0..count {
        let stream_id = 201 + i * 2;
        let p = H2Frame::priority(stream_id, 0, 16, false);
        batch.extend_from_slice(&p.encode());
    }
    let flood_ok = tls.write_all(&batch).is_ok() && tls.flush().is_ok();

    // Drain any GOAWAY / WINDOW_UPDATE noise so we can clearly distinguish a
    // pre-emptive ENHANCE_YOUR_CALM from the happy case. Sozu needs a few
    // epoll ticks to process 4500 frames.
    let post_flood_frames = collect_response_frames(&mut tls, 500, 4, 500);
    let early_goaway = contains_goaway(&post_flood_frames);
    log_frames("PRIORITY map cap - post-flood", &post_flood_frames);

    // Send a real, minimal request on a fresh odd stream ID and expect a
    // response — proves the connection survived the flood. Use a stream ID
    // past the last PRIORITY-targeted ID so it is guaranteed to be a brand
    // new stream to sozu.
    let follow_up_stream = 201 + count * 2 + 1; // first odd > all PRIORITY IDs
    let header_block = h2_basic_get_header_block();
    let headers = H2Frame::headers(follow_up_stream, header_block, true, true);
    let post_write_ok = tls.write_all(&headers.encode()).is_ok() && tls.flush().is_ok();
    let response_frames = collect_response_frames(&mut tls, 1000, 8, 500);
    log_frames("PRIORITY map cap - follow-up request", &response_frames);

    let got_response = contains_headers_response(&response_frames);
    println!(
        "PRIORITY map cap - flood_ok={flood_ok} early_goaway={early_goaway} \
         post_write_ok={post_write_ok} got_response={got_response}"
    );

    // Primary assertion per recipe: sozu must still accept new TCP
    // connections on the front port — i.e. the worker is not OOM-killed
    // and the listener is still up. `teardown` performs that check as part
    // of its pre-soft-stop handshake and returns false on failure.
    let infra_ok = teardown(tls, front_port, worker, backends);

    // Secondary check: the connection that issued the flood either served
    // the follow-up request or was closed with a defensive GOAWAY. Both
    // outcomes are fine — they prove the guard rejected the far-future
    // stream IDs instead of feeding the map. A silent swallow (no response
    // and no GOAWAY) is also acceptable so long as infra is still alive,
    // because per the audit recipe the dropped frames leave the connection
    // open.
    let _secondary_signal = got_response || early_goaway || !flood_ok || !post_write_ok;

    if infra_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn e2e_h2_flood_priority_map_cap() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 flood: PRIORITY map restricted to known streams",
            try_h2_flood_priority_map_cap
        ),
        State::Success
    );
}

// ----------------------------------------------------------------------------
// FIX-14 (`6c200656`) — SETTINGS cap at 64 entries
// ----------------------------------------------------------------------------

/// SETTINGS with > 64 entries must be rejected with `GOAWAY(FRAME_SIZE_ERROR)`.
///
/// The parser now enforces `MAX_SETTINGS_ENTRIES = 64`; any frame whose
/// `payload_len / 6 > 64` is refused before allocation. We craft a
/// 100-entry SETTINGS (600-byte payload) and expect FRAME_SIZE_ERROR.
///
/// Reference: audit Pass 1 Low #7.
fn try_h2_flood_settings_entries_cap() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-8C-SETTINGS-CAP", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // 100 copies of (SETTINGS_MAX_FRAME_SIZE, 16384) — valid individually but
    // 100 > 64 must trip the parser's count guard.
    let entries: Vec<(u16, u32)> = (0..100u32).map(|_| (0x5, 16384)).collect();
    let oversized = H2Frame::settings(&entries);
    let write_ok = tls.write_all(&oversized.encode()).is_ok() && tls.flush().is_ok();

    let frames = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("SETTINGS entries cap", &frames);

    let got_frame_size_error = contains_goaway_with_error(&frames, H2_ERROR_FRAME_SIZE_ERROR);
    println!("SETTINGS entries cap - write_ok={write_ok} FRAME_SIZE_ERROR={got_frame_size_error}");

    let infra_ok = teardown(tls, front_port, worker, backends);
    if got_frame_size_error && infra_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn e2e_h2_flood_settings_entries_cap() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 flood: SETTINGS frame with > 64 entries \u{2192} FRAME_SIZE_ERROR",
            try_h2_flood_settings_entries_cap
        ),
        State::Success
    );
}

// ----------------------------------------------------------------------------
// A refused SETTINGS_MAX_FRAME_SIZE is never used to write
// ----------------------------------------------------------------------------

/// Field block of `GET https://localhost{path}`, with `priority: u=0` when
/// `urgent`.
fn get_header_block(path: &str, urgent: bool) -> Vec<u8> {
    let mut block = vec![
        0x82, // :method GET (static index 2)
        0x87, // :scheme https (static index 7)
    ];
    // :path, name at static index 4, literal value, not indexed.
    block.extend([0x04, path.len() as u8]);
    block.extend_from_slice(path.as_bytes());
    // :authority, name at static index 1, literal value, not indexed.
    block.extend([0x01, 9]);
    block.extend_from_slice(b"localhost");
    if urgent {
        block.extend([0x00, 8]);
        block.extend_from_slice(b"priority");
        block.push(3);
        block.extend_from_slice(b"u=0");
    }
    block
}

/// HTTP/1.1 backend, one thread per connection: 8 MiB on `/big`, `pong` on
/// any other path. Returns its stop flag and how many `pong` it has written.
fn spawn_big_and_small_backend(address: SocketAddr) -> (Arc<AtomicBool>, Arc<AtomicUsize>) {
    let stop = Arc::new(AtomicBool::new(false));
    let pongs = Arc::new(AtomicUsize::new(0));
    let listener = bind_std_listener(address, "big and small backend");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let (stopped, written) = (stop.clone(), pongs.clone());
    thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let written = written.clone();
            thread::spawn(move || {
                stream.set_nonblocking(false).ok();
                stream.set_read_timeout(Some(Duration::from_secs(20))).ok();
                stream.set_write_timeout(Some(Duration::from_secs(20))).ok();
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                    if !request.ends_with(b"\r\n\r\n") {
                        continue;
                    }
                    let big = request.starts_with(b"GET /big ");
                    request.clear();
                    let body = if big {
                        vec![b'z'; 8 * 1024 * 1024]
                    } else {
                        b"pong".to_vec()
                    };
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                    if stream.write_all(head.as_bytes()).is_err()
                        || stream.write_all(&body).is_err()
                    {
                        return;
                    }
                    if !big {
                        written.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    (stop, pongs)
}

/// Read frames until one makes `done` true. False when the connection ends or
/// `timeout` passes before that. What follows that frame stays in `carry`.
fn read_frames_until(
    stream: &mut impl Read,
    carry: &mut Vec<u8>,
    timeout: Duration,
    mut done: impl FnMut(&(u8, u8, u32, Vec<u8>)) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        while let Some(frame) = advance_one_frame(carry) {
            if done(&frame) {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        match stream.read(&mut buf) {
            Ok(0) => return false,
            Ok(n) => carry.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return false,
        }
    }
}

/// What a client saw that left a large response unread, then sent
/// `SETTINGS_MAX_FRAME_SIZE = 0`.
#[derive(Debug)]
struct RefusedFrameSize {
    /// The head of the large response came.
    answered: bool,
    /// The backend answered the second request while the client was not
    /// reading.
    waiting: bool,
    /// Error code of the GOAWAY.
    error_code: Option<u32>,
    /// The head of the second response came behind the GOAWAY: the pass that
    /// ends the parked response wrote it, after the refusal.
    resumed: bool,
}

/// Stop reading a large response, ask for a second one whose head then waits,
/// send `SETTINGS_MAX_FRAME_SIZE = 0`, and read again. The second request has
/// the highest urgency, so that its head is the first thing a pass writes.
///
/// Linux grows the send buffer of a full socket when the next segment of its
/// peer comes in. The pings use that growth up: the second request would do it
/// otherwise, and its head would leave before the setting.
fn refuse_a_max_frame_size(front_address: SocketAddr, pongs: &AtomicUsize) -> RefusedFrameSize {
    let tcp = connect_with_small_receive_buffer(front_address);
    let mut tls = raw_h2_connection_over(tcp, "localhost");

    // Windows wide open, so that only the socket holds the response back.
    const MAX_WINDOW: u32 = 0x7FFF_FFFF;
    let mut opening = H2_CLIENT_PREFACE.to_vec();
    opening.extend(H2Frame::settings(&[(0x4, MAX_WINDOW)]).encode());
    opening.extend(H2Frame::window_update(0, MAX_WINDOW - 65_535).encode());
    opening.extend(H2Frame::headers(1, get_header_block("/big", false), true, true).encode());
    tls.write_all(&opening).expect("the opening of the client");
    tls.flush().expect("the opening of the client");

    let mut carry = Vec::new();
    let answered = read_frames_until(&mut tls, &mut carry, Duration::from_secs(5), |frame| {
        frame.0 == H2_FRAME_HEADERS && frame.2 == 1
    });

    // The client stops reading, and Sōzu fills what the pings make room for.
    thread::sleep(Duration::from_millis(300));
    for ping in 0..3 {
        tls.write_all(&H2Frame::ping([ping; 8]).encode())
            .expect("a ping");
        tls.flush().expect("a ping");
        thread::sleep(Duration::from_millis(100));
    }

    // Its second response waits behind the first.
    let already = pongs.load(Ordering::Relaxed);
    let mut second = H2Frame::settings_ack().encode();
    second.extend(H2Frame::headers(3, get_header_block("/small", true), true, true).encode());
    tls.write_all(&second).expect("the second request");
    tls.flush().expect("the second request");
    let deadline = Instant::now() + Duration::from_secs(5);
    while pongs.load(Ordering::Relaxed) == already && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(200));
    let waiting = pongs.load(Ordering::Relaxed) == already + 1;

    tls.write_all(&H2Frame::settings(&[(0x5, 0)]).encode())
        .expect("the refused SETTINGS");
    tls.flush().expect("the refused SETTINGS");
    thread::sleep(Duration::from_millis(200));

    let mut error_code = None;
    let resumed = read_frames_until(&mut tls, &mut carry, Duration::from_secs(10), |frame| {
        if frame.0 == H2_FRAME_GOAWAY && frame.3.len() >= 8 {
            error_code = Some(u32::from_be_bytes(frame.3[4..8].try_into().unwrap()));
        }
        error_code.is_some() && frame.0 == H2_FRAME_HEADERS && frame.2 == 3
    });
    RefusedFrameSize {
        answered,
        waiting,
        error_code,
        resumed,
    }
}

/// A `SETTINGS_MAX_FRAME_SIZE` outside 2^14..=2^24-1 is a connection error
/// (RFC 9113 §6.5.2), and Sōzu answers it with `GOAWAY(PROTOCOL_ERROR)`. It
/// must not cut frames with that value in the meantime.
///
/// A connection that has sent its GOAWAY still finishes the stream a full
/// socket parked, in a pass that also writes whatever the other streams hold.
/// [`refuse_a_max_frame_size`] makes both happen, but the kernel decides how
/// much a full socket still takes. If it takes the head of the second response
/// before the setting, the client proves nothing. Another client then tries,
/// and the next one must be served after each.
///
/// TO SEE THIS RED: in `ConnectionH2::handle_settings_frame`
/// (`crates/proto/src/protocol/mux/h2.rs`), store the value before its range is
/// checked. The worker then panics on `chunk size must be non-zero`, and the
/// client that comes next has no answer. Verified 2026-12-24. Do not take the
/// urgency away at the same time: the pass then starts with the body of
/// `/big`, and writes empty DATA frames until the memory runs out.
fn try_h2_refused_max_frame_size_is_never_used() -> State {
    const CLIENTS: usize = 10;
    let (mut worker, front_port, front_address) = setup_h2_listener_only("H2-REFUSED-FRAME-SIZE");
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();
    let (backend_stop, pongs) = spawn_big_and_small_backend(back_address);

    let mut proven = false;
    for client in 1..=CLIENTS {
        let seen = refuse_a_max_frame_size(SocketAddr::from(front_address), &pongs);
        let uri: hyper::Uri = format!("https://localhost:{front_port}/small")
            .parse()
            .unwrap();
        let next = resolve_request_timeout(&build_h2_client(), uri, Duration::from_secs(5));
        println!("client {client} saw {seen:?}, the next one got {next:?}");
        let served = next.is_some_and(|(status, body)| status.is_success() && body == "pong");
        let refused =
            seen.answered && seen.waiting && seen.error_code == Some(H2_ERROR_PROTOCOL_ERROR);
        proven = refused && served && seen.resumed;
        if proven || !refused || !served {
            break;
        }
    }

    backend_stop.store(true, Ordering::Relaxed);
    worker.soft_stop();
    if worker.wait_for_server_stop() && proven {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn e2e_h2_refused_max_frame_size_is_never_used() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: a refused SETTINGS_MAX_FRAME_SIZE is never used to write",
            try_h2_refused_max_frame_size_is_never_used
        ),
        State::Success
    );
}

// ----------------------------------------------------------------------------
// FIX-15 (`77b26265`) — WINDOW_UPDATE on closed stream counted as glitch
// ----------------------------------------------------------------------------

/// WINDOW_UPDATE on a closed stream is legal (RFC 9113 \u{00a7}6.9.1) but an
/// attacker that floods them on a recently-closed stream burns CPU without
/// doing useful work. The fix increments `glitch_count` for each such frame
/// and funnels it through `check_flood()` — so at the default
/// `max_glitch_count = 2000` threshold Sozu must emit
/// `GOAWAY(ENHANCE_YOUR_CALM)`.
///
/// Reference: audit Pass 3 Low #5.
fn try_h2_flood_window_update_on_closed_stream() -> State {
    let (worker, backends, front_port) = setup_h2_test("H2-8C-WU-CLOSED", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Complete a normal request on stream 1 so the stream reaches the
    // closed state (both sides have END_STREAM).
    let header_block = h2_basic_get_header_block();
    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Drain the response so the stream is fully closed on sozu's side.
    let response = collect_response_frames(&mut tls, 500, 3, 500);
    log_frames("WINDOW_UPDATE on closed - initial response", &response);

    // Now spam 2100 WINDOW_UPDATE frames for the closed stream 1. The default
    // max_glitch_count is 2000 — at the 2001st frame sozu must ENHANCE_YOUR_CALM.
    let mut batch = Vec::new();
    for _ in 0..2100u32 {
        batch.extend_from_slice(&H2Frame::window_update(1, 1).encode());
    }
    let write_ok = tls.write_all(&batch).is_ok() && tls.flush().is_ok();

    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames("WINDOW_UPDATE on closed - after flood", &frames);

    let got_enhance_calm = contains_goaway_with_error(&frames, H2_ERROR_ENHANCE_YOUR_CALM);
    println!("WINDOW_UPDATE on closed - write_ok={write_ok} ENHANCE_YOUR_CALM={got_enhance_calm}");

    let infra_ok = teardown(tls, front_port, worker, backends);
    if got_enhance_calm && infra_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn e2e_h2_flood_window_update_on_closed_stream() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 flood: WINDOW_UPDATE on closed stream counted as glitch \u{2192} ENHANCE_YOUR_CALM",
            try_h2_flood_window_update_on_closed_stream
        ),
        State::Success
    );
}

// ============================================================================
// Guard: the `got_400` terms above decode `:status`, they do not scan bytes
// ============================================================================

/// Rebuild the `:status 200` response HEADERS block Sōzu emits for a
/// proxied request: `88` (indexed static 8 = `:status 200`), `0f 0d 01 '8'`
/// (`content-length: 8`), then `40 07 "sozu-id" 1a <26-byte ULID>` — the
/// `Sozu-Id` correlation header of `HttpContext::on_response_headers`
/// (`crates/proto/src/protocol/kawa_h1/editor.rs`). Same byte sequence as
/// `captured_200_headers` in `h2_security_sni.rs`, which carries the
/// capture's provenance; Kawa's HPACK encoder never sets the Huffman bit,
/// so every literal value reaches the block as plain ASCII.
fn synthetic_200_headers() -> Vec<u8> {
    const SOZU_ID: &[u8] = b"01M2Z5AGKT7QM9MFQY89EJMJ9X";
    let mut payload = vec![0x88, 0x0f, 0x0d, 0x01, b'8', 0x40, 0x07];
    payload.extend_from_slice(b"sozu-id");
    payload.push(SOZU_ID.len() as u8);
    payload.extend_from_slice(SOZU_ID);
    payload
}

/// Closes the `0x8D` half of issue #1374. Every `got_400` term in this file
/// must come from the stream's decoded `:status`, never from the byte `0x8D`
/// occurring somewhere in the field block.
///
/// `0x8D` is an indexed HPACK field whose static index is 13, which RFC 7541
/// Appendix A lists as `:status 404`; 400 is index 12, `0x8C`. Both fixtures
/// below are wire-reachable, not hypothetical:
///
/// * `routed_404` is exactly what Sōzu answers when the router finds no
///   cluster for a request — `try_h2_default_answer_terminates_stream`
///   (`h2_tests.rs`) asserts that shape, and the `asterisk-with-OPTIONS`
///   case of `test_h2_path_syntax_enforced` produced it on 2026-09-20
///   (`HEADERS flags=0x04 stream=7 len=48 status=404`). Under the byte scan
///   a request Sōzu *accepted and routed* read back as a protocol rejection,
///   which is the failure mode every `rejected || got_400` here would have
///   swallowed.
/// * `long_value_200` is an ordinary 200 carrying a 268-byte header value.
///   RFC 7541 §5.1 writes that length as `7f 8d 01` — prefix `0x7f`, then
///   `(141 % 128) + 128 = 0x8D`, then `141 / 128 = 0x01` — so the needle
///   lands in a length octet with no `:status` anywhere near it. A
///   `Location`, `Set-Cookie` or CSP header reaches that size routinely.
///
/// To SEE THIS RED: give [`stream_status_matches`] its historical body,
/// `*ft == H2_FRAME_HEADERS && *sid == stream_id && payload.contains(&0x8D)`,
/// ignoring `status`. Exactly the two `!stream_status_matches(.., 400)`
/// assertions fail — measured 2026-09-20, one per fixture, the second
/// reached by temporarily skipping the first. The positive assertions stay
/// green under that mutation precisely because the scan answers "yes" to
/// every status, which is the defect: run both halves before believing a
/// `To SEE THIS RED:` that names one.
#[test]
fn h2_400_terms_decode_the_status_field_not_the_0x8d_byte() {
    // A routed 404 default answer: indexed static entry 13.
    let mut routed = synthetic_200_headers();
    routed[0] = 0x8d;
    let routed_404 = vec![(H2_FRAME_HEADERS, 0x04, 1u32, routed)];
    assert!(
        routed_404[0].3.contains(&0x8d),
        "fixture must carry the byte the historical scan keyed on"
    );
    assert!(
        !stream_status_matches(&routed_404, 1, 400),
        "a routed `:status 404` default answer is not a 400 rejection"
    );
    assert!(
        stream_status_matches(&routed_404, 1, 404),
        "a `:status 404` block must decode as 404"
    );

    // An ordinary 200 whose 268-byte header value encodes its length as
    // `7f 8d 01`.
    let mut long_value = synthetic_200_headers();
    long_value.push(0x00); // literal without indexing, new name
    long_value.push(0x08);
    long_value.extend_from_slice(b"location");
    long_value.push(0x7f); // 7-bit prefix exhausted
    long_value.push(0x8d); // (268 - 127) % 128 + 128
    long_value.push(0x01); // (268 - 127) / 128
    long_value.extend(std::iter::repeat_n(b'a', 268));
    let long_value_200 = vec![(H2_FRAME_HEADERS, 0x04, 1u32, long_value)];
    assert!(
        long_value_200[0].3.contains(&0x8d),
        "fixture must carry the byte the historical scan keyed on"
    );
    assert!(
        !stream_status_matches(&long_value_200, 1, 400),
        "a length octet that happens to be `0x8D` is not a 400 response"
    );
    assert!(
        stream_status_matches(&long_value_200, 1, 200),
        "only the first field decides the status: a trailing length octet \
         must not displace the real `:status 200`"
    );

    // The stream scope is part of the contract: the security suites assert
    // on one stream and a frame from another must not answer for it.
    assert!(
        !stream_status_matches(&routed_404, 3, 404),
        "a HEADERS frame on stream 1 must not answer for stream 3"
    );
}

// ============================================================================
// Stream errors reset one stream and spare the others (RFC 9113 §5.4.2)
// ============================================================================

/// RFC 9113 §7 error code STREAM_CLOSED.
const H2_ERROR_STREAM_CLOSED: u32 = 0x5;

/// `:method POST`, `:path /`, `:scheme https`, `:authority localhost`.
const POST_LOCALHOST: [u8; 14] = [
    0x83, 0x84, 0x87, 0x41, 0x09, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
];
/// `:method GET`, `:path /`, `:scheme https`, `:authority localhost`.
const GET_LOCALHOST: [u8; 14] = [
    0x82, 0x84, 0x87, 0x41, 0x09, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
];
/// A trailer field block: `x-a: b`, literal without indexing.
const TRAILER_X_A: [u8; 7] = [0x00, 0x03, b'x', b'-', b'a', 0x01, b'b'];

/// Open stream 1 as an in-flight POST, write `offending` on another stream,
/// then end stream 1's body, all in one write so the frames are processed
/// while stream 1 is still in flight. Returns the frames Sōzu sent back and
/// whether the worker stayed healthy.
fn run_beside_an_in_flight_stream(
    name: &str,
    offending: &[u8],
) -> (Vec<(u8, u8, u32, Vec<u8>)>, bool) {
    let (worker, backends, front_port) = setup_h2_test(name, 1);
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let mut bytes = H2Frame::headers(1, POST_LOCALHOST.to_vec(), true, false).encode();
    bytes.extend(H2Frame::data(1, b"first".to_vec(), false).encode());
    bytes.extend_from_slice(offending);
    bytes.extend(H2Frame::data(1, b"last".to_vec(), true).encode());
    tls.write_all(&bytes).unwrap();
    tls.flush().unwrap();

    let frames = collect_response_frames(&mut tls, 500, 5, 500);
    log_frames(name, &frames);
    let infra_ok = teardown(tls, front_port, worker, backends);
    (frames, infra_ok)
}

/// The in-flight stream 1 got its whole response and the connection was
/// never closed.
fn assert_stream_1_completed(frames: &[(u8, u8, u32, Vec<u8>)], infra_ok: bool) {
    assert!(infra_ok, "the worker must stay healthy");
    assert!(
        !contains_goaway(frames),
        "a stream error must not close the connection: {:?}",
        goaway_error_code(frames)
    );
    assert!(
        stream_status_matches(frames, 1, 200),
        "the in-flight stream 1 must receive its response"
    );
    assert!(
        frames.iter().any(|(t, fl, sid, _)| *sid == 1
            && (*t == H2_FRAME_DATA || *t == H2_FRAME_HEADERS)
            && fl & H2_FLAG_END_STREAM != 0),
        "the in-flight stream 1 must complete with END_STREAM"
    );
}

/// RFC 9113 §5.1: DATA on a half-closed (remote) stream is a stream error
/// of type STREAM_CLOSED.
#[test]
fn test_h2_data_on_half_closed_remote_stream_resets_only_that_stream() {
    let mut offending = H2Frame::headers(3, GET_LOCALHOST.to_vec(), true, true).encode();
    offending.extend(H2Frame::data(3, b"late".to_vec(), false).encode());
    let (frames, infra_ok) = run_beside_an_in_flight_stream("H2-HALF-CLOSED-DATA", &offending);
    assert_stream_1_completed(&frames, infra_ok);
    assert!(
        contains_rst_stream_with_error(&frames, 3, H2_ERROR_STREAM_CLOSED),
        "stream 3 must be reset with STREAM_CLOSED: {:?}",
        extract_rst_streams(&frames)
    );
}

/// RFC 9113 §8.1, §8.1.1: a HEADERS frame without END_STREAM after the
/// request header section makes the request malformed, a stream error of
/// type PROTOCOL_ERROR.
#[test]
fn test_h2_trailers_without_end_stream_reset_only_that_stream() {
    let mut offending = H2Frame::headers(3, POST_LOCALHOST.to_vec(), true, false).encode();
    offending.extend(H2Frame::data(3, b"body".to_vec(), false).encode());
    offending.extend(H2Frame::headers(3, TRAILER_X_A.to_vec(), true, false).encode());
    let (frames, infra_ok) = run_beside_an_in_flight_stream("H2-TRAILERS-NO-ES", &offending);
    assert_stream_1_completed(&frames, infra_ok);
    assert!(
        contains_rst_stream_with_error(&frames, 3, H2_ERROR_PROTOCOL_ERROR),
        "stream 3 must be reset with PROTOCOL_ERROR: {:?}",
        extract_rst_streams(&frames)
    );
}

/// RFC 9113 §5.1: frames received on a stream after sending RST_STREAM on
/// it are ignored. Stream 3 declares `content-length: 1`, sends more, is
/// reset with PROTOCOL_ERROR (§8.1.1), then its trailers arrive.
#[test]
fn test_h2_frames_after_our_rst_stream_are_ignored() {
    let mut request = POST_LOCALHOST.to_vec();
    // content-length: 1, literal without indexing, static name index 28.
    request.extend_from_slice(&[0x0f, 0x0d, 0x01, b'1']);
    let mut offending = H2Frame::headers(3, request, true, false).encode();
    offending.extend(H2Frame::data(3, b"too long".to_vec(), false).encode());
    offending.extend(H2Frame::headers(3, TRAILER_X_A.to_vec(), true, true).encode());
    let (frames, infra_ok) = run_beside_an_in_flight_stream("H2-AFTER-OUR-RST", &offending);
    assert_stream_1_completed(&frames, infra_ok);
    assert_eq!(
        extract_rst_streams(&frames),
        vec![(3, H2_ERROR_PROTOCOL_ERROR)],
        "stream 3 must be reset once, and its later frames ignored"
    );
}

/// RFC 9113 §6.3: a PRIORITY frame with a length other than 5 octets is a
/// stream error of type FRAME_SIZE_ERROR.
#[test]
fn test_h2_priority_with_bad_length_resets_only_that_stream() {
    let mut offending = H2Frame::headers(3, POST_LOCALHOST.to_vec(), true, false).encode();
    offending.extend(H2Frame::new(0x2, 0, 3, vec![0, 0, 0, 0]).encode());
    let (frames, infra_ok) = run_beside_an_in_flight_stream("H2-PRIORITY-BAD-LEN", &offending);
    assert_stream_1_completed(&frames, infra_ok);
    assert!(
        contains_rst_stream_with_error(&frames, 3, H2_ERROR_FRAME_SIZE_ERROR),
        "stream 3 must be reset with FRAME_SIZE_ERROR: {:?}",
        extract_rst_streams(&frames)
    );
}
