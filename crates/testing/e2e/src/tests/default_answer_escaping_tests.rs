//! End-to-end guard: a built-in answer never carries a request's bytes as
//! markup.
//!
//! Sōzu's own pages (404, 503, …) show the route of the request: its method,
//! authority and path. The path is the client's, and it used to be copied into
//! the page as it came, in an answer that declared no media type. A request for
//! `/a<script>…</script>` on any hosted domain was answered with that script in
//! a page a browser was free to read as HTML.
//!
//! The templates are rendered once for both protocols
//! (`Template::fill` in `crates/proto/src/protocol/kawa_h1/answers.rs`), so each test
//! sends the same path over HTTP/1.1 or HTTP/2 and checks the answer a real
//! worker writes:
//!
//! * the page shows the path escaped, and nowhere as it was sent;
//! * the answer says `Content-Type: text/html; charset=utf-8` and
//!   `X-Content-Type-Options: nosniff`.
//!
//! ## Test list
//! 1. [`test_h1_default_answers_escape_the_request_target`]
//! 2. [`test_h2_default_answer_escapes_the_request_target`]

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{ActivateListener, ListenerType, request::RequestType},
};

use super::h2_utils::{
    H2_FLAG_END_STREAM, H2_FRAME_DATA, H2_FRAME_GOAWAY, H2_FRAME_HEADERS, H2_FRAME_RST_STREAM,
    H2Frame, advance_one_frame, decode_status, h2_handshake, raw_h2_connection,
    setup_h2_listener_only,
};
use crate::{
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, tests::create_local_address},
};

/// The path every test asks for: markup, then a query whose `&` must be escaped
/// too.
const PATH: &str = "/a<script>alert(1)</script>?x=1&y=2";
/// What a page must not carry.
const MARKUP: &str = "<script>alert(1)</script>";
/// How a page must show [`PATH`].
const ESCAPED_PATH: &str = "/a&lt;script&gt;alert(1)&lt;/script&gt;?x=1&amp;y=2";

/// How long one answer may take.
const DEADLINE: Duration = Duration::from_secs(10);

/// Send `request` on a fresh HTTP/1.1 connection and read the answer to the end
/// of the connection: the built-in answers close it.
fn h1_exchange(front_address: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(front_address).expect("connect to the HTTP frontend");
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set the read timeout");
    stream
        .write_all(request.as_bytes())
        .expect("send the request");

    let deadline = Instant::now() + DEADLINE;
    let mut received = Vec::new();
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&received).into_owned()
}

/// Whether `answer`, an HTTP/1.1 answer with status `status`, is a page that
/// declares itself and shows the path escaped. Prints what is wrong.
fn h1_page_is_inert(label: &str, answer: &str, status: &str) -> bool {
    let Some((head, body)) = answer.split_once("\r\n\r\n") else {
        println!("{label}: no complete answer: {answer:?}");
        return false;
    };
    let has_header = |line: &str| head.split("\r\n").any(|header| header == line);
    let checks = [
        ("status", head.starts_with(&format!("HTTP/1.1 {status} "))),
        (
            "content type",
            has_header("Content-Type: text/html; charset=utf-8"),
        ),
        ("nosniff", has_header("X-Content-Type-Options: nosniff")),
        ("escaped path shown", body.contains(ESCAPED_PATH)),
        ("no markup from the request", !body.contains(MARKUP)),
    ];
    for (name, passed) in checks {
        if !passed {
            println!("{label}: check `{name}` failed on {answer:?}");
        }
    }
    checks.iter().all(|(_, passed)| *passed)
}

/// To SEE THIS RED: in `Template::fill` (`crates/proto/src/protocol/kawa_h1/answers.rs`),
/// substitute `&variables[var_index]` without `replacement.escape.apply`: the
/// checks `escaped path shown` and `no markup from the request` fail on both
/// answers. Or remove the `Content-Type` line of `default_404`: the check
/// `content type` fails on the first.
fn try_h1_default_answers_escape_the_request_target() -> State {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_http_config(front_address);
    let mut worker = Worker::start_new_worker_owned("ANSWER-ESCAPE-H1", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpListener(
        ListenerBuilder::new_http(front_address.into())
            .to_http(None)
            .expect("valid HTTP listener"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    // A cluster on `localhost` with no backend: its requests are answered 503.
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(Worker::default_http_frontend(
        "cluster_0",
        front_address,
    )));
    worker.read_to_last();

    let not_found = h1_exchange(
        front_address,
        &format!("GET {PATH} HTTP/1.1\r\nHost: unrouted.example.com\r\n\r\n"),
    );
    let unavailable = h1_exchange(
        front_address,
        &format!("GET {PATH} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
    );

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let not_found_inert = h1_page_is_inert("H1 404", &not_found, "404");
    let unavailable_inert = h1_page_is_inert("H1 503", &unavailable, "503");
    if not_found_inert && unavailable_inert && stopped {
        State::Success
    } else {
        println!(
            "ANSWER-ESCAPE-H1: not_found_inert={not_found_inert} \
             unavailable_inert={unavailable_inert} stopped={stopped}"
        );
        State::Fail
    }
}

#[test]
fn test_h1_default_answers_escape_the_request_target() {
    // One clean run proves it: the answer is a function of the request alone.
    assert_eq!(
        repeat_until_error_or(
            1,
            "H1: built-in 404 and 503 pages escape the request target",
            try_h1_default_answers_escape_the_request_target
        ),
        State::Success
    );
}

/// A `GET` header block for `:authority localhost` and [`PATH`]. `:method GET`
/// and `:scheme https` come from the static table; `:authority` and `:path` are
/// literals without indexing on static names, with no Huffman coding, so every
/// byte of the path reaches the decoder as written.
fn h2_request_block() -> Vec<u8> {
    assert!(PATH.len() < 0x7f, "one-byte HPACK length only");
    let mut block = vec![0x82, 0x87, 0x01, 0x09];
    block.extend_from_slice(b"localhost");
    block.push(0x04);
    block.push(PATH.len() as u8);
    block.extend_from_slice(PATH.as_bytes());
    block
}

/// Whether `haystack` holds `needle`.
fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// To SEE THIS RED: as for
/// [`try_h1_default_answers_escape_the_request_target`]; the template is the
/// same one.
fn try_h2_default_answer_escapes_the_request_target() -> State {
    // `cluster_0` on `localhost`, no backend: the request is answered 503.
    let (mut worker, _front_port, front_address) = setup_h2_listener_only("ANSWER-ESCAPE-H2");
    worker.read_to_last();
    let front_address: SocketAddr = front_address.into();

    let mut tls = raw_h2_connection(front_address);
    h2_handshake(&mut tls);
    tls.write_all(&H2Frame::headers(1, h2_request_block(), true, true).encode())
        .expect("the request HEADERS must be written");
    tls.flush().expect("the request HEADERS must be flushed");

    // Read stream 1 to its end: HEADERS, then DATA up to END_STREAM.
    let deadline = Instant::now() + DEADLINE;
    let mut carry = Vec::new();
    let mut head = Vec::new();
    let mut body = Vec::new();
    let mut ended = false;
    let mut buf = [0u8; 16384];
    'answer: while Instant::now() < deadline {
        while let Some((kind, flags, stream_id, payload)) = advance_one_frame(&mut carry) {
            if kind == H2_FRAME_GOAWAY || (stream_id == 1 && kind == H2_FRAME_RST_STREAM) {
                println!("ANSWER-ESCAPE-H2: the stream was refused (frame type {kind})");
                break 'answer;
            }
            if stream_id != 1 {
                continue;
            }
            if kind == H2_FRAME_HEADERS {
                head = payload;
            } else if kind == H2_FRAME_DATA {
                body.extend_from_slice(&payload);
            }
            if flags & H2_FLAG_END_STREAM != 0
                && (kind == H2_FRAME_HEADERS || kind == H2_FRAME_DATA)
            {
                ended = true;
                break 'answer;
            }
        }
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => carry.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    drop(tls);

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let body = String::from_utf8_lossy(&body).into_owned();
    // kawa writes header values as literals without Huffman coding, so a value
    // can be looked for as it is in the header block.
    let checks = [
        ("stream ended", ended),
        ("status 503", decode_status(&head) == Some(503)),
        ("content type", holds(&head, b"text/html; charset=utf-8")),
        (
            "nosniff",
            holds(&head, b"x-content-type-options") && holds(&head, b"nosniff"),
        ),
        ("escaped path shown", body.contains(ESCAPED_PATH)),
        ("no markup from the request", !body.contains(MARKUP)),
        ("worker stopped", stopped),
    ];
    for (name, passed) in checks {
        if !passed {
            println!("ANSWER-ESCAPE-H2: check `{name}` failed; head={head:02x?} body={body:?}");
        }
    }
    if checks.iter().all(|(_, passed)| *passed) {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_default_answer_escapes_the_request_target() {
    // One clean run proves it: the answer is a function of the request alone.
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2: the built-in 503 page escapes the request target",
            try_h2_default_answer_escapes_the_request_target
        ),
        State::Success
    );
}
