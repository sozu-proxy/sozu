//! What an interim (1xx) response must not change for the exchange it belongs
//! to: it announces a final response, it is not one (RFC 9110 §15.2).
//!
//! Sōzu stores an interim head as a complete message, so every place that
//! asks "is the response complete?" has to ask "is it the final one?" too.
//! Most of the time the head leaves as soon as it is parsed and the question
//! never comes up. These tests hold it back with an HTTP/2 client that has
//! stopped reading ([`StalledClient`]), or make the session drain while it is
//! on its way.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    os::fd::RawFd,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, Cluster, ListenerType, PathRule, RequestHttpFrontend, SocketAddress,
        request::RequestType,
    },
};

use super::{
    h2_utils::{
        H2_CLIENT_PREFACE, H2_FLAG_ACK, H2_FRAME_DATA, H2_FRAME_GOAWAY, H2_FRAME_SETTINGS, H2Frame,
        connect_with_small_receive_buffer, contains_rst_stream, extract_rst_streams,
        grow_receive_buffer, h2_handshake, parse_h2_frames, raw_h2_connection, set_socket_buffer,
        setup_h2_listener_only, setup_h2_listener_with, stream_status_matches,
    },
    tests::create_local_address,
};
use crate::{
    mock::{
        client::Client, https_client::Verifier, raw_h2_response_backend::RawH2ResponseBackend,
        sync_backend::Backend as SyncBackend,
    },
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

pub(super) type TlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;
pub(super) type RawFrame = (u8, u8, u32, Vec<u8>);

const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 4;
const MAX_WINDOW: u32 = (1 << 31) - 1;
pub(super) const H2_ERROR_CANCEL: u32 = 8;
pub(super) const BUDGET: Duration = Duration::from_secs(5);
/// Long enough for Sōzu to act on what its peers just sent.
const SETTLE: Duration = Duration::from_millis(200);
const EARLY_HINTS: &str = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\n";

/// The header block of a request for `path` on `localhost`, `method` being
/// the static index of `GET` or `POST`.
pub(super) fn request(method: u8, path: &str) -> Vec<u8> {
    let mut block = vec![method, 0x04, path.len() as u8];
    block.extend_from_slice(path.as_bytes());
    block.extend_from_slice(b"\x87\x01\x09localhost");
    block
}
pub(super) const GET: u8 = 0x82;
pub(super) const POST: u8 = 0x83;

pub(super) fn accept(backend: &mut SyncBackend, connection: usize) -> bool {
    let deadline = Instant::now() + BUDGET;
    while !backend.accept(connection) {
        if Instant::now() >= deadline {
            return false;
        }
    }
    true
}

/// What the backend reads on `connection` within `budget`, once it holds
/// `needle`.
pub(super) fn receive(
    backend: &mut SyncBackend,
    connection: usize,
    needle: &str,
    budget: Duration,
) -> bool {
    let deadline = Instant::now() + budget;
    let mut received = String::new();
    while !received.contains(needle) {
        if Instant::now() >= deadline {
            return false;
        }
        received.push_str(&backend.receive(connection).unwrap_or_default());
    }
    true
}

pub(super) fn send(backend: &mut SyncBackend, connection: usize, bytes: impl Into<String>) {
    backend.set_response(bytes);
    backend.send(connection);
}

/// Reads frames until `done` holds, for [`BUDGET`] at most.
pub(super) fn frames_until(
    tls: &mut TlsStream,
    done: &dyn Fn(&[RawFrame]) -> bool,
) -> Vec<RawFrame> {
    tls.sock
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let deadline = Instant::now() + BUDGET;
    let mut data = Vec::new();
    let mut buffer = vec![0u8; 65_536];
    while Instant::now() < deadline {
        match tls.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => data.extend_from_slice(&buffer[..read]),
            Err(_) => {
                let frames = parse_h2_frames(&data);
                if done(&frames) {
                    return frames;
                }
            }
        }
    }
    parse_h2_frames(&data)
}

pub(super) fn body_of(frames: &[RawFrame], stream_id: u32) -> String {
    let body = frames
        .iter()
        .filter(|(kind, _, id, _)| *kind == H2_FRAME_DATA && *id == stream_id)
        .flat_map(|(_, _, _, payload)| payload.to_owned())
        .collect::<Vec<u8>>();
    String::from_utf8_lossy(&body).into_owned()
}

/// An HTTP/2 client that asked for a large file on stream 1 and stopped
/// reading. Its windows are wide open, so what holds the frontend back is the
/// socket: nothing else Sōzu queues for this client leaves until
/// [`Self::resume`].
struct StalledClient {
    tls: TlsStream,
}

impl StalledClient {
    /// A client that has asked for nothing yet.
    fn connect(front: SocketAddr) -> Self {
        let mut config = crate::crypto::client_config_builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Verifier))
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let connection = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
        let socket = connect_with_small_receive_buffer(front);
        socket.set_write_timeout(Some(BUDGET)).unwrap();
        let mut tls = rustls::StreamOwned::new(connection, socket);
        tls.write_all(H2_CLIENT_PREFACE).unwrap();
        tls.write_all(&H2Frame::settings(&[(SETTINGS_INITIAL_WINDOW_SIZE, MAX_WINDOW)]).encode())
            .unwrap();
        tls.write_all(&H2Frame::window_update(0, MAX_WINDOW - 65_535).encode())
            .unwrap();
        let mut client = Self { tls };
        frames_until(&mut client.tls, &|frames| !frames.is_empty());
        client
            .tls
            .write_all(&H2Frame::settings_ack().encode())
            .unwrap();
        client
    }

    /// `path` is served by `backend`, on its connection 0.
    fn new(front: SocketAddr, backend: &mut SyncBackend, path: &str) -> Self {
        let mut client = Self::connect(front);
        client.write(H2Frame::headers(1, request(GET, path), true, true));
        assert!(accept(backend, 0), "the large file must be asked for");
        assert!(receive(backend, 0, path, BUDGET));
        send(
            backend,
            0,
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", 1u64 << 30),
        );
        // Until every buffer between the backend and the client is full. A
        // blocked write is retried on the next event, whatever the event,
        // and the kernel often takes a little more then: a PING per round is
        // that event, and the socket is full once a few of them move nothing.
        backend.set_response("z".repeat(65_536));
        let mut idle_rounds = 0;
        while idle_rounds < 3 {
            client.write(H2Frame::ping([0; 8]));
            idle_rounds += 1;
            while backend.send(0).is_some() {
                idle_rounds = 0;
            }
        }
        client
    }

    fn write(&mut self, frame: H2Frame) {
        self.tls.write_all(&frame.encode()).unwrap();
        self.tls.flush().unwrap();
        thread::sleep(SETTLE);
    }

    /// Give the large file up, and read again until `done` holds.
    fn resume(&mut self, done: &dyn Fn(&[RawFrame]) -> bool) -> Vec<RawFrame> {
        self.write(H2Frame::rst_stream(1, H2_ERROR_CANCEL));
        frames_until(&mut self.tls, done)
    }
}

pub(super) fn setup(name: &str) -> (Worker, SyncBackend, SocketAddr) {
    behind_h2(name, setup_h2_listener_only(name))
}

/// `backend` behind the HTTPS listener of `front`.
fn behind_h2(
    name: &str,
    (mut worker, front_port, _): (Worker, u16, SocketAddress),
) -> (Worker, SyncBackend, SocketAddr) {
    let address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        address,
        None,
    )));
    worker.read_to_last();
    let mut backend = SyncBackend::new(name, address, "");
    backend.connect();
    (worker, backend, ([127, 0, 0, 1], front_port).into())
}

/// As [`setup`], behind an HTTP/1.1 listener.
pub(super) fn setup_http(name: &str) -> (Worker, SyncBackend, SocketAddr) {
    let front = create_local_address();
    let (config, listeners, state) = Worker::empty_http_config(front);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddHttpListener(
        ListenerBuilder::new_http(front.into())
            .to_http(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(Worker::default_http_frontend(
        "cluster_0",
        front,
    )));
    let back = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back,
        None,
    )));
    worker.read_to_last();
    let mut backend = SyncBackend::new(name, back, "");
    backend.connect();
    (worker, backend, front)
}

/// What `client` receives, up to `needle`, for [`BUDGET`] at most.
fn read_until(client: &mut Client, needle: &str) -> String {
    let deadline = Instant::now() + BUDGET;
    let mut received = String::new();
    while !received.contains(needle) && Instant::now() < deadline {
        received.push_str(&client.receive().unwrap_or_default());
    }
    received
}

pub(super) fn finish(mut worker: Worker, test: &str, checks: &[(&str, bool)]) -> State {
    worker.hard_stop();
    finish_stopped(worker, test, checks)
}

/// As [`finish`], for a worker that is already stopping.
pub(super) fn finish_stopped(worker: Worker, test: &str, checks: &[(&str, bool)]) -> State {
    worker.wait_for_server_stop();
    if checks.iter().all(|(_, held)| *held) {
        State::Success
    } else {
        eprintln!("{test}: {checks:?}");
        State::Fail
    }
}

/// The client gives up a request whose backend has sent a 103 and still owes
/// the response. The connection that response will come on must not serve
/// another request, which would be answered with it.
fn try_a_backend_connection_that_owes_a_response_is_not_reused() -> State {
    let (worker, mut backend, front) = setup("INTERIM-REUSE");
    let mut client = StalledClient::new(front, &mut backend, "/large");

    client.write(H2Frame::headers(3, request(GET, "/given-up"), true, true));
    let asked = accept(&mut backend, 1) && receive(&mut backend, 1, "/given-up", BUDGET);
    send(&mut backend, 1, EARLY_HINTS);
    thread::sleep(SETTLE);
    client.write(H2Frame::rst_stream(3, H2_ERROR_CANCEL));

    client.write(H2Frame::headers(5, request(GET, "/wanted"), true, true));
    let reused = receive(&mut backend, 1, "/wanted", SETTLE);
    let response = |body: &str| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    send(&mut backend, 1, response("for /given-up"));
    let connection = if reused {
        1
    } else {
        assert!(accept(&mut backend, 2) && receive(&mut backend, 2, "/wanted", BUDGET));
        2
    };
    send(&mut backend, connection, response("for /wanted"));

    let frames = client.resume(&|frames| !body_of(frames, 5).is_empty());
    let body = body_of(&frames, 5);
    println!("stream 5 asked for /wanted and received {body:?}");
    finish(
        worker,
        "a connection that owes a response",
        &[
            ("the backend got the first request", asked),
            ("the connection is not reused", !reused),
            ("the response is the one asked for", body == "for /wanted"),
        ],
    )
}

#[test]
fn test_a_backend_connection_that_owes_a_response_is_not_reused() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: a connection that sent only a 103 is not pooled",
            try_a_backend_connection_that_owes_a_response_is_not_reused
        ),
        State::Success
    );
}

/// The backend sends a 103 and dies while the client is not reading: the
/// request is answered 502, as it is when no interim response came.
fn try_a_backend_lost_behind_an_unsent_interim_response_is_a_502() -> State {
    let (worker, mut backend, front) = setup("INTERIM-LOST");
    let mut client = StalledClient::new(front, &mut backend, "/large");

    client.write(H2Frame::headers(3, request(GET, "/lost"), true, true));
    let asked = accept(&mut backend, 1) && receive(&mut backend, 1, "/lost", BUDGET);
    send(&mut backend, 1, EARLY_HINTS);
    thread::sleep(SETTLE);
    backend.close(1);
    thread::sleep(SETTLE);

    let answered = |frames: &[RawFrame]| stream_status_matches(frames, 3, 502);
    let frames = client.resume(&answered);
    finish(
        worker,
        "a backend lost behind its interim response",
        &[
            ("the backend got the request", asked),
            ("the client got a 502", answered(&frames)),
        ],
    )
}

#[test]
fn test_a_backend_lost_behind_an_unsent_interim_response_is_a_502() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: a backend lost after a queued 103 is a 502",
            try_a_backend_lost_behind_an_unsent_interim_response_is_a_502
        ),
        State::Success
    );
}

/// The backend sends a 103, its whole response and closes, while the client is
/// not reading: the client gets that response once it reads again, even one
/// larger than the buffer it waits in. Unless `framed`, the close ends its
/// body.
fn try_a_response_sent_behind_an_unsent_interim_one_outlives_its_backend(
    size: usize,
    framed: bool,
) -> State {
    let (worker, mut backend, front) = setup("INTERIM-THEN-CLOSE");
    let mut client = StalledClient::new(front, &mut backend, "/large");

    client.write(H2Frame::headers(3, request(GET, "/whole"), true, true));
    let asked = accept(&mut backend, 1) && receive(&mut backend, 1, "/whole", BUDGET);
    let length = match framed {
        true => format!("Content-Length: {size}\r\n"),
        false => String::new(),
    };
    let body = "x".repeat(size);
    send(
        &mut backend,
        1,
        format!("{EARLY_HINTS}HTTP/1.1 200 OK\r\n{length}Connection: close\r\n\r\n{body}"),
    );
    backend.close(1);
    thread::sleep(SETTLE);

    let answered =
        |frames: &[RawFrame]| stream_status_matches(frames, 3, 200) && body_of(frames, 3) == body;
    let refused = |frames: &[RawFrame]| stream_status_matches(frames, 3, 502);
    let frames = client.resume(&|frames| answered(frames) || refused(frames));
    finish(
        worker,
        "a response behind an unsent interim one, then a close",
        &[
            ("the backend got the request", asked),
            ("the client got the response", answered(&frames)),
        ],
    )
}

#[test]
fn test_a_response_sent_behind_an_unsent_interim_one_outlives_its_backend() {
    for (size, framed) in [(4, true), (4, false), (40_000, true), (40_000, false)] {
        assert_eq!(
            repeat_until_error_or(
                2,
                "H2->H1: a backend that answers behind a queued 103 and closes",
                || try_a_response_sent_behind_an_unsent_interim_one_outlives_its_backend(
                    size, framed
                )
            ),
            State::Success,
            "size: {size}, framed: {framed}"
        );
    }
}

/// The backend sends the start of a 103 and dies: the client is answered 502
/// at once. It waits for the backend, not the backend for it.
fn try_a_backend_lost_inside_an_interim_head_is_a_502() -> State {
    let (worker, mut backend, front) = setup("INTERIM-CUT");
    let mut tls = raw_h2_connection(front);
    h2_handshake(&mut tls);
    tls.write_all(&H2Frame::headers(1, request(GET, "/cut"), true, true).encode())
        .unwrap();
    tls.flush().unwrap();
    let asked = accept(&mut backend, 0) && receive(&mut backend, 0, "/cut", BUDGET);
    send(&mut backend, 0, "HTTP/1.1 103 Early Hints\r\nLink: </a");
    thread::sleep(SETTLE);
    backend.close(0);

    let lost = Instant::now();
    let answered = |frames: &[RawFrame]| stream_status_matches(frames, 1, 502);
    let frames = frames_until(&mut tls, &answered);
    finish(
        worker,
        "a backend lost inside its interim response",
        &[
            ("the backend got the request", asked),
            ("the client got a 502", answered(&frames)),
            ("without waiting", lost.elapsed() < Duration::from_secs(1)),
        ],
    )
}

#[test]
fn test_a_backend_lost_inside_an_interim_head_is_a_502() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: a backend lost in the middle of a 103 is a 502",
            try_a_backend_lost_inside_an_interim_head_is_a_502
        ),
        State::Success
    );
}

/// The backend sends a 103 and a response larger than Sōzu's buffer in one
/// write, and keeps its connection open: the client gets both.
fn try_a_large_response_sent_with_an_interim_one_is_forwarded() -> State {
    let (mut worker, mut backend, front) = setup_http("INTERIM-LARGE");
    let mut client = Client::new(
        "INTERIM-LARGE",
        front,
        "GET /large HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    client.connect();
    client.send();
    let asked = accept(&mut backend, 0) && receive(&mut backend, 0, "/large", BUDGET);
    let body = "x".repeat(40_000);
    let response = format!("HTTP/1.1 200 OK\r\nContent-Length: 40000\r\n\r\n{body}");
    send(&mut backend, 0, format!("{EARLY_HINTS}{response}"));
    let received = read_until(&mut client, &body);
    worker.hard_stop();
    finish_stopped(
        worker,
        "a large response in the write of an interim one",
        &[
            ("the backend got the request", asked),
            (
                "the client got the interim response",
                received.starts_with("HTTP/1.1 103 "),
            ),
            (
                "the client got the response",
                received.contains("HTTP/1.1 200 OK\r\n") && received.ends_with(&body),
            ),
        ],
    )
}

#[test]
fn test_a_large_response_sent_with_an_interim_one_is_forwarded() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H1->H1: a 103 and more than a buffer of response in one write",
            try_a_large_response_sent_with_an_interim_one_is_forwarded
        ),
        State::Success
    );
}

/// Two messages share Sōzu's buffer, a small one and a head that fits it alone
/// but not with the first one in front, and that head comes in two parts: the
/// room the first message leaves is used for the second part.
///
/// `response`: a 103 and the response behind it. Otherwise two requests of
/// one client, the second sent before the answer to the first.
///
/// TO SEE THIS RED: in `ConnectionH1::poll_read_target`
/// (`crates/proto/src/protocol/mux/h1.rs`), shift the buffer in the `is_initial`
/// phase only: the head has started, nothing makes room for its end, and the
/// client gets the answer of a timeout.
fn try_a_head_uses_the_room_of_the_message_before_it(response: bool) -> State {
    let (mut worker, mut backend, front) = setup_http("INTERIM-SPLIT-HEAD");
    let small = "a".repeat(4_000);
    let large = "b".repeat(14_000);
    let mut client = Client::new("INTERIM-SPLIT-HEAD", front, "");
    client.connect();
    let mut checks = Vec::new();
    if response {
        client.set_request("GET /hinted HTTP/1.1\r\nHost: localhost\r\n\r\n");
        client.send();
        let asked = accept(&mut backend, 0) && receive(&mut backend, 0, "/hinted", BUDGET);
        checks.push(("the backend got the request", asked));
        send(
            &mut backend,
            0,
            format!("HTTP/1.1 103 Early Hints\r\nLink: {small}\r\n\r\nHTTP/1.1 200 OK\r\nX-A: "),
        );
        thread::sleep(SETTLE);
        send(
            &mut backend,
            0,
            format!("{large}\r\nContent-Length: 4\r\n\r\npong"),
        );
    } else {
        client.set_request(format!(
            "GET /first HTTP/1.1\r\nHost: localhost\r\nX-A: {small}\r\n\r\nGET /second HTTP/1.1\r\nX-A: "
        ));
        client.send();
        let asked = accept(&mut backend, 0) && receive(&mut backend, 0, "/first", BUDGET);
        checks.push(("the backend got the first request", asked));
        send(&mut backend, 0, "HTTP/1.1 204 No Content\r\n\r\n");
        let first = read_until(&mut client, "\r\n\r\n");
        checks.push(("it was answered", first.starts_with("HTTP/1.1 204 ")));
        client.set_request(format!("{large}\r\nHost: localhost\r\n\r\n"));
        client.send();
        let asked = receive(&mut backend, 0, "/second", BUDGET);
        checks.push(("the backend got the second request", asked));
        send(
            &mut backend,
            0,
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong",
        );
    }
    let received = read_until(&mut client, "\r\n\r\npong");
    checks.push((
        "the client got the last response",
        received.contains("HTTP/1.1 200 OK\r\n") && received.ends_with("\r\n\r\npong"),
    ));
    worker.hard_stop();
    finish_stopped(worker, "a head read in two parts behind a message", &checks)
}

#[test]
fn test_a_head_uses_the_room_of_the_message_before_it() {
    for response in [true, false] {
        assert_eq!(
            repeat_until_error_or(
                2,
                "H1->H1: a head in two parts, behind a message of the same buffer",
                || try_a_head_uses_the_room_of_the_message_before_it(response)
            ),
            State::Success,
            "response: {response}"
        );
    }
}

/// Make the sockets `listener` accepts hold a few kilobytes of what Sōzu
/// writes, where the kernel would let them grow to megabytes.
pub(super) fn shrink_send_buffer(listener: RawFd) {
    set_socket_buffer(listener, libc::SO_SNDBUF, 4096);
}

/// The backend dies in the middle of its response while the client is not
/// reading: the client is told so once it reads again.
///
/// The end of the response got lost when its last bytes were in Sōzu, behind
/// a socket with no room left. How much a socket holds is the kernel's to
/// say, so the send buffers are small and one client asks for each length, in
/// steps shorter than the buffer the last bytes wait in.
///
/// TO SEE THIS RED: in the `H2WritePhase::Resume` arm of
/// `ConnectionH2::poll_write_target` (`crates/proto/src/protocol/mux/h2.rs`),
/// retire the stream for `kawa.is_error()` whatever `rst_owed` says.
fn try_a_response_cut_while_its_client_is_stalled_is_reset() -> State {
    const STEP: usize = 6_000;
    let listener = setup_h2_listener_with("STALLED-CUT", shrink_send_buffer);
    let (worker, mut backend, front) = behind_h2("STALLED-CUT", listener);
    let mut asked = true;
    let mut clients: Vec<_> = (1..=20)
        .map(|connection| {
            let mut client = StalledClient::connect(front);
            let get = H2Frame::headers(1, request(GET, "/cut"), true, true);
            client.tls.write_all(&get.encode()).unwrap();
            client.tls.flush().unwrap();
            asked &= accept(&mut backend, connection)
                && receive(&mut backend, connection, "/cut", BUDGET);
            let part = "z".repeat(connection * STEP);
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n";
            send(&mut backend, connection, format!("{head}{part}"));
            backend.close(connection);
            client
        })
        .collect();
    thread::sleep(SETTLE);
    let left_waiting: Vec<_> = clients
        .iter_mut()
        .enumerate()
        .filter_map(|(index, client)| {
            let frames = frames_until(&mut client.tls, &contains_rst_stream);
            let told = contains_rst_stream(&frames) && !body_of(&frames, 1).is_empty();
            (!told).then_some((index + 1) * STEP)
        })
        .collect();
    println!("lengths whose client was not told: {left_waiting:?}");
    finish(
        worker,
        "a response cut behind a stalled client",
        &[
            ("the backend got every request", asked),
            ("every client got a reset", left_waiting.is_empty()),
        ],
    )
}

#[test]
fn test_a_response_cut_while_its_client_is_stalled_is_reset() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: a backend lost while its client is not reading",
            try_a_response_cut_while_its_client_is_stalled_is_reset
        ),
        State::Success
    );
}

/// The backend sends a 103 and the beginning of its response, and dies: the
/// client gets that beginning before it is told of the end.
///
/// Whether Sōzu learns of the end with the bytes or after them is the kernel's
/// to say, so twenty clients ask.
///
/// TO SEE THIS RED: in `ConnectionH1::handle_read`
/// (`crates/proto/src/protocol/mux/h1.rs`), set `end_waits` to `false`.
fn try_a_response_cut_behind_an_interim_one_reaches_its_client() -> State {
    let (worker, mut backend, front) = setup("INTERIM-THEN-CUT");
    let mut asked = true;
    let missed: Vec<_> = (1..=20)
        .filter(|&connection| {
            let mut client = StalledClient::connect(front);
            let get = H2Frame::headers(1, request(GET, "/cut"), true, true);
            client.tls.write_all(&get.encode()).unwrap();
            client.tls.flush().unwrap();
            asked &= accept(&mut backend, connection)
                && receive(&mut backend, connection, "/cut", BUDGET);
            // Half of them say that they will close.
            let close = ["", "Connection: close\r\n"][connection % 2];
            let part = format!("HTTP/1.1 200 OK\r\n{close}Content-Length: 5\r\n\r\nabc");
            send(&mut backend, connection, format!("{EARLY_HINTS}{part}"));
            backend.close(connection);
            let frames = frames_until(&mut client.tls, &contains_rst_stream);
            !(contains_rst_stream(&frames)
                && stream_status_matches(&frames, 1, 200)
                && body_of(&frames, 1) == "abc")
        })
        .collect();
    println!("clients that missed the beginning of the response: {missed:?}");
    finish(
        worker,
        "a response cut behind an interim one",
        &[
            ("the backend got every request", asked),
            ("every client got what was sent", missed.is_empty()),
        ],
    )
}

#[test]
fn test_a_response_cut_behind_an_interim_one_reaches_its_client() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2->H1: a backend lost after a 103 and the beginning of its response",
            try_a_response_cut_behind_an_interim_one_reaches_its_client
        ),
        State::Success
    );
}

/// A client whose `/large` is served by the first backend, everything else by
/// the second one, over HTTP/2.
fn setup_h2_backend(name: &str) -> (Worker, SocketAddr, SyncBackend, RawH2ResponseBackend) {
    let (mut worker, front_port, front_address) = setup_h2_listener_only(name);
    let [large, back] = [create_local_address(), create_local_address()];
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        http2: Some(true),
        ..Worker::default_cluster("cluster_0")
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster("large")));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        path: PathRule::prefix("/large"),
        ..Worker::default_http_frontend("large", front_address.into())
    }));
    for (cluster, address) in [("cluster_0", back), ("large", large)] {
        worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
            cluster,
            format!("{cluster}-0"),
            address,
            None,
        )));
    }
    worker.read_to_last();
    let mut large = SyncBackend::new("LARGE", large, "");
    large.connect();
    let backend = RawH2ResponseBackend::new(back);
    (worker, ([127, 0, 0, 1], front_port).into(), large, backend)
}

/// Until Sōzu has read the heads `backend` answers its first request with.
fn wait_for_the_heads(backend: &RawH2ResponseBackend) {
    let deadline = Instant::now() + BUDGET;
    while backend.connections_received() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    // The mock backend reads for this long before it answers.
    thread::sleep(Duration::from_secs(1));
}

/// The final response of an HTTP/2 backend arrives while its 103 is still
/// waiting for the client, a second interim response behind it: it is a
/// response, not a malformed trailer block.
fn try_a_response_behind_an_unsent_interim_one_is_accepted(body: Option<&str>) -> State {
    let (worker, front, mut large, backend) = setup_h2_backend("INTERIM-H2-BACK");
    backend.push_interim("103");
    backend.push_interim("102");
    match body {
        Some(body) => backend.set_body_with_delay(body, Duration::ZERO),
        None => backend.set_status("204"),
    }

    let mut client = StalledClient::new(front, &mut large, "/large");
    client.write(H2Frame::headers(3, request(GET, "/"), true, true));
    wait_for_the_heads(&backend);

    let status = if body.is_some() { 200 } else { 204 };
    let answered = |frames: &[RawFrame]| {
        stream_status_matches(frames, 3, status) && body_of(frames, 3) == body.unwrap_or_default()
    };
    let refused = |frames: &[RawFrame]| stream_status_matches(frames, 3, 502);
    let frames = client.resume(&|frames| answered(frames) || refused(frames));
    finish(
        worker,
        "a response behind an unsent interim one",
        &[
            ("a backend was asked", backend.connections_received() == 1),
            ("the client got the response", answered(&frames)),
        ],
    )
}

#[test]
fn test_a_response_behind_an_unsent_interim_one_is_accepted() {
    for body in [Some("pong"), None] {
        assert_eq!(
            repeat_until_error_or(
                2,
                "H2->H2: a response parsed while its 103 is queued",
                || try_a_response_behind_an_unsent_interim_one_is_accepted(body)
            ),
            State::Success,
            "body: {body:?}"
        );
    }
}

/// An HTTP/2 backend sends a 103 behind a 100 the client has not read yet, and
/// waits for the body the client keeps until it gets that 100: the 103 does
/// not take its place.
fn try_a_continue_outlives_the_interim_response_behind_it() -> State {
    let (worker, front, mut large, backend) = setup_h2_backend("INTERIM-CONTINUE");
    backend.push_interim("100");
    backend.push_interim("103");
    // The response comes long after the client reads again.
    backend.set_no_head(true);
    backend.set_body_with_delay("late", BUDGET);

    let mut client = StalledClient::new(front, &mut large, "/large");
    client.write(H2Frame::headers(3, request(POST, "/"), true, false));
    wait_for_the_heads(&backend);

    let continued = |frames: &[RawFrame]| stream_status_matches(frames, 3, 100);
    let hinted = |frames: &[RawFrame]| stream_status_matches(frames, 3, 103);
    let frames = client.resume(&|frames| continued(frames) || hinted(frames));
    finish(
        worker,
        "a 100 behind which a 103 came",
        &[
            ("a backend was asked", backend.connections_received() == 1),
            ("the client can send its body", continued(&frames)),
        ],
    )
}

#[test]
fn test_a_continue_outlives_the_interim_response_behind_it() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H2: a 103 read while the 100 before it is queued",
            try_a_continue_outlives_the_interim_response_behind_it
        ),
        State::Success
    );
}

/// A soft stop lets the requests in flight finish. An interim response that
/// goes out during that time does not finish one: the client still has to
/// receive the response it announces, and to send the body a `100 Continue`
/// asks for.
fn try_a_drain_waits_for_the_response_behind_an_interim_one(interim: &str) -> State {
    let (mut worker, mut backend, front) = setup_http("INTERIM-DRAIN");
    let mut client = Client::new(
        "INTERIM-DRAIN",
        front,
        "POST /upload HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: 4\r\n\r\n",
    );
    client.connect();
    client.send();
    let asked = accept(&mut backend, 0) && receive(&mut backend, 0, "/upload", BUDGET);
    worker.soft_stop();
    thread::sleep(SETTLE);

    send(&mut backend, 0, interim);
    let head = read_until(&mut client, "\r\n\r\n");
    client.set_request("ping");
    client.send();
    let body = receive(&mut backend, 0, "ping", BUDGET);
    send(
        &mut backend,
        0,
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong",
    );
    let response = read_until(&mut client, "pong");
    println!("the client received {head:?} then {response:?}");

    finish_stopped(
        worker,
        "a drain while an interim response goes out",
        &[
            ("the backend got the request", asked),
            (
                "the client got the interim response",
                interim.starts_with(head.lines().next().unwrap_or("nothing")),
            ),
            ("the backend got the body", body),
            (
                "the client got the response",
                response.starts_with("HTTP/1.1 200 OK\r\n") && response.ends_with("pong"),
            ),
        ],
    )
}

#[test]
fn test_a_drain_waits_for_the_response_behind_an_interim_one() {
    for interim in ["HTTP/1.1 100 Continue\r\n\r\n", EARLY_HINTS] {
        assert_eq!(
            repeat_until_error_or(
                2,
                "H1->H1: a soft stop between an interim response and the final one",
                || try_a_drain_waits_for_the_response_behind_an_interim_one(interim)
            ),
            State::Success,
            "{interim:?}"
        );
    }
}

/// A soft stop lets an HTTP/2 upload finish, however slowly its body comes:
/// having forwarded all that was received so far does not mean that the
/// client has sent everything.
fn try_a_drain_lets_a_slow_h2_upload_finish() -> State {
    let (mut worker, mut backend, front) = setup("UPLOAD-DRAIN");
    let mut tls = raw_h2_connection(front);
    h2_handshake(&mut tls);
    let write = |tls: &mut TlsStream, frame: H2Frame| {
        tls.write_all(&frame.encode()).unwrap();
        tls.flush().unwrap();
    };
    write(
        &mut tls,
        H2Frame::headers(1, request(POST, "/upload"), true, false),
    );
    write(&mut tls, H2Frame::data(1, b"first".to_vec(), false));
    let started = accept(&mut backend, 0) && receive(&mut backend, 0, "first", BUDGET);
    worker.soft_stop();
    // Several passes of the drain, one every 100 ms.
    thread::sleep(Duration::from_millis(500));
    write(&mut tls, H2Frame::data(1, b"second".to_vec(), true));
    let finished = receive(&mut backend, 0, "second", Duration::from_secs(1));
    send(
        &mut backend,
        0,
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong",
    );
    let done = |frames: &[RawFrame]| body_of(frames, 1) == "pong" || contains_rst_stream(frames);
    let frames = frames_until(&mut tls, &done);
    finish_stopped(
        worker,
        "a slow upload during a drain",
        &[
            ("the backend got the start of the body", started),
            ("the backend got its end", finished),
            ("the stream is not reset", !contains_rst_stream(&frames)),
            ("the client got the response", body_of(&frames, 1) == "pong"),
        ],
    )
}

#[test]
fn test_a_drain_lets_a_slow_h2_upload_finish() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: a soft stop in the middle of an upload",
            try_a_drain_lets_a_slow_h2_upload_finish
        ),
        State::Success
    );
}

/// A soft stop does not wait for the rest of an upload its backend has already
/// answered. The client is told to keep it with RST_STREAM(NO_ERROR), which
/// leaves it the response (RFC 9113 §8.1). An error code there, and a client
/// such as curl reports a failure instead of the page that refuses its upload.
/// The connection serves its other request, then ends.
fn try_a_drain_refuses_the_rest_of_an_answered_h2_upload() -> State {
    const REFUSAL: &str = "HTTP/1.1 413 Content Too Large\r\nContent-Length: 4\r\n\r\npong";
    const RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nother";

    let (mut worker, mut backend, front) = setup("ANSWERED-UPLOAD-DRAIN");
    let mut tls = raw_h2_connection(front);
    h2_handshake(&mut tls);
    let write = |tls: &mut TlsStream, frame: H2Frame| {
        tls.write_all(&frame.encode()).unwrap();
        tls.flush().unwrap();
    };
    write(
        &mut tls,
        H2Frame::headers(1, request(POST, "/upload"), true, false),
    );
    write(&mut tls, H2Frame::data(1, b"first".to_vec(), false));
    let started = accept(&mut backend, 0) && receive(&mut backend, 0, "first", BUDGET);
    send(&mut backend, 0, REFUSAL);
    let answer = frames_until(&mut tls, &|frames| body_of(frames, 1) == "pong");
    write(
        &mut tls,
        H2Frame::headers(3, request(GET, "/other"), true, true),
    );
    let in_flight = accept(&mut backend, 1) && receive(&mut backend, 1, "/other", BUDGET);

    worker.soft_stop();
    // The client reads the frames of the drain late, and goes on uploading.
    for _ in 0..5 {
        write(&mut tls, H2Frame::data(1, b"second".to_vec(), false));
        thread::sleep(Duration::from_millis(100));
    }
    send(&mut backend, 1, RESPONSE);
    // The final GOAWAY names the last stream; the one that announces the
    // drain names none.
    let is_over = |frames: &[RawFrame]| {
        frames.iter().any(|(kind, _, _, payload)| {
            *kind == H2_FRAME_GOAWAY && payload.starts_with(&3u32.to_be_bytes())
        })
    };
    let frames = frames_until(&mut tls, &is_over);
    let resets = extract_rst_streams(&frames);
    println!("resets of the drain: {resets:?}");
    drop(tls);
    finish_stopped(
        worker,
        "an answered upload during a drain",
        &[
            ("the backend got the start of the body", started),
            (
                "the client got the response",
                body_of(&answer, 1) == "pong" && !contains_rst_stream(&answer),
            ),
            ("the backend got the other request", in_flight),
            ("the upload ends without error", resets == [(1, 0)]),
            (
                "the client got the other response",
                body_of(&frames, 3) == "other",
            ),
            ("the drain ends", is_over(&frames)),
        ],
    )
}

#[test]
fn test_a_drain_refuses_the_rest_of_an_answered_h2_upload() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2->H1: a soft stop behind the response to an unfinished upload",
            try_a_drain_refuses_the_rest_of_an_answered_h2_upload
        ),
        State::Success
    );
}

/// The client closes its windows while it is not reading. It holds Sōzu to
/// them from the acknowledgement on (RFC 9113 §6.5.3): the DATA that Sōzu had
/// already cut to the old windows comes before it, and none comes behind.
fn try_no_data_follows_the_acknowledgement_of_closed_windows() -> State {
    let (worker, mut backend, front) = setup("SETTINGS-ACK-ORDER");
    let mut client = StalledClient::new(front, &mut backend, "/large");
    client.write(H2Frame::settings(&[(SETTINGS_INITIAL_WINDOW_SIZE, 0)]));
    grow_receive_buffer(&client.tls.sock);

    let ends_with_an_acknowledgement = |frames: &[RawFrame]| {
        frames
            .last()
            .is_some_and(|(kind, flags, ..)| *kind == H2_FRAME_SETTINGS && flags & H2_FLAG_ACK != 0)
    };
    let frames = frames_until(&mut client.tls, &ends_with_an_acknowledgement);
    println!(
        "{} octets of the file, last frame: {:?}",
        body_of(&frames, 1).len(),
        frames.last().map(|(kind, flags, id, _)| (kind, flags, id))
    );
    finish(
        worker,
        "closed windows",
        &[
            ("DATA was waiting", !body_of(&frames, 1).is_empty()),
            (
                "nothing follows the acknowledgement",
                ends_with_an_acknowledgement(&frames),
            ),
        ],
    )
}

#[test]
fn test_no_data_follows_the_acknowledgement_of_closed_windows() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: the windows are closed while DATA waits for the socket",
            try_no_data_follows_the_acknowledgement_of_closed_windows
        ),
        State::Success
    );
}
