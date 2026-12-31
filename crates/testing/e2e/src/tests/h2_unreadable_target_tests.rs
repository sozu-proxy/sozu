//! End-to-end regression guard for an HTTP/2 request whose `:path` or
//! `:authority` is not UTF-8.
//!
//! The HTTP/2 request decoder (`handle_header` in
//! `crates/proto/src/protocol/mux/pkawa.rs`) accepts such bytes, and
//! `HttpContext::on_request_headers` (`crates/proto/src/protocol/kawa_h1/editor.rs`)
//! leaves the field unset when it cannot read it as UTF-8. The router then
//! has no authority or no path, and the mux answered that with a 503 and two
//! `ERROR` lines ("Malformed request in connect (should be caught at
//! parsing)", "unexpected RetrieveClusterError variant"), so any client
//! could raise the proxy's 5xx count and fill its error log at will. It is a
//! malformed request (RFC 9110 §15.5.1), now answered 400.
//!
//! Each request goes on its own HTTP/2 connection to a listener whose
//! `localhost` frontend routes `/` to one backend, which counts what it
//! receives:
//!
//! * a `:path` or an `:authority` holding a byte sequence that is not UTF-8
//!   is answered 400, and the backend receives nothing;
//! * the controls are unchanged: `/open` and `/café` (UTF-8 above 0x7F, which
//!   the router reads as opaque bytes) are answered 200.
//!
//! ## Test list
//! 1. [`test_h2_unreadable_path_or_authority_is_a_400`]

use std::{
    io::{Read, Write},
    net::SocketAddr,
    time::{Duration, Instant},
};

use sozu_command_lib::proto::command::request::RequestType;

use super::h2_utils::{
    H2_FRAME_GOAWAY, H2_FRAME_HEADERS, H2_FRAME_RST_STREAM, H2Frame, advance_one_frame,
    decode_status, h2_handshake, raw_h2_connection, setup_h2_listener_only, verify_sozu_alive,
};
use crate::{
    mock::{aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend},
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, tests::create_local_address},
};

type Frame = (u8, u8, u32, Vec<u8>);

/// How long one request may wait for its stream to be answered or reset.
const DEADLINE: Duration = Duration::from_secs(10);

/// A `GET` header block for `authority` and `path`. `:method GET` and
/// `:scheme https` come from the static table; `:authority` and `:path` are
/// literals without indexing on static names: no dynamic-table state and no
/// Huffman coding, so every byte reaches the decoder as written.
fn request_block(authority: &[u8], path: &[u8]) -> Vec<u8> {
    assert!(
        authority.len() < 0x7f && path.len() < 0x7f,
        "one-byte HPACK length only"
    );
    let mut block = vec![0x82, 0x87, 0x01, authority.len() as u8];
    block.extend_from_slice(authority);
    block.push(0x04);
    block.push(path.len() as u8);
    block.extend_from_slice(path);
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

fn try_h2_unreadable_path_or_authority_is_a_400() -> State {
    let (mut worker, front_port, front_address) = setup_h2_listener_only("H2-UNREADABLE-TARGET");
    let front: SocketAddr = front_address.into();

    let backend_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        backend_address,
        None,
    )));
    let mut backend = AsyncBackend::spawn_detached_backend(
        "BACKEND",
        backend_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );
    worker.read_to_last();

    // (label, :authority, :path, expected :status)
    let cases: [(&str, &[u8], &[u8], u16); 5] = [
        ("path, lone 0xFF", b"localhost", b"/\xff", 400),
        ("path, truncated UTF-8", b"localhost", b"/caf\xc3", 400),
        ("authority, lone 0xFF", b"local\xffhost", b"/open", 400),
        // Controls.
        (
            "path, UTF-8 above 0x7F",
            b"localhost",
            "/café".as_bytes(),
            200,
        ),
        ("plain request", b"localhost", b"/open", 200),
    ];
    let mut ok = true;
    for (label, authority, path, expected) in cases {
        let frames = exchange(front, request_block(authority, path));
        let status = status_of_stream_one(&frames);
        println!("{label}: status {status:?}, expected {expected}");
        if status != Some(expected) {
            ok = false;
        }
    }

    let still_alive = verify_sozu_alive(front_port);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let received = backend
        .stop_and_get_aggregator()
        .map(|aggregator| aggregator.requests_received);
    // Only the two controls reached the backend.
    println!("requests received: {received:?}; alive {still_alive}, stopped {stopped}");
    if ok && received == Some(2) && still_alive && stopped {
        State::Success
    } else {
        State::Fail
    }
}

/// TO SEE THIS RED: in the `Mux` default-answer dispatch
/// (`crates/proto/src/protocol/mux/mod.rs`), send the
/// `RetrieveClusterError::{NoMethod, NoHost, NoPath}` arm to a 503 again, as
/// the catch-all it replaces did. The three refused cases print
/// `status Some(503), expected 400` and the test fails.
#[test]
fn test_h2_unreadable_path_or_authority_is_a_400() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2: a :path or :authority that is not UTF-8 is a 400, not a 503 (RFC 9110 \u{00a7}15.5.1)",
            try_h2_unreadable_path_or_authority_is_a_400,
        ),
        State::Success
    );
}
