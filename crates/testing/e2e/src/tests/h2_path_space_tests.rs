//! End-to-end regression guard for a space (SP, 0x20) in an HTTP/2 `:path`.
//!
//! The HTTP/2 request decoder (`handle_header` in
//! `crates/proto/src/protocol/mux/pkawa.rs`) refused a `#` in `:path` but let a space
//! through. The router then matched the raw value, trailing space included,
//! and the HTTP/1.1 converter copied it between the two SPs of the backend
//! request line. `:path = "/private "` therefore missed an `EQUALS /private`
//! or a `REGEX_PATH ^/vault$` frontend carrying `required_auth`, fell back to
//! the open `/` frontend of the same host, and reached the backend as
//! `GET /private  HTTP/1.1` — which a backend that splits its request line on
//! whitespace (Node.js `http`, Python `http.server`) serves as `/private`,
//! without the credentials the protected frontend asks for.
//!
//! The test installs that layout — `/` open on `cluster_0`, `/private`
//! (`EQUALS`) and `^/vault$` (`REGEX_PATH`) with `required_auth` on a cluster
//! carrying Basic-auth credentials, all three `RulePosition::Tree` on
//! `localhost` — and sends each request on its own HTTP/2 connection:
//!
//! * a space anywhere in `:path` resets the stream with
//!   `RST_STREAM(PROTOCOL_ERROR)`, before routing, and neither backend
//!   receives anything;
//! * the controls are unchanged: `/private` and `/vault` answer 401 without
//!   credentials, `/private` answers 200 with them, and `/open` answers 200.
//!
//! Each backend counts what it received, so a request routed to the open
//! cluster is visible even if its answer were to look refused.
//!
//! ## Test list
//! 1. [`test_h2_space_in_path_is_refused_before_routing`]

use std::{
    io::{Read, Write},
    net::SocketAddr,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use sozu_command_lib::proto::command::{
    Cluster, PathRule, RequestHttpFrontend, RulePosition, request::RequestType,
};

use super::h2_utils::{
    H2_ERROR_PROTOCOL_ERROR, H2_FRAME_GOAWAY, H2_FRAME_HEADERS, H2_FRAME_RST_STREAM, H2Frame,
    advance_one_frame, decode_status, extract_rst_streams, h2_handshake, raw_h2_connection,
    setup_h2_listener_only, verify_sozu_alive,
};
use crate::{
    mock::{aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend},
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, tests::create_local_address},
};

type Frame = (u8, u8, u32, Vec<u8>);

/// The cluster of the two protected frontends. `cluster_0`, which
/// [`setup_h2_listener_only`] creates with an open `/` frontend, is the
/// catch-all a mismatched path falls back to.
const PROTECTED: &str = "protected";

/// How long one request may wait for its stream to be answered or reset.
const DEADLINE: Duration = Duration::from_secs(10);

/// A `GET` header block for `:authority localhost` and `path`, with an
/// optional `authorization` field. `:method GET` and `:scheme https` come
/// from the static table; `:authority` and `:path` are literals without
/// indexing on static names, and `authorization` a literal without indexing
/// with a new name: no dynamic-table state and no Huffman coding, so every
/// byte of `path` reaches the decoder as written.
fn request_block(path: &[u8], authorization: Option<&[u8]>) -> Vec<u8> {
    assert!(path.len() < 0x7f, "one-byte HPACK length only");
    let mut block = vec![0x82, 0x87, 0x01, 0x09];
    block.extend_from_slice(b"localhost");
    block.push(0x04);
    block.push(path.len() as u8);
    block.extend_from_slice(path);
    if let Some(value) = authorization {
        assert!(value.len() < 0x7f, "one-byte HPACK length only");
        block.push(0x00);
        block.push(b"authorization".len() as u8);
        block.extend_from_slice(b"authorization");
        block.push(value.len() as u8);
        block.extend_from_slice(value);
    }
    block
}

/// Send `block` as stream 1 of a fresh connection and read until that stream
/// is answered (HEADERS) or reset (RST_STREAM), the connection is closed
/// (GOAWAY or EOF), or [`DEADLINE`] passes.
fn exchange(front_address: SocketAddr, block: Vec<u8>) -> Vec<Frame> {
    let mut tls = raw_h2_connection(front_address);
    h2_handshake(&mut tls);
    tls.write_all(&H2Frame::headers(1, block, true, true).encode())
        .expect("the request HEADERS must be written");
    tls.flush().expect("the request HEADERS must be flushed");

    let deadline = Instant::now() + DEADLINE;
    let mut carry = Vec::new();
    let mut frames = Vec::new();
    let mut buf = [0u8; 16384];
    while Instant::now() < deadline {
        while let Some(frame) = advance_one_frame(&mut carry) {
            let decided = frame.0 == H2_FRAME_GOAWAY
                || (frame.2 == 1
                    && (frame.0 == H2_FRAME_HEADERS || frame.0 == H2_FRAME_RST_STREAM));
            frames.push(frame);
            if decided {
                return frames;
            }
        }
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => carry.extend_from_slice(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }
    }
    frames
}

/// The `:status` of the HEADERS answering stream 1, if any.
fn status_of_stream_one(frames: &[Frame]) -> Option<u16> {
    frames
        .iter()
        .find(|(kind, _, id, _)| *kind == H2_FRAME_HEADERS && *id == 1)
        .and_then(|(_, _, _, payload)| decode_status(payload))
}

fn try_h2_space_in_path_is_refused_before_routing() -> State {
    let (mut worker, front_port, front_address) = setup_h2_listener_only("H2-PATH-SPACE");
    let front: SocketAddr = front_address.clone().into();

    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        authorized_hashes: vec![
            sozu_command_lib::basic_auth::hash_password("admin", b"secret")
                .expect("a salted Basic-auth entry"),
        ],
        www_authenticate: Some("Basic realm=\"sozu\"".to_owned()),
        ..Worker::default_cluster(PROTECTED)
    }));
    for path in [
        PathRule::equals("/private"),
        PathRule::regex_path("^/vault$"),
    ] {
        worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
            path,
            required_auth: Some(true),
            position: RulePosition::Tree.into(),
            ..Worker::default_http_frontend(PROTECTED, front)
        }));
    }

    let open_address = create_local_address();
    let protected_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        open_address,
        None,
    )));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        PROTECTED,
        "protected-0",
        protected_address,
        None,
    )));
    let mut open_backend = AsyncBackend::spawn_detached_backend(
        "OPEN",
        open_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("open"),
    );
    let mut protected_backend = AsyncBackend::spawn_detached_backend(
        "PROTECTED",
        protected_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("protected"),
    );
    worker.read_to_last();

    let mut ok = true;

    // A space anywhere in `:path` resets the stream before routing.
    for path in [
        &b"/private "[..],
        b"/private  ",
        b"/vault ",
        b"/open /private",
    ] {
        let frames = exchange(front, request_block(path, None));
        let reset = extract_rst_streams(&frames)
            .iter()
            .any(|&(id, code)| id == 1 && code == H2_ERROR_PROTOCOL_ERROR);
        let status = status_of_stream_one(&frames);
        println!(
            ":path {:?} -> reset with PROTOCOL_ERROR: {reset}, status: {status:?}",
            String::from_utf8_lossy(path)
        );
        if !reset || status.is_some() {
            ok = false;
        }
    }

    // Controls: legitimate requests keep their answer.
    let credentials = format!("Basic {}", STANDARD.encode(b"admin:secret"));
    for (path, authorization, expected) in [
        (&b"/private"[..], None, 401),
        (b"/private", Some(credentials.as_bytes()), 200),
        (b"/vault", None, 401),
        (b"/open", None, 200),
    ] {
        let frames = exchange(front, request_block(path, authorization));
        let status = status_of_stream_one(&frames);
        println!(
            ":path {:?} (credentials: {}) -> status {status:?}, expected {expected}",
            String::from_utf8_lossy(path),
            authorization.is_some()
        );
        if status != Some(expected) {
            ok = false;
        }
    }

    let still_alive = verify_sozu_alive(front_port);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let open = open_backend
        .stop_and_get_aggregator()
        .map(|aggregator| aggregator.requests_received);
    let protected = protected_backend
        .stop_and_get_aggregator()
        .map(|aggregator| aggregator.requests_received);
    // Only the two served controls reached a backend: `/open` the open one,
    // `/private` with credentials the protected one.
    println!(
        "requests received: open {open:?}, protected {protected:?}; alive {still_alive}, stopped {stopped}"
    );
    if ok && open == Some(1) && protected == Some(1) && still_alive && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_space_in_path_is_refused_before_routing() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2 security: a space in :path is refused before routing (RFC 9113 \u{00a7}8.3.1)",
            try_h2_space_in_path_is_refused_before_routing,
        ),
        State::Success
    );
}
