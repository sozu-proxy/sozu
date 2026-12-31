//! A backend connection that a worker closes must leave nothing behind for the
//! connection that takes its token.
//!
//! A worker names each socket to epoll by a token, and gives the token of the
//! socket it closed last to the next one it opens. One `epoll_wait` can return
//! both a client that cancels its request to send another one, and the end of
//! the backend connection that carried it. The worker then closes that
//! connection and dials the backend for the new request, under the same token,
//! before it comes to the end of the old connection. Taken for the end of the
//! new one, it counts as a failed dial: a healthy backend is put aside for the
//! length of its back-off, for every client.

use std::{
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::FileConfig,
    proto::command::{PathRule, RequestHttpFrontend, ResponseStatus, request::RequestType},
};

use super::{
    backend_failover_tests::{
        Frontend, cluster_connection_errors, read_answer, send_requests, start_worker, stop,
    },
    h2_utils::{
        H2_FRAME_HEADERS, H2Frame, decode_status, h2_handshake, parse_h2_frames, raw_h2_connection,
        read_all_available, read_until_header_end,
    },
    tests::create_local_address,
};
use crate::{port_registry::bind_std_listener, sozu::worker::Worker};

/// What the backend answers before it closes the connection.
const ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong";

/// `CANCEL` (RFC 9113 §7), what a client that gives up on a request sends.
const CANCEL: u32 = 0x8;

/// A path rule that keeps the worker busy while it compiles it: about half a
/// second in a debug build, a tenth of one in a release build.
const SLOW_PATH_RULE: &str = r"/\w{200}";

/// Time for the worker to receive an order and start on it.
const ORDER_RECEIVED: Duration = Duration::from_millis(20);

/// How many times to set the scene before giving up on a machine too slow for it.
const TRIALS: usize = 5;

/// How long the client waits for another byte before it reads what it has.
const QUIET: Duration = Duration::from_millis(50);

const DEADLINE: Duration = Duration::from_secs(10);

/// The HEADERS frame of a whole `GET https://localhost/` on `stream_id`.
fn get(stream_id: u32) -> Vec<u8> {
    let mut block = vec![0x82, 0x84, 0x87, 0x41, 9];
    block.extend_from_slice(b"localhost");
    H2Frame::headers(stream_id, block, true, true).encode()
}

/// Accept one connection of the nonblocking `listener`, before [`DEADLINE`].
fn accept(listener: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + DEADLINE;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream
                    .set_nonblocking(false)
                    .expect("a backend connection must block on reads");
                stream
                    .set_read_timeout(Some(DEADLINE))
                    .expect("a backend connection must not block for ever");
                return stream;
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("no connection reached the backend: {error}"),
        }
    }
}

/// Read one request without a body. Returns whether it came whole.
fn read_request(stream: &mut TcpStream) -> bool {
    read_until_header_end(stream, DEADLINE).ends_with(b"\r\n\r\n")
}

/// Answer the first request of every connection of the nonblocking `listener`,
/// then close it, until `stopped`.
fn serve(listener: TcpListener, stopped: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_nonblocking(false)
                        .expect("a backend connection must block on reads");
                    if read_request(&mut stream) {
                        let _ = stream.write_all(ANSWER);
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("the backend failed to accept: {error}"),
            }
        }
    })
}

/// The status that answers the request of `stream_id`, as soon as it comes. A
/// client that asks next finds the worker as this answer left it: a back-off
/// lasts a second.
fn read_status(client: &mut impl Read, stream_id: u32) -> Option<u16> {
    let deadline = Instant::now() + DEADLINE;
    let mut received = Vec::new();
    while Instant::now() < deadline {
        received.extend(read_all_available(client, QUIET));
        let frames = parse_h2_frames(&received);
        let answer = frames
            .iter()
            .find(|(kind, _, id, _)| *kind == H2_FRAME_HEADERS && *id == stream_id);
        if let Some((_, _, _, block)) = answer {
            return decode_status(block);
        }
    }
    None
}

/// What the worker made of the end of a connection it had closed.
#[derive(Debug, PartialEq)]
struct Outcome {
    failed_dials: i64,
    second_request: Option<u16>,
    another_client: Vec<u16>,
}

/// While the worker is busy with an order, an HTTP/2 client cancels its
/// request and sends another one, then the backend ends the connection of the
/// first. The worker finds both in its next `epoll_wait`, in that order.
///
/// `None` when this thread was suspended until the worker was done with the
/// order: the two may then have come in an `epoll_wait` each.
fn cancel_as_the_backend_closes() -> Option<Outcome> {
    let front_address = create_local_address();
    let mut worker = start_worker(
        "REUSED-TOKEN",
        Worker::into_config(FileConfig::default()),
        Frontend::Http2,
        front_address,
    );
    let backend_address = create_local_address();
    let listener = bind_std_listener(backend_address, "reused-token backend");
    listener
        .set_nonblocking(true)
        .expect("the backend listener must be nonblocking");
    let frontend = Worker::default_http_frontend("cluster_0", front_address);
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(frontend.clone()));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        backend_address,
        None,
    )));
    worker.read_to_last();

    let mut client = raw_h2_connection(front_address);
    h2_handshake(&mut client);
    client
        .sock
        .set_read_timeout(Some(QUIET))
        .expect("the client must not wait long after the last frame");
    client.write_all(&get(1)).unwrap();
    client.flush().unwrap();
    let mut first = accept(&listener);
    assert!(
        read_request(&mut first),
        "precondition: the backend must receive the first request"
    );
    let stopped = Arc::new(AtomicBool::new(false));
    let backend = serve(listener, Arc::clone(&stopped));

    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        path: PathRule::regex(SLOW_PATH_RULE),
        ..frontend
    }));
    thread::sleep(ORDER_RECEIVED);
    let mut cancel_and_ask_again = H2Frame::rst_stream(1, CANCEL).encode();
    cancel_and_ask_again.extend(get(3));
    client.write_all(&cancel_and_ask_again).unwrap();
    client.flush().unwrap();
    first.write_all(ANSWER).unwrap();
    drop(first);
    let both_waiting_since = Instant::now();
    let answer = read_answer(&mut worker);
    let worker_was_busy = both_waiting_since.elapsed() > ORDER_RECEIVED;
    assert_eq!(answer.status, ResponseStatus::Ok as i32, "{answer:?}");

    let second_request = read_status(&mut client, 3);
    let another_client = send_requests(Frontend::Http2, front_address, "/api", 1);
    let failed_dials = cluster_connection_errors(&mut worker, "cluster_0");
    drop(client);
    stop(worker);
    stopped.store(true, Ordering::Relaxed);
    backend.join().expect("the backend must not panic");

    worker_was_busy.then_some(Outcome {
        failed_dials,
        second_request,
        another_client,
    })
}

/// To SEE THIS RED: make `SessionSlab::was_polled`
/// (`crates/proto/src/session_slab.rs`) answer `self.sessions.contains(token.0)`.
/// One failed dial is counted, and the second request and the other client are
/// both answered `503`.
#[test]
fn the_end_of_a_closed_backend_connection_is_not_taken_for_a_failed_dial() {
    let outcome = (0..TRIALS)
        .find_map(|_| cancel_as_the_backend_closes())
        .expect("precondition: the worker must still be busy once both have written");
    assert_eq!(
        outcome,
        Outcome {
            failed_dials: 0,
            second_request: Some(200),
            another_client: vec![200],
        },
        "the backend accepted every connection: no dial failed, and it must serve the second \
         request and the other clients"
    );
}
