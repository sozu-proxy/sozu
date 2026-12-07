//! End-to-end coverage for an authority rewrite applied to an HTTP/1.1
//! absolute-form request target.
//!
//! A frontend that rewrites the authority (`rewrite_host`, or a request
//! header edit that sets `Host`) replaces the `Host` the backend receives.
//! An HTTP/1.1 request in absolute form names an authority on its request
//! line as well, and RFC 9112 §3.2.2 has the backend take that one over
//! `Host`: forwarded as sent, `GET http://admin.c.test/x HTTP/1.1` beside
//! `Host: pinned.internal` lets the client, not the operator, pick the
//! backend's virtual host. Sōzu forwards such a target in origin form once it
//! rewrote the authority, so the backend sees `GET /x HTTP/1.1` and one
//! `Host: pinned.internal`.
//!
//! Every frontend is a `position = "TREE"` rule on one HTTP listener with
//! `h2c_prior_knowledge`, so the same listener serves the HTTP/2 control. The
//! backend is a [`SyncBackend`], which hands over the raw request bytes.
//!
//! ## Test list
//! 1. [`test_rewrite_host_absolute_form_h1`] — `*.c.test` with
//!    `rewrite_host = "pinned.internal"`: an absolute-form request reaches the
//!    backend in origin form.
//! 2. [`test_request_host_edit_absolute_form_h1`] — `*.e.test` with a `Host`
//!    request header edit: the same.
//! 3. [`test_rewrite_host_origin_form_h1`] — control: an origin-form request
//!    to the rewriting frontend is forwarded as before.
//! 4. [`test_rewrite_host_h2c`] — control: an HTTP/2 request to the rewriting
//!    frontend is forwarded as before.
//! 5. [`test_absolute_form_without_rewrite_h1`] — control: an absolute-form
//!    request to a frontend that rewrites nothing keeps its target.

use std::{net::SocketAddr, time::Duration};

use http_body_util::{BodyExt, Empty};
use hyper::{Request, StatusCode, body::Bytes};
use hyper_util::rt::{TokioExecutor, TokioIo};
use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, Header, HeaderPosition, ListenerType, RequestHttpFrontend,
        request::RequestType,
    },
};

use crate::{
    mock::{client::Client, sync_backend::Backend as SyncBackend},
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, tests::create_local_address},
};

/// The authority every rewriting frontend sends the backend.
const PINNED: &str = "pinned.internal";

/// Budget for the backend to accept Sōzu's connection and read the request
/// head, and for the client to read the response.
const EXCHANGE_BUDGET: Duration = Duration::from_secs(5);

/// The response the backend answers every request with.
const BACKEND_RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong";

/// A worker with one HTTP listener (`h2c_prior_knowledge = true`), one cluster
/// and three frontends on it, all `position = "TREE"` and path prefix `/`:
/// `*.c.test` with `rewrite_host = "pinned.internal"`, `*.e.test` with the
/// request header edit `Host: pinned.internal`, and `plain.test` with no
/// rewrite. Returns the worker, its listener address and the bound backend.
fn setup(name: &str) -> (Worker, SocketAddr, SyncBackend) {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_http_config(front_address);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    let listener = ListenerBuilder::new_http(front_address.into())
        .with_h2c_prior_knowledge(true)
        .to_http(None)
        .expect("valid HTTP listener");
    worker.send_proxy_request_type(RequestType::AddHttpListener(listener));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster("rw")));
    for frontend in [
        RequestHttpFrontend {
            hostname: "*.c.test".to_owned(),
            rewrite_host: Some(PINNED.to_owned()),
            ..Worker::default_http_frontend("rw", front_address)
        },
        RequestHttpFrontend {
            hostname: "*.e.test".to_owned(),
            headers: vec![Header {
                position: HeaderPosition::Request as i32,
                key: "Host".to_owned(),
                val: PINNED.to_owned(),
            }],
            ..Worker::default_http_frontend("rw", front_address)
        },
        RequestHttpFrontend {
            hostname: "plain.test".to_owned(),
            ..Worker::default_http_frontend("rw", front_address)
        },
    ] {
        worker.send_proxy_request_type(RequestType::AddHttpFrontend(frontend));
    }
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "rw",
        "rw-0",
        back_address,
        None,
    )));
    let mut backend = SyncBackend::new(format!("{name}-BACKEND"), back_address, BACKEND_RESPONSE);
    backend.connect();
    worker.read_to_last();
    (worker, front_address, backend)
}

/// Accept Sōzu's connection as client `0` and read the request head, across
/// as many reads as it takes, then answer it. `None` when nothing complete
/// arrived within [`EXCHANGE_BUDGET`].
fn serve_one(backend: &mut SyncBackend) -> Option<String> {
    let started = std::time::Instant::now();
    while !backend.accept(0) {
        if started.elapsed() >= EXCHANGE_BUDGET {
            return None;
        }
    }
    let mut head = String::new();
    while !head.contains("\r\n\r\n") {
        if started.elapsed() >= EXCHANGE_BUDGET {
            return None;
        }
        if let Some(chunk) = backend.receive(0) {
            head.push_str(&chunk);
        }
    }
    backend.send(0);
    Some(head)
}

/// The request line and every `Host` value of a raw HTTP/1.1 request head.
fn request_line_and_hosts(head: &str) -> (String, Vec<String>) {
    let head = head.split("\r\n\r\n").next().unwrap_or_default();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_owned();
    let hosts = lines
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("host"))
        .map(|(_, value)| value.trim().to_owned())
        .collect();
    (request_line, hosts)
}

/// Send `request` as raw HTTP/1.1 bytes and check that the backend received
/// `expected_line` with the single `Host: expected_host`, and that the client
/// was served the backend's 200.
fn try_h1(name: &str, request: &str, expected_line: &str, expected_host: &str) -> State {
    let (mut worker, front_address, mut backend) = setup(name);

    let mut client = Client::new(format!("{name}-CLIENT"), front_address, request);
    client.connect();
    client.send();
    let head = serve_one(&mut backend);
    let response = client.receive_response(EXCHANGE_BUDGET);
    backend.disconnect();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let Some(head) = head else {
        println!("{name}: the backend received no request head");
        return State::Fail;
    };
    let (request_line, hosts) = request_line_and_hosts(&head);
    let forwarded_ok = request_line == expected_line && hosts == [expected_host];
    let served = response
        .as_deref()
        .is_some_and(|response| response.starts_with("HTTP/1.1 200 "));
    if forwarded_ok && served && stopped {
        State::Success
    } else {
        println!(
            "{name}: backend saw {request_line:?} with Host {hosts:?}, expected {expected_line:?} \
             with Host [{expected_host:?}]; client got {response:?}; stopped={stopped}\n{head}"
        );
        State::Fail
    }
}

/// One GET over HTTP/2 by prior knowledge, `:authority` `<authority>:<port>`
/// and `:path` `path`.
fn h2c_get(front_address: SocketAddr, authority: &str, path: &str) -> Result<StatusCode, String> {
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let exchange = async {
            let stream = tokio::net::TcpStream::connect(front_address)
                .await
                .map_err(|e| format!("connect: {e}"))?;
            let (mut sender, connection) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                    .await
                    .map_err(|e| format!("h2c handshake: {e}"))?;
            tokio::spawn(connection);
            let request = Request::builder()
                .uri(format!("http://{authority}:{}{path}", front_address.port()))
                .body(Empty::<Bytes>::new())
                .map_err(|e| format!("request: {e}"))?;
            let response = sender
                .send_request(request)
                .await
                .map_err(|e| format!("send_request: {e}"))?;
            let status = response.status();
            response
                .into_body()
                .collect()
                .await
                .map_err(|e| format!("body: {e}"))?;
            Ok(status)
        };
        tokio::time::timeout(EXCHANGE_BUDGET, exchange)
            .await
            .map_err(|_| format!("h2c exchange timed out after {EXCHANGE_BUDGET:?}"))?
    })
}

fn try_rewrite_host_absolute_form_h1() -> State {
    try_h1(
        "REWRITE-ABSOLUTE-H1",
        "GET http://admin.c.test/x HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
        "GET /x HTTP/1.1",
        PINNED,
    )
}

/// `rewrite_host` with an absolute-form target: the backend receives the
/// origin form and `Host: pinned.internal`, never `GET http://admin.c.test/x`.
#[test]
fn test_rewrite_host_absolute_form_h1() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "rewrite_host: an absolute-form target reaches the backend in origin form",
            try_rewrite_host_absolute_form_h1,
        ),
        State::Success
    );
}

fn try_request_host_edit_absolute_form_h1() -> State {
    try_h1(
        "HOST-EDIT-ABSOLUTE-H1",
        "GET http://admin.e.test/x HTTP/1.1\r\nHost: admin.e.test\r\n\r\n",
        "GET /x HTTP/1.1",
        PINNED,
    )
}

/// A `Host` request header edit with an absolute-form target: the same.
#[test]
fn test_request_host_edit_absolute_form_h1() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "Host edit: an absolute-form target reaches the backend in origin form",
            try_request_host_edit_absolute_form_h1,
        ),
        State::Success
    );
}

fn try_rewrite_host_origin_form_h1() -> State {
    try_h1(
        "REWRITE-ORIGIN-H1",
        "GET /x HTTP/1.1\r\nHost: admin.c.test\r\n\r\n",
        "GET /x HTTP/1.1",
        PINNED,
    )
}

/// Control: an origin-form request to the rewriting frontend is forwarded as
/// before the change.
#[test]
fn test_rewrite_host_origin_form_h1() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "rewrite_host: an origin-form request is forwarded unchanged",
            try_rewrite_host_origin_form_h1,
        ),
        State::Success
    );
}

fn try_rewrite_host_h2c() -> State {
    let name = "REWRITE-H2C";
    let (mut worker, front_address, mut backend) = setup(name);

    let backend_thread = std::thread::spawn(move || {
        let head = serve_one(&mut backend);
        backend.disconnect();
        head
    });
    let outcome = h2c_get(front_address, "admin.c.test", "/x");
    let head = backend_thread
        .join()
        .expect("the backend thread must not panic");
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let Some(head) = head else {
        println!("{name}: the backend received no request head, client got {outcome:?}");
        return State::Fail;
    };
    let (request_line, hosts) = request_line_and_hosts(&head);
    if request_line == "GET /x HTTP/1.1"
        && hosts == [PINNED]
        && outcome == Ok(StatusCode::OK)
        && stopped
    {
        State::Success
    } else {
        println!(
            "{name}: backend saw {request_line:?} with Host {hosts:?}; client got {outcome:?}; \
             stopped={stopped}\n{head}"
        );
        State::Fail
    }
}

/// Control: an HTTP/2 request to the rewriting frontend reaches the HTTP/1.1
/// backend as `GET /x HTTP/1.1` with `Host: pinned.internal`, as before.
#[test]
fn test_rewrite_host_h2c() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "rewrite_host: an HTTP/2 request is forwarded unchanged",
            try_rewrite_host_h2c,
        ),
        State::Success
    );
}

fn try_absolute_form_without_rewrite_h1() -> State {
    try_h1(
        "NO-REWRITE-ABSOLUTE-H1",
        "GET http://plain.test/x HTTP/1.1\r\nHost: plain.test\r\n\r\n",
        "GET http://plain.test/x HTTP/1.1",
        "plain.test",
    )
}

/// Control: a frontend that rewrites no authority forwards an absolute-form
/// target as the client sent it, since it names the same authority as `Host`.
#[test]
fn test_absolute_form_without_rewrite_h1() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "no rewrite: an absolute-form target is forwarded as sent",
            try_absolute_form_without_rewrite_h1,
        ),
        State::Success
    );
}
