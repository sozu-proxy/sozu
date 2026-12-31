//! How an HTTP session ends when its client has said its last word, or one
//! word too many: a client that half-closed waits for one answer more, and a
//! client that pipelined a request behind the last one still reads the
//! response to that one. A client whose TLS connection broke waits for nothing,
//! and one that said goodbye over TLS only for what it is still owed.
//! And what a client that reads late gets of a response whose backend has left,
//! and what the backend of a request that got a 504 hears of it.

use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use rustls::AlertDescription;
use sozu_command_lib::proto::command::{Cluster, UpdateHttpsListenerConfig, request::RequestType};

use super::{
    h1_unsolicited_upgrade_tests::read_to_eof,
    h2_utils::{
        H2_FLAG_END_STREAM, H2_FRAME_DATA, H2Frame, contains_rst_stream, finish_tls_handshake,
        h2_handshake, h2_handshake_with_initial_window, parse_h2_frames, raw_h2_connection,
        setup_h2_listener_only, stream_status_matches,
    },
    interim_response_tests::{
        BUDGET, GET, POST, TlsStream, accept, body_of, finish, frames_until, receive, request,
        send, setup, setup_http,
    },
    tests::create_local_address,
};
use crate::{
    mock::{https_client::Verifier, raw_h2_response_backend::RawH2ResponseBackend},
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

/// A worker that answers 504 a second after an HTTP/2 backend took a request,
/// since that one never answers.
fn setup_mute_h2_backend(name: &str) -> (Worker, u16, RawH2ResponseBackend) {
    let (mut worker, port, front_address) = setup_h2_listener_only(name);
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
    (worker, port, backend)
}

/// The client asks, then ends its stream, and its backend never answers. The
/// 504 that `back_timeout` brings is the last thing it can get: the connection
/// ends behind it. It used to stay for one `front_timeout`, 60 s here, since no
/// socket had anything to say any more.
///
/// The backend speaks HTTP/2: the connection of an HTTP/1.1 one ends with the
/// request, and that event closed the session.
///
/// TO SEE THIS RED: in `Mux::needs_ready_pass`
/// (`crates/proto/src/protocol/mux/mod.rs`), drop the clause on
/// `frontend_exchange_in_flight`.
fn try_a_504_ends_the_connection_of_a_half_closed_client() -> State {
    let (worker, port, backend) = setup_mute_h2_backend("HALF-CLOSED-504");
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

/// The backend of a request that got a 504 is told at once that nobody waits for
/// its answer any more, although the client says nothing behind its request. It
/// used to work on until the client spoke or left.
///
/// TO SEE THIS RED: in `Mux::needs_ready_pass`
/// (`crates/proto/src/protocol/mux/mod.rs`), drop the clause on
/// `has_backend_to_write`.
fn try_a_504_tells_an_h2_backend_that_its_request_is_over() -> State {
    let (worker, port, backend) = setup_mute_h2_backend("TOLD-BEHIND-504");
    let mut tls = raw_h2_connection(([127, 0, 0, 1], port).into());
    h2_handshake(&mut tls);
    let get = H2Frame::headers(1, request(GET, "/mute"), true, true);
    tls.write_all(&get.encode()).expect("the client must ask");
    tls.flush().expect("the client must ask");
    let frames = frames_until(&mut tls, &|frames| stream_status_matches(frames, 1, 504));
    let deadline = Instant::now() + BUDGET;
    while backend.resets_received() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    finish(
        worker,
        "the backend of a request that got a 504",
        &[
            ("the answer", stream_status_matches(&frames, 1, 504)),
            ("the backend is told", backend.resets_received() == 1),
        ],
    )
}

#[test]
fn test_a_504_tells_an_h2_backend_that_its_request_is_over() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H2: a backend that never answers, and a client that waits in silence",
            try_a_504_tells_an_h2_backend_that_its_request_is_over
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
/// (`crates/proto/src/protocol/mux/h1.rs`), drop `pipelining`.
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
/// (`crates/proto/src/protocol/mux/connection.rs`), answer `false` for HTTP/2.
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

/// A client of the HTTPS listener at `front`, past its handshake, that speaks `protocol`.
fn tls_client(front: SocketAddr, protocol: &str) -> TlsStream {
    let mut config = crate::crypto::client_config_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![protocol.as_bytes().to_vec()];
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let connection = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    let socket = TcpStream::connect(front).expect("connect to sozu");
    // `h2_handshake` acknowledges the settings of Sōzu once a read has timed out.
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut client = rustls::StreamOwned::new(connection, socket);
    finish_tls_handshake(&mut client).expect("the handshake must complete");
    client
}

/// The alert that ends what `client` reads, if one does.
fn alert_to(client: &mut TlsStream) -> Option<AlertDescription> {
    let error = io::copy(client, &mut io::sink()).err()?;
    match error.get_ref()?.downcast_ref()? {
        rustls::Error::AlertReceived(alert) => Some(*alert),
        _ => None,
    }
}

/// The TLS connection of a client breaks in the middle of an upload: what comes next is no
/// record, or the client received something like that itself, and says so with a fatal
/// alert. Nothing more can pass in either direction (RFC 8446 §6.2), so the session ends at
/// once, and the request with it. It used to stay for one `front_timeout`, 60 s here, and
/// for two over HTTP/2. Over HTTP/1.1 the client was not told either.
///
/// TO SEE THIS RED: drop the check on `SocketResult::Error` from
/// `ConnectionH1::handle_read` (`crates/proto/src/protocol/mux/h1.rs`) for a client that
/// speaks HTTP/1.1, and from `ConnectionH2::handle_read`
/// (`crates/proto/src/protocol/mux/h2.rs`) for the other one.
fn try_a_broken_tls_connection_ends_its_session() -> State {
    /// No record begins like this.
    const NOISE: [u8; 64] = [b'G'; 64];

    let (worker, mut backend, front) = setup("BROKEN-TLS");
    let mut checks = Vec::new();
    let cases = [(false, false), (false, true), (true, false), (true, true)];
    for (connection, (is_h2, client_complains)) in cases.into_iter().enumerate() {
        let mut client = tls_client(front, if is_h2 { "h2" } else { "http/1.1" });
        let upload = if is_h2 {
            h2_handshake(&mut client);
            let head = H2Frame::headers(1, request(POST, "/upload"), true, false);
            [head, H2Frame::data(1, b"half".to_vec(), false)]
                .map(|frame| frame.encode())
                .concat()
        } else {
            b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 8\r\n\r\nhalf".to_vec()
        };
        client.sock.set_read_timeout(Some(BUDGET)).unwrap();
        client.write_all(&upload).expect("the client must ask");
        client.flush().expect("the client must ask");
        let asked =
            accept(&mut backend, connection) && receive(&mut backend, connection, "half", BUDGET);

        if client_complains {
            let connection = &mut client.conn;
            connection.read_tls(&mut &NOISE[..]).expect("room for it");
            connection
                .process_new_packets()
                .expect_err("the client takes noise for a record");
            connection
                .write_tls(&mut client.sock)
                .expect("the alert must leave");
        } else {
            client.sock.write_all(&NOISE).expect("the noise must leave");
        }
        let broke_at = Instant::now();
        let told = client_complains || alert_to(&mut client) == Some(AlertDescription::DecodeError);
        let (_, ended) = read_to_eof(&mut client.sock, BUDGET);
        let kept_for = broke_at.elapsed();
        let released = backend
            .clients
            .get_mut(&connection)
            .is_some_and(|upstream| read_to_eof(upstream, BUDGET).1);
        println!(
            "HTTP/2: {is_h2}, the client complains: {client_complains}: told: {told}, \
             ended: {ended} after {kept_for:?}, backend released: {released}"
        );
        checks.extend([
            ("the backend was asked", asked),
            ("the client is told", told),
            ("its session ends", ended && kept_for < BUDGET),
            ("the request ends", released),
        ]);
    }
    finish(worker, "a broken TLS connection", &checks)
}

#[test]
fn test_a_broken_tls_connection_ends_its_session() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "TLS: a client whose connection breaks in the middle of an upload",
            try_a_broken_tls_connection_ends_its_session
        ),
        State::Success
    );
}

/// A client over TLS says with a `close_notify` that it sends nothing more, keeps its TCP
/// connection open, and waits for the `close_notify` of Sōzu (RFC 5246 §7.2.1, RFC 8446
/// §6.1). It gets that one at once when it is idle, and right behind the response when one
/// is still to come. The kernel saw nobody hang up, so both used to wait for a timeout:
/// `request_timeout` for the first, 10 s here, and `front_timeout` for the second, 60 s.
///
/// TO SEE THIS RED: drop `record_close_notify` from `H1Shell::readable`
/// (`crates/proto/src/protocol/mux/h1.rs`) for a client that speaks HTTP/1.1, and from
/// `H2Shell::readable_inner` (`crates/proto/src/protocol/mux/h2.rs`) for the other one.
fn try_a_client_that_says_goodbye_over_tls_is_let_go_at_once() -> State {
    let (worker, mut backend, front) = setup("TLS-GOODBYE");
    let mut checks = Vec::new();
    for (connection, is_h2) in [false, true].into_iter().enumerate() {
        for waits in [false, true] {
            let mut client = tls_client(front, if is_h2 { "h2" } else { "http/1.1" });
            if is_h2 {
                h2_handshake(&mut client);
            }
            client.sock.set_read_timeout(Some(BUDGET)).unwrap();
            if waits {
                let head = match is_h2 {
                    true => H2Frame::headers(1, request(GET, "/"), true, true).encode(),
                    false => b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
                };
                client.write_all(&head).expect("the client must ask");
                client.flush().expect("the client must ask");
                let asked = accept(&mut backend, connection)
                    && receive(&mut backend, connection, "GET /", BUDGET);
                checks.push(("the backend was asked", asked));
            }

            client.conn.send_close_notify();
            client.flush().expect("the goodbye must leave");
            let said_at = Instant::now();
            if waits {
                // Sōzu reads the goodbye before the response comes.
                thread::sleep(Duration::from_millis(200));
                let response = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
                send(&mut backend, connection, response);
            }
            let mut answer = Vec::new();
            // Without a `close_notify` first, the end of the connection is an error.
            let heard = client.read_to_end(&mut answer).is_ok();
            let (_, ended) = read_to_eof(&mut client.sock, BUDGET);
            let kept_for = said_at.elapsed();
            let body = match is_h2 {
                true => body_of(&parse_h2_frames(&answer), 1).into_bytes(),
                false => answer.split_off(answer.len().saturating_sub(5)),
            };
            println!(
                "HTTP/2: {is_h2}, a response to come: {waits}: heard: {heard}, \
                 ended: {ended} after {kept_for:?}, body: {:?}",
                String::from_utf8_lossy(&body)
            );
            checks.extend([
                ("the response comes whole", !waits || body == b"hello"),
                ("the client is answered", heard),
                ("its session ends", ended && kept_for < BUDGET),
            ]);
        }
    }
    finish(worker, "a goodbye over TLS", &checks)
}

#[test]
fn test_a_client_that_says_goodbye_over_tls_is_let_go_at_once() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "TLS: a client that says goodbye and keeps its connection open",
            try_a_client_that_says_goodbye_over_tls_is_let_go_at_once
        ),
        State::Success
    );
}
