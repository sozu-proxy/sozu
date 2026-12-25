//! How an HTTP session ends when its client has said its last word, or one
//! word too many: a client that half-closed waits for one answer more, and a
//! client that pipelined a request behind the last one still reads the
//! response to that one. And what a client that reads late gets of a response
//! whose backend has left.

use std::{
    io::{Read, Write},
    net::{Shutdown, TcpStream},
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::proto::command::{Cluster, UpdateHttpsListenerConfig, request::RequestType};

use super::{
    h1_unsolicited_upgrade_tests::read_to_eof,
    h2_utils::{
        H2_FLAG_END_STREAM, H2_FRAME_DATA, H2Frame, contains_rst_stream, h2_handshake,
        h2_handshake_with_initial_window, parse_h2_frames, raw_h2_connection,
        setup_h2_listener_only, stream_status_matches,
    },
    interim_response_tests::{
        BUDGET, GET, accept, body_of, finish, frames_until, receive, request, setup_http,
    },
    tests::create_local_address,
};
use crate::{
    mock::raw_h2_response_backend::RawH2ResponseBackend,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

/// The client asks, then ends its stream, and its backend never answers. The
/// 504 that `back_timeout` brings is the last thing it can get: the connection
/// ends behind it. It used to stay for one `front_timeout`, 60 s here, since no
/// socket had anything to say any more.
///
/// The backend speaks HTTP/2: the connection of an HTTP/1.1 one ends with the
/// request, and that event closed the session.
///
/// TO SEE THIS RED: in `Mux::needs_ready_pass`
/// (`crates/lib/src/protocol/mux/mod.rs`), drop the clause on
/// `frontend_exchange_in_flight`.
fn try_a_504_ends_the_connection_of_a_half_closed_client() -> State {
    let (mut worker, port, front_address) = setup_h2_listener_only("HALF-CLOSED-504");
    let back = create_local_address();
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        http2: Some(true),
        ..Worker::default_cluster("cluster_0")
    }));
    worker.send_proxy_request_type(RequestType::UpdateHttpsListener(
        UpdateHttpsListenerConfig {
            address: front_address,
            back_timeout: Some(1),
            ..Default::default()
        },
    ));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back,
        None,
    )));
    worker.read_to_last();
    let backend = RawH2ResponseBackend::new(back);
    backend.set_no_head(true);
    backend.set_hold(4 * BUDGET);

    let mut tls = raw_h2_connection(([127, 0, 0, 1], port).into());
    h2_handshake(&mut tls);
    let get = H2Frame::headers(1, request(GET, "/mute"), true, true);
    tls.write_all(&get.encode()).expect("the client must ask");
    tls.flush().expect("the client must ask");
    let asked_at = Instant::now();
    tls.sock
        .shutdown(Shutdown::Write)
        .expect("the client must be able to half-close");
    let (data, ended) = read_to_eof(&mut tls, 2 * BUDGET);
    let kept_for = asked_at.elapsed();
    let frames = parse_h2_frames(&data);
    println!("the client received {frames:?}, ended: {ended} after {kept_for:?}");
    finish(
        worker,
        "the last answer to a half-closed client",
        &[
            ("the backend was asked", backend.connections_received() == 1),
            ("the answer", stream_status_matches(&frames, 1, 504)),
            ("the end", ended && kept_for < BUDGET),
        ],
    )
}

#[test]
fn test_a_504_ends_the_connection_of_a_half_closed_client() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H2: a client that half-closed, and a backend that never answers",
            try_a_504_ends_the_connection_of_a_half_closed_client
        ),
        State::Success
    );
}

/// The client asks for a connection that closes, and sends one request more.
/// That request gets no answer, but the response to the last one comes whole:
/// a close with unread bytes in the socket is a reset, which destroys what the
/// client has not received yet (RFC 9112 §9.6).
///
/// TO SEE THIS RED: in `ConnectionH1::handle_write`
/// (`crates/lib/src/protocol/mux/h1.rs`), drop `pipelining`.
fn try_a_request_behind_the_last_one_does_not_cut_its_response() -> State {
    /// More than the sockets hold: a part is in the send buffer of Sōzu when
    /// it closes.
    const BODY: usize = 1024 * 1024;

    let (worker, mut backend, front) = setup_http("PIPELINED-BEHIND-LAST");
    let mut client = TcpStream::connect(front).expect("connect to sozu");
    client.set_read_timeout(Some(BUDGET)).unwrap();
    let last = "GET /last HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    client.write_all(last.as_bytes()).unwrap();
    let asked = accept(&mut backend, 0) && receive(&mut backend, 0, "/last", BUDGET);
    let behind = "GET /behind HTTP/1.1\r\nHost: localhost\r\n\r\n";
    client.write_all(behind.as_bytes()).unwrap();

    let mut upstream = backend
        .clients
        .remove(&0)
        .expect("the backend holds the connection of the request");
    let responder = thread::spawn(move || {
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {BODY}\r\n\r\n");
        upstream.set_write_timeout(Some(BUDGET))?;
        upstream.write_all(head.as_bytes())?;
        upstream.write_all(&vec![b'x'; BODY])
    });
    // A client that reads late, and slower than Sōzu writes.
    thread::sleep(Duration::from_millis(300));
    let mut received = Vec::new();
    let mut buffer = [0; 16 * 1024];
    let end = loop {
        match client.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(size) => received.extend_from_slice(&buffer[..size]),
            Err(error) => break Err(error),
        }
        thread::sleep(Duration::from_millis(1));
    };
    let served = responder.join().expect("the backend must not panic");
    let head_end = received
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map_or(received.len(), |at| at + 4);
    let body = &received[head_end..];
    println!("served: {served:?}, {} octets, end: {end:?}", body.len());
    finish(
        worker,
        "a request behind the last one",
        &[
            ("the backend got the last request", asked),
            (
                "the client got its head",
                received.starts_with(b"HTTP/1.1 200"),
            ),
            (
                "the client got the whole body",
                body.len() == BODY && body.iter().all(|&byte| byte == b'x'),
            ),
            ("the connection ends without a reset", end.is_ok()),
        ],
    )
}

#[test]
fn test_a_request_behind_the_last_one_does_not_cut_its_response() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H1->H1: a request pipelined behind the last one of its connection",
            try_a_request_behind_the_last_one_does_not_cut_its_response
        ),
        State::Success
    );
}

/// An HTTP/2 backend answers and closes its connection, and only then does the
/// client open its window. The client gets the whole response: what had no room
/// in the buffer of its stream has waited in the socket of the backend. Sōzu
/// used to close that socket with the response in it, and the client got the
/// start of the body, then a reset.
///
/// TO SEE THIS RED: in `Connection::has_buffer_pressure`
/// (`crates/lib/src/protocol/mux/connection.rs`), answer `false` for HTTP/2.
fn try_a_late_client_gets_the_response_of_an_h2_backend_that_left() -> State {
    /// More than Sōzu keeps for a stream, less than the window it gives a backend.
    const BODY: usize = 56 * 1024;

    let (mut worker, port, _) = setup_h2_listener_only("LATE-CLIENT-BACKEND-LEFT");
    let back = create_local_address();
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        http2: Some(true),
        ..Worker::default_cluster("cluster_0")
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back,
        None,
    )));
    worker.read_to_last();
    let backend = RawH2ResponseBackend::new(back);
    backend.set_body_with_delay(vec![b'x'; BODY], Duration::ZERO);
    // It reads what Sōzu sends meanwhile: closing over unread bytes is a reset.
    backend.set_hold(Duration::from_millis(100));

    let mut tls = raw_h2_connection(([127, 0, 0, 1], port).into());
    h2_handshake_with_initial_window(&mut tls, 0);
    let get = H2Frame::headers(1, request(GET, "/late"), true, true);
    tls.write_all(&get.encode()).expect("the client must ask");
    tls.flush().expect("the client must ask");
    let deadline = Instant::now() + BUDGET;
    while backend.connections_closed() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let left = backend.connections_closed() == 1;
    // For Sōzu to see that it left.
    thread::sleep(Duration::from_millis(200));
    let window = H2Frame::window_update(1, BODY as u32);
    tls.write_all(&window.encode())
        .expect("the client must read");
    tls.flush().expect("the client must read");
    let ended = |frames: &[(u8, u8, u32, Vec<u8>)]| {
        frames
            .iter()
            .any(|(kind, flags, _, _)| *kind == H2_FRAME_DATA && flags & H2_FLAG_END_STREAM != 0)
    };
    let frames = frames_until(&mut tls, &|frames| {
        ended(frames) || contains_rst_stream(frames)
    });
    let body = body_of(&frames, 1);
    println!(
        "the client got {} octets, ended: {}",
        body.len(),
        ended(&frames)
    );
    finish(
        worker,
        "a client that reads late, and a backend that left",
        &[
            ("the backend left", left),
            ("the head", stream_status_matches(&frames, 1, 200)),
            ("the whole body", body == "x".repeat(BODY)),
            ("its end", ended(&frames) && !contains_rst_stream(&frames)),
        ],
    )
}

#[test]
fn test_a_late_client_gets_the_response_of_an_h2_backend_that_left() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2->H2: a client that reads late, and a backend that left",
            try_a_late_client_gets_the_response_of_an_h2_backend_that_left
        ),
        State::Success
    );
}
