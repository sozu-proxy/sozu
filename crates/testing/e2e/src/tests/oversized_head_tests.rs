//! End-to-end coverage for a message whose head, its first line and its
//! headers, does not fit in `buffer_size`: Sōzu answers 413 for a request and
//! 507 for a response, as soon as the buffer is full.
//!
//! The timeouts of the listener are far past [`ANSWER_BUDGET`]: an answer that
//! one of them brings comes too late for these tests.

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{ActivateListener, ListenerType, request::RequestType},
};

use super::{
    h2_security_sni::read_counter, passive_detection_tests::cluster_counts,
    tests::create_local_address,
};
use crate::{
    port_registry::bind_std_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

/// `request_timeout`, `front_timeout` and `back_timeout` of the listener, in
/// seconds.
const TIMEOUT: u32 = 30;
const ANSWER_BUDGET: Duration = Duration::from_secs(8);

/// The pool rounds a size up to the alignment of its entries, and `%CAPACITY`
/// gives the size of the buffer: this one is a multiple of it already.
const BUFFER_SIZE: usize = 16 * 1024;

const PONG: &str = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong";

/// Start a worker whose 413 and 507 pages leave out `Connection: close`, and a
/// backend that answers the first request of its nth connection with the nth
/// of `responses`, then keeps that connection open. Return the address of the
/// worker and the request lines that the backend receives.
fn setup(name: &str, responses: Vec<String>) -> (Worker, SocketAddr, mpsc::Receiver<String>) {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let (mut config, listeners, state) = Worker::empty_http_config(front_address);
    config.buffer_size = BUFFER_SIZE as u64;
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    let mut listener = ListenerBuilder::new_http(front_address.into())
        .with_request_timeout(Some(TIMEOUT))
        .with_front_timeout(Some(TIMEOUT))
        .with_back_timeout(Some(TIMEOUT))
        .to_http(None)
        .expect("valid HTTP listener");
    for status in ["413", "507"] {
        listener.answers.insert(
            status.to_owned(),
            format!(
                "HTTP/1.1 {status} x\r\nContent-Type: text/plain\r\nContent-Length: 0\r\n\r\n\
                 %CAPACITY|%PHASE|%MESSAGE"
            ),
        );
    }
    worker.send_proxy_request_type(RequestType::AddHttpListener(listener));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(Worker::default_http_frontend(
        "cluster_0",
        front_address,
    )));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let listener = bind_std_listener(back_address, "scripted backend");
    let (request_lines, received) = mpsc::channel();
    thread::spawn(move || {
        let mut open = Vec::new();
        for response in responses {
            let Ok((mut connection, _)) = listener.accept() else {
                return;
            };
            let head = read_until(&mut connection, |bytes| bytes.ends_with(b"\r\n\r\n"));
            let line = head.split("\r\n").next().unwrap_or_default().to_owned();
            if request_lines.send(line).is_err() {
                return;
            }
            // Sōzu may close the connection before it has read all of it.
            let _ = connection.write_all(response.as_bytes());
            open.push(connection);
        }
        // Hold the connections until the test is over.
        let _ = listener.accept();
    });
    (worker, front_address, received)
}

/// Read until `done` holds on what arrived, the peer closes, or
/// [`ANSWER_BUDGET`] elapses.
fn read_until(stream: &mut TcpStream, done: impl Fn(&[u8]) -> bool) -> String {
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set the read timeout");
    let started = Instant::now();
    let mut received = Vec::new();
    let mut buffer = [0u8; 4096];
    while !done(&received) && started.elapsed() < ANSWER_BUDGET {
        match stream.read(&mut buffer) {
            Ok(0) => return String::from_utf8_lossy(&received).into_owned(),
            Ok(size) => received.extend_from_slice(&buffer[..size]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(error) => return format!("{error}: {}", String::from_utf8_lossy(&received)),
        }
    }
    String::from_utf8_lossy(&received).into_owned()
}

/// Read until the peer closes, and say so when it does not.
fn read_to_close(stream: &mut TcpStream) -> String {
    let started = Instant::now();
    let received = read_until(stream, |_| false);
    match started.elapsed() < ANSWER_BUDGET {
        true => received,
        false => format!("still open: {received}"),
    }
}

/// Send `request` and read one response framed by `Content-Length`.
fn exchange(stream: &mut TcpStream, request: &str) -> String {
    stream
        .write_all(request.as_bytes())
        .expect("send the request");
    read_until(stream, |received| {
        let received = String::from_utf8_lossy(received);
        let Some((head, body)) = received.split_once("\r\n\r\n") else {
            return false;
        };
        head.lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .and_then(|length| length.parse().ok())
            .is_some_and(|length: usize| body.len() >= length)
    })
}

fn connect(front_address: SocketAddr) -> TcpStream {
    TcpStream::connect(front_address).expect("connect to sozu")
}

fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n")
}

fn try_a_request_head_over_the_buffer_is_answered_413() -> State {
    let name = "REQUEST-HEAD-OVER-BUFFER";
    let (mut worker, front_address, request_lines) =
        setup(name, vec![PONG.to_owned(), PONG.to_owned()]);
    let fill = "f".repeat(3 * BUFFER_SIZE);
    let large_headers = format!(
        "GET /large HTTP/1.1\r\nHost: localhost\r\nX-Fill: {fill}\r\n\r\n{}",
        get("/behind")
    );

    let mut answers = Vec::new();
    let mut client = connect(front_address);
    client
        .write_all(large_headers.as_bytes())
        .expect("send a large head");
    answers.push(read_to_close(&mut client));

    let mut client = connect(front_address);
    let first = exchange(&mut client, &get("/first"));
    client
        .write_all(large_headers.as_bytes())
        .expect("send a large head behind another request");
    answers.push(read_to_close(&mut client));

    let mut client = connect(front_address);
    client
        .write_all(get(&format!("/{fill}")).as_bytes())
        .expect("send a large request line");
    answers.push(read_to_close(&mut client));

    let after = exchange(&mut connect(front_address), &get("/after"));
    let errors = read_counter(&mut worker, "http.413.errors");
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let forwarded: Vec<String> = request_lines.try_iter().collect();

    let refused = |answer: &str, phase: &str| {
        answer.starts_with("HTTP/1.1 413 x\r\n")
            && answer.matches("HTTP/1.1 ").count() == 1
            && answer.ends_with(&format!(
                "\r\n\r\n{BUFFER_SIZE}|{phase}|The request line and the headers must be shorter."
            ))
    };
    if refused(&answers[0], "Headers")
        && refused(&answers[1], "Headers")
        && refused(&answers[2], "StatusLine")
        && first.ends_with("pong")
        && after.ends_with("pong")
        && forwarded == ["GET /first HTTP/1.1", "GET /after HTTP/1.1"]
        && errors == 3
        && stopped
    {
        State::Success
    } else {
        println!(
            "{name} - answers={answers:#?} first={first:?} after={after:?} \
             forwarded={forwarded:?} errors={errors} stopped={stopped}"
        );
        State::Fail
    }
}

/// A request whose head is larger than the buffer is answered 413 without
/// waiting for `request_timeout`, wherever it comes on its connection. Nothing
/// of it reaches a backend, nor what the client sent behind it: Sōzu cannot
/// tell where the next request starts, and closes the connection although the
/// page does not ask for it.
///
/// TO SEE THIS RED: drop the call of `refuse_head_over_buffer` in
/// `ConnectionH1::handle_read` (`crates/proto/src/protocol/mux/h1.rs`): the
/// three answers are still awaited when the budget of the test ends.
#[test]
fn test_a_request_head_over_the_buffer_is_answered_413() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "HTTP/1.1: a request head larger than the buffer is answered 413",
            try_a_request_head_over_the_buffer_is_answered_413,
        ),
        State::Success
    );
}

fn try_a_response_head_over_the_buffer_is_answered_507() -> State {
    let name = "RESPONSE-HEAD-OVER-BUFFER";
    let fill = "f".repeat(3 * BUFFER_SIZE);
    // A response stands behind the large head: a client that read it as the
    // answer to its next request would read `behind`.
    let large_head = format!(
        "HTTP/1.1 200 OK\r\nX-Fill: {fill}\r\nContent-Length: 0\r\n\r\n\
         HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nbehind"
    );
    let responses = vec![
        large_head.clone(),
        PONG.to_owned(),
        format!("HTTP/1.1 103 Early Hints\r\n\r\n{large_head}"),
    ];
    let (mut worker, front_address, request_lines) = setup(name, responses);

    let page =
        format!("\r\n\r\n{BUFFER_SIZE}|Headers|The status line and the headers must be shorter.");
    let mut client = connect(front_address);
    let refused = exchange(&mut client, &get("/large"));
    let next = exchange(&mut client, &get("/next"));
    let mut client = connect(front_address);
    client
        .write_all(get("/interim").as_bytes())
        .expect("send the request");
    let behind_interim = read_until(&mut client, |received| received.ends_with(page.as_bytes()));

    let errors = cluster_counts(&mut worker, &["http.507.errors"]);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let forwarded: Vec<String> = request_lines.try_iter().collect();

    if refused.starts_with("HTTP/1.1 507 x\r\n")
        && refused.ends_with(&page)
        && next.starts_with("HTTP/1.1 200 ")
        && next.ends_with("pong")
        && behind_interim.starts_with("HTTP/1.1 103 Early Hints\r\n")
        && behind_interim.contains("\r\n\r\nHTTP/1.1 507 x\r\n")
        && behind_interim.ends_with(&page)
        && forwarded
            == [
                "GET /large HTTP/1.1",
                "GET /next HTTP/1.1",
                "GET /interim HTTP/1.1",
            ]
        && errors == [2]
        && stopped
    {
        State::Success
    } else {
        println!(
            "{name} - refused={refused:?} next={next:?} behind_interim={behind_interim:?} \
             forwarded={forwarded:?} errors={errors:?} stopped={stopped}"
        );
        State::Fail
    }
}

/// A response whose head is larger than the buffer is answered 507 without
/// waiting for `back_timeout`. The client keeps its connection, and its next
/// request goes to the backend on a new one: the rest of the large head is
/// still to come on the first. An interim response that came before the large
/// head reaches the client, and the 507 follows it.
///
/// TO SEE THIS RED: as for the request. Or drop the arm of
/// `end_stream_decision` (`crates/proto/src/protocol/mux/shared.rs`) that
/// answers 507: the first answer is a 502.
#[test]
fn test_a_response_head_over_the_buffer_is_answered_507() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "HTTP/1.1: a response head larger than the buffer is answered 507",
            try_a_response_head_over_the_buffer_is_answered_507,
        ),
        State::Success
    );
}
