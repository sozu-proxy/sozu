//! End-to-end coverage for what a default answer page says of its cause: the
//! `%PHASE`, `%MESSAGE`, `%DURATION` and the excerpts of a custom template, as
//! the client of a running worker reads them.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, ListenerType, PathRule, RequestHttpFrontend, request::RequestType,
    },
};

use super::tests::create_local_address;
use crate::{
    mock::sync_backend::Backend as SyncBackend,
    port_registry::bind_std_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

/// The two timeouts of the listener, apart so that a page shows which one ran
/// out.
const REQUEST_TIMEOUT: u32 = 1;
const BACK_TIMEOUT: u32 = 2;

/// Budget for one exchange, past both timeouts.
const EXCHANGE_BUDGET: Duration = Duration::from_secs(8);

/// Send `head` on a connection of its own and return the body of the answer,
/// once sozu has closed that connection.
fn body_of_the_answer(
    front_address: SocketAddr,
    head: &str,
    while_waiting: impl FnOnce(),
) -> String {
    let mut client = TcpStream::connect(front_address).expect("connect to sozu");
    client.write_all(head.as_bytes()).expect("send the request");
    while_waiting();
    client
        .set_read_timeout(Some(EXCHANGE_BUDGET))
        .expect("set the read timeout");
    let mut answer = Vec::new();
    let closed = client.read_to_end(&mut answer);
    let answer = String::from_utf8_lossy(&answer);
    match answer.split_once("\r\n\r\n") {
        Some((_, body)) if closed.is_ok() => body.to_owned(),
        _ => format!("no whole answer, {closed:?}: {answer:?}"),
    }
}

fn try_a_default_answer_says_what_went_wrong() -> State {
    let name = "DEFAULT-ANSWER-CAUSE";
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_http_config(front_address);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    let mut listener = ListenerBuilder::new_http(front_address.into())
        .with_request_timeout(Some(REQUEST_TIMEOUT))
        .with_back_timeout(Some(BACK_TIMEOUT))
        .to_http(None)
        .expect("valid HTTP listener");
    let excerpts = "%PHASE|%MESSAGE|%SUCCESSFULLY_PARSED|%PARTIALLY_PARSED|%INVALID";
    for (status, body) in [
        (400, excerpts),
        (408, "%DURATION"),
        (502, excerpts),
        (503, "%MESSAGE"),
        (504, "%DURATION"),
    ] {
        listener.answers.insert(
            status.to_string(),
            format!(
                "HTTP/1.1 {status} x\r\nConnection: close\r\nContent-Type: text/plain\r\n\r\n{body}"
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
    let [broken_address, silent_address] = [create_local_address(), create_local_address()];
    for (cluster, backend) in [
        ("broken", Some(broken_address)),
        ("silent", Some(silent_address)),
        ("absent", None),
    ] {
        worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(cluster)));
        worker.send_proxy_request_type(RequestType::AddHttpFrontend(RequestHttpFrontend {
            path: PathRule::prefix(format!("/{cluster}")),
            ..Worker::default_http_frontend(cluster, front_address)
        }));
        if let Some(address) = backend {
            worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
                cluster,
                format!("{cluster}-0"),
                address,
                None,
            )));
        }
    }
    worker.read_to_last();
    let mut broken = SyncBackend::new(
        "broken",
        broken_address,
        "HTTP/1.1 200 OK\r\nX-Internal\u{1}: secret\r\n\r\n",
    );
    broken.connect();
    // The kernel accepts the connection of Sōzu, and nobody reads it.
    let _silent = bind_std_listener(silent_address, "silent backend");

    let get = |path: &str, rest: &str| format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{rest}");
    let mut answers = Vec::new();
    answers.push(body_of_the_answer(
        front_address,
        &get("/a", "Cookie: id=secret\r\nX-Na\u{1}me: a\r\n\r\n"),
        || {},
    ));
    answers.push(body_of_the_answer(front_address, &get("/a", "X-"), || {}));
    answers.push(body_of_the_answer(
        front_address,
        &get("/broken", "\r\n"),
        || {
            let deadline = Instant::now() + EXCHANGE_BUDGET;
            while !broken.accept(0) && Instant::now() < deadline {}
            broken.receive(0);
            broken.send(0);
        },
    ));
    answers.push(body_of_the_answer(
        front_address,
        &get("/absent", "\r\n"),
        || {},
    ));
    answers.push(body_of_the_answer(
        front_address,
        &get("/silent", "\r\n"),
        || {},
    ));
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    // The request line, then the line that was refused: `X-Na`, and the rest from
    // the octet at fault. The cookie between them is not shown.
    let expected = [
        (
            "Headers|One header of the request is invalid: ",
            "|\"47 45 54 20 2f 61 20 48 54 54 50 2f 31 2e 31 0d 0a\"\
             |\"58 2d 4e 61\"|\"01 6d 65 3a 20 61 0d 0a\"",
        ),
        ("1s", ""),
        (
            "Headers|One header of the response is invalid: ",
            "|null|null|null",
        ),
        ("No backend took the request.", ""),
        ("2s", ""),
    ];
    let as_expected = answers
        .iter()
        .zip(expected)
        .all(|(answer, (start, end))| answer.starts_with(start) && answer.ends_with(end));
    if as_expected && stopped {
        State::Success
    } else {
        println!("{name} - stopped={stopped} answers={answers:#?}");
        State::Fail
    }
}

/// A custom page tells the client why it was refused, where the parser
/// stopped, and how long Sōzu waited, whichever side is at fault. It shows the
/// client the line of its request that was refused, without the cookie of
/// another line, and no octet of a backend.
///
/// TO SEE THIS RED: in `default_answer_for_code`
/// (`crates/proto/src/protocol/mux/answers.rs`), write an empty `message` in the
/// 503 or an empty `duration` in the 504. Or drop the test of `Kind::Request`
/// in `crates/proto/src/protocol/kawa_h1/diagnostics.rs`.
#[test]
fn test_a_default_answer_says_what_went_wrong() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "Default answers: a page says what went wrong",
            try_a_default_answer_says_what_went_wrong,
        ),
        State::Success
    );
}
