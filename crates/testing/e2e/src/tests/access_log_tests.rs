//! End-to-end coverage for the values a client writes in an ASCII access-log
//! line: the authority, the method, the path and the user agent.
//!
//! The formatter that escapes them has its own unit tests
//! (`crates/command/src/logging/display.rs`). What only a running worker can show is
//! that the values of a real request reach the line through that formatter,
//! whichever parser accepted them: the HTTP/1.1 one, which lets a `Host` line
//! hold spaces and a user agent hold a tab, and the HTTP/2 one, which lets a
//! `:path`, an `:authority` and a user agent hold any non-ASCII character.
//!
//! One worker serves both protocols on a cleartext listener
//! (`h2c_prior_knowledge`), logs to a file ([`WorkerLogCapture`]), and each
//! request is sent as raw bytes: no client library would write them.

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{ActivateListener, ListenerType, RequestHttpFrontend, request::RequestType},
    scm_socket::Listeners,
};

use super::{
    h2_utils::{H2_FRAME_HEADERS, H2_FRAME_RST_STREAM, H2Frame, decode_status, parse_h2_frames},
    tests::create_local_address,
};
use crate::{
    mock::{
        aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend, client::Client,
        sync_backend::Backend as SyncBackend,
    },
    port_registry::{
        attach_reserved_http_listener, attach_reserved_tcp_listener, bind_std_listener,
    },
    sozu::{log_capture::WorkerLogCapture, worker::Worker},
    tests::{State, repeat_until_error_or},
};

/// The HTTP/2 client connection preface (RFC 9113 §3.4).
const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Budget for one request/response exchange.
const EXCHANGE_BUDGET: Duration = Duration::from_secs(5);

/// The tag of the worker, which every line of its log carries.
const WORKER_TAG: &str = "ACCESS-LOG-VALUES";

/// A path that holds a line separator (U+2028) and four ideographic spaces
/// (U+3000): to a reader that splits lines and columns the Unicode way, a
/// second line with columns of its own.
const PATH_WITH_A_LINE: &str =
    "/real\u{2028}FORGED-LINE\u{3000}localhost\u{3000}GET\u{3000}/admin\u{3000}200";
const PATH_WITH_A_LINE_ESCAPED: &str =
    "/real%E2%80%A8FORGED-LINE%E3%80%80localhost%E3%80%80GET%E3%80%80/admin%E3%80%80200";

/// Read until the peer closes, `done` holds on what arrived, or the budget
/// elapses, across as many reads as the answer takes.
fn read_until(stream: &mut TcpStream, done: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");
    let started = Instant::now();
    let mut received = Vec::new();
    let mut buf = [0u8; 4096];
    while started.elapsed() < EXCHANGE_BUDGET {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
        if done(&received) {
            break;
        }
    }
    received
}

/// Send one HTTP/1.1 request as written and return the status of the answer.
fn h1_status(front_address: SocketAddr, request: &[u8]) -> Option<u16> {
    let mut client = TcpStream::connect(front_address).expect("connect to sozu");
    client.write_all(request).expect("send the request");
    let answer = read_until(&mut client, |received| {
        received.windows(4).any(|window| window == b"\r\n\r\n")
    });
    let status_line = answer.split(|byte| *byte == b'\r').next()?;
    std::str::from_utf8(status_line)
        .ok()?
        .split(' ')
        .nth(1)?
        .parse()
        .ok()
}

/// One field of an HPACK block, as a literal without indexing whose name is
/// new (RFC 7541 §6.2.2), no Huffman coding: every byte of `value` is sent as
/// it is.
fn literal(name: &[u8], value: &[u8]) -> Vec<u8> {
    assert!(name.len() < 127 && value.len() < 127, "one-byte lengths");
    let mut field = vec![0x00, name.len() as u8];
    field.extend_from_slice(name);
    field.push(value.len() as u8);
    field.extend_from_slice(value);
    field
}

/// Send one HTTP/2 request by prior knowledge and return the status of the
/// answer, `None` when the stream was reset or nothing came back.
fn h2_status(front_address: SocketAddr, fields: &[(&[u8], &[u8])]) -> Option<u16> {
    let mut client = TcpStream::connect(front_address).expect("connect to sozu");
    let mut request = PREFACE.to_vec();
    request.extend_from_slice(&H2Frame::settings(&[]).encode());
    let block: Vec<u8> = fields
        .iter()
        .flat_map(|(name, value)| literal(name, value))
        .collect();
    request.extend_from_slice(&H2Frame::headers(1, block, true, true).encode());
    client.write_all(&request).expect("send the request");
    let on_stream_one = |frame: &(u8, u8, u32, Vec<u8>)| {
        frame.2 == 1 && (frame.0 == H2_FRAME_HEADERS || frame.0 == H2_FRAME_RST_STREAM)
    };
    let answer = read_until(&mut client, |received| {
        parse_h2_frames(received).iter().any(on_stream_one)
    });
    parse_h2_frames(&answer)
        .iter()
        .find(|frame| on_stream_one(frame))
        .filter(|frame| frame.0 == H2_FRAME_HEADERS)
        .and_then(|frame| decode_status(&frame.3))
}

/// The part of an access-log line this test reads: what follows the prompt
/// (timestamp, pid, level, tag) and its tab.
fn body(line: &str) -> &str {
    line.split_once('\t').map_or(line, |(_prompt, body)| body)
}

/// `body` with its trace column written `None`, as a build without the
/// `opentelemetry` feature writes it. With the feature, Sōzu writes there
/// `Some(<trace id> <span id> <parent id or ->)`, ids it draws for each
/// request, so the end a line must have is compared on this form.
///
/// The column follows the `]` of the tags, and no client value can hold
/// `] Some(`: the space is escaped in every field this test fills. A
/// column that does not hold three ids is left as it is, and the
/// comparison fails on it.
fn with_trace_column_as_none(body: &str) -> String {
    const OPEN: &str = "] Some(";
    let Some(open) = body.find(OPEN) else {
        return body.to_owned();
    };
    let ids_start = open + OPEN.len();
    let Some(ids_len) = body[ids_start..].find(')') else {
        return body.to_owned();
    };
    let ids: Vec<&str> = body[ids_start..ids_start + ids_len].split(' ').collect();
    let are_ids = ids.len() == 3
        && ids.iter().all(|id| {
            *id == "-" || (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        });
    if !are_ids {
        return body.to_owned();
    }
    format!(
        "{}] None{}",
        &body[..open],
        &body[ids_start + ids_len + 1..]
    )
}

/// To SEE THIS RED, write the three endpoint fields as they are again in
/// `EndpointRecord`'s `Display` (`authority.unwrap_or("-")` and so on) and
/// copy every byte but the space and the brackets in `EscapedUserAgent`
/// (`crates/command/src/logging/display.rs`), which is what `main` did. Measured on
/// one iteration: the seven requests get the same answers, and six of the
/// seven lines fail, every one but the control, the first one with
/// `… http localhost GET /admin 200 | H1::Complete [forged] GET /h1 400 | H1::Complete`
/// in place of the one column expected.
fn try_access_log_client_values_stay_in_their_column() -> State {
    let front_address = create_local_address();
    let capture = WorkerLogCapture::new("access-log-values");
    let (config, listeners, state) = Worker::empty_http_config(front_address);
    let mut worker = Worker::start_new_worker_owned_with_logging(
        WORKER_TAG,
        config,
        listeners,
        state,
        &capture.target(),
        "info",
    );

    let mut builder = ListenerBuilder::new_http(front_address.into());
    builder.with_h2c_prior_knowledge(true);
    worker.send_proxy_request_type(RequestType::AddHttpListener(
        builder.to_http(None).expect("valid HTTP listener"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address)
    }));
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    let mut backend = AsyncBackend::spawn_detached_backend(
        "ACCESS-LOG-VALUES-BACKEND",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );
    worker.read_to_last();

    // Each request with the status it must get and the end of the line it
    // must log. The status of the two HTTP/2 requests whose path or user
    // agent holds non-ASCII characters is the backend's to choose, so it is
    // read from the answer.
    let mut expected: Vec<(&str, Option<u16>, String)> = Vec::new();

    let status = h1_status(
        front_address,
        b"GET /ok HTTP/1.1\r\nHost: localhost\r\nUser-Agent: curl/8.18.0 (x86_64) [en]\r\n\
          Connection: close\r\n\r\n",
    );
    expected.push((
        "control",
        status,
        "[user-agent=curl/8.18.0_(x86_64)_{en}] None http localhost GET /ok 200 | H1::Complete"
            .to_owned(),
    ));

    let status = h1_status(
        front_address,
        b"GET /h1 HTTP/1.1\r\nHost: localhost GET /admin 200 | H1::Complete [forged]\r\n\r\n",
    );
    expected.push((
        "h1 host with a group of columns",
        status,
        "[] None http localhost%20GET%20/admin%20200%20|%20H1::Complete%20[forged] GET /h1 \
         400 | H1::Complete"
            .to_owned(),
    ));

    let status = h1_status(front_address, b"GET /empty HTTP/1.1\r\nHost:\r\n\r\n");
    expected.push((
        "h1 empty host",
        status,
        "[] None http - GET /empty 400 | H1::Complete".to_owned(),
    ));

    let status = h1_status(
        front_address,
        b"GET /ua HTTP/1.1\r\nHost: localhost\r\n\
          User-Agent: a\tb] None http evil.example GET /admin 200 | H1::Complete [x\r\n\
          Connection: close\r\n\r\n",
    );
    expected.push((
        "h1 user agent with a tab",
        status,
        "[user-agent=a%09b}_None_http_evil.example_GET_/admin_200_|_H1::Complete_{x] None \
         http localhost GET /ua 200 | H1::Complete"
            .to_owned(),
    ));

    let status = h2_status(
        front_address,
        &[
            (b":method", b"GET"),
            (b":scheme", b"http"),
            (b":authority", b"localhost"),
            (b":path", PATH_WITH_A_LINE.as_bytes()),
        ],
    );
    expected.push((
        "h2 path with a line",
        status,
        format!(
            "[] None http localhost GET {PATH_WITH_A_LINE_ESCAPED} {} | H2::Complete",
            status.map_or_else(|| "-".to_owned(), |status| status.to_string())
        ),
    ));

    let status = h2_status(
        front_address,
        &[
            (b":method", b"GET"),
            (b":scheme", b"http"),
            (
                b":authority",
                b"localhost GET /admin 200 | H2::Complete [forged]",
            ),
            (b":path", b"/real-path"),
        ],
    );
    expected.push((
        "h2 authority with a group of columns",
        status,
        "[] None http localhost%20GET%20/admin%20200%20|%20H2::Complete%20[forged] GET \
         /real-path 400 | H2::Complete"
            .to_owned(),
    ));

    let status = h2_status(
        front_address,
        &[
            (b":method", b"GET"),
            (b":scheme", b"http"),
            (b":authority", b"localhost"),
            (b":path", b"/ua2"),
            (b"user-agent", "curl\u{2028}FORGED-LINE\u{3000}x".as_bytes()),
        ],
    );
    expected.push((
        "h2 user agent with a line",
        status,
        "[user-agent=curl%E2%80%A8FORGED-LINE%E3%80%80x] None http localhost GET /ua2 200 | \
         H2::Complete"
            .to_owned(),
    ));

    worker.soft_stop();
    // Joins the worker thread, which is what flushes the file behind the
    // capture: read it only after this returns.
    let stopped = worker.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    let statuses: Vec<(&str, Option<u16>)> = expected
        .iter()
        .map(|(label, status, _)| (*label, *status))
        .collect();
    println!("{WORKER_TAG} - statuses: {statuses:?}");
    let answered = statuses
        .iter()
        .map(|(_, status)| *status)
        .collect::<Vec<_>>();
    let answers_ok = answered[0] == Some(200)
        && answered[1] == Some(400)
        && answered[2] == Some(400)
        && answered[3] == Some(200)
        && answered[4].is_some()
        && answered[5] == Some(400)
        && answered[6] == Some(200);

    let lines = capture.lines_containing("-ACCESS");
    for line in &lines {
        println!("{WORKER_TAG} - access: {:?}", body(line));
    }
    let mut lines_ok = lines.len() == expected.len();
    if !lines_ok {
        println!(
            "{WORKER_TAG} - {} access lines for {} requests",
            lines.len(),
            expected.len()
        );
    }
    // The requests are sequential, each on a connection of its own that is
    // closed before the next one: the lines come in the order they were sent.
    let columns_of_the_control = lines.first().map(|line| body(line).split(' ').count());
    for (line, (label, _, end)) in lines.iter().zip(&expected) {
        let body = body(line);
        // Sōzu writes its durations with a `μ`; nothing else of a line is
        // outside printable ASCII and the space.
        let only_what_sozu_writes = body
            .chars()
            .all(|character| character == ' ' || character == 'μ' || character.is_ascii_graphic());
        let same_columns = Some(body.split(' ').count()) == columns_of_the_control;
        let expected_end = with_trace_column_as_none(body).ends_with(end.as_str());
        if !(only_what_sozu_writes && same_columns && expected_end) {
            println!(
                "{WORKER_TAG} - FAIL {label}: only_what_sozu_writes={only_what_sozu_writes} \
                 same_columns={same_columns} expected_end={expected_end}\n  line    : \
                 {body:?}\n  expected: {end:?}"
            );
            lines_ok = false;
        }
    }

    if answers_ok && lines_ok && stopped {
        State::Success
    } else {
        println!("{WORKER_TAG} - answers_ok={answers_ok} lines_ok={lines_ok} stopped={stopped}");
        State::Fail
    }
}

/// The path of the second request, longer than what the log file waits for
/// before it is written (`MultiLineWriter`, `crates/command/src/writer.rs`).
const LONG_PATH_LENGTH: usize = 12_000;

fn try_access_log_keeps_a_long_path_in_its_line() -> State {
    let front_address = create_local_address();
    let capture = WorkerLogCapture::new("access-log-long-path");
    let (config, listeners, state) = Worker::empty_http_config(front_address);
    let mut worker = Worker::start_new_worker_owned_with_logging(
        WORKER_TAG,
        config,
        listeners,
        state,
        &capture.target(),
        "info",
    );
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
    worker.read_to_last();

    // No frontend takes them, so each one is answered 404 and logged.
    let paths = [
        "/before".to_owned(),
        format!("/{}", "a".repeat(LONG_PATH_LENGTH - 1)),
        "/after".to_owned(),
    ];
    let statuses = paths.each_ref().map(|path| {
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        h1_status(front_address, request.as_bytes())
    });
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    // What a reader takes for the lines of three requests: each begins with
    // the prompt of the logger, and ends with the request it is about.
    let lines = capture.lines_containing("-ACCESS");
    let lines_ok = lines.len() == paths.len()
        && lines.iter().zip(&paths).all(|(line, path)| {
            let end = format!("] None http localhost GET {path} 404 | H1::Complete");
            line.starts_with("20") && with_trace_column_as_none(line).ends_with(&end)
        });
    if statuses == [Some(404); 3] && lines_ok && stopped {
        State::Success
    } else {
        println!("{WORKER_TAG} - statuses={statuses:?} stopped={stopped} lines={lines:#?}");
        State::Fail
    }
}

/// Two requests on one connection: a backend serves the first, and no frontend
/// takes the second. The line of the second names no cluster and no backend,
/// those of the first in particular, and its 404 is not counted on that
/// cluster.
///
/// TO SEE THIS RED: in `HttpContext::reset`
/// (`crates/proto/src/protocol/kawa_h1/editor.rs`), keep `cluster_id`,
/// `backend_id` and `backend_address`.
fn try_access_log_of_a_404_names_no_backend() -> State {
    let front_address = create_local_address();
    let capture = WorkerLogCapture::new("access-log-404");
    let (config, listeners, state) = Worker::empty_http_config(front_address);
    let mut worker = Worker::start_new_worker_owned_with_logging(
        WORKER_TAG,
        config,
        listeners,
        state,
        &capture.target(),
        "info",
    );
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
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address)
    }));
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    let mut backend = AsyncBackend::spawn_detached_backend(
        "ACCESS-LOG-404-BACKEND",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );
    worker.read_to_last();

    let mut client = TcpStream::connect(front_address).expect("connect to sozu");
    let answers = [
        ("GET /served HTTP/1.1\r\nHost: localhost\r\n\r\n", "pong"),
        ("GET /unknown HTTP/1.1\r\nHost: nobody\r\n\r\n", "404"),
    ]
    .map(|(request, end)| {
        client
            .write_all(request.as_bytes())
            .expect("send the request");
        let answer = read_until(&mut client, |received| {
            String::from_utf8_lossy(received).contains(end)
        });
        String::from_utf8_lossy(&answer).into_owned()
    });
    drop(client);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let _ = backend.stop_and_get_aggregator();

    let lines = capture.lines_containing("-ACCESS");
    let answers_ok =
        answers[0].starts_with("HTTP/1.1 200") && answers[1].starts_with("HTTP/1.1 404");
    let lines_ok = matches!(&lines[..], [served, unknown]
        if body(served).contains(" cluster_0 cluster_0-0]")
            && body(served).contains("GET /served 200")
            && body(unknown).contains(" - -]")
            && !body(unknown).contains("cluster_0")
            && body(unknown).contains("GET /unknown 404"));
    if answers_ok && lines_ok && stopped {
        State::Success
    } else {
        println!("{WORKER_TAG} - answers={answers:?} stopped={stopped} lines={lines:#?}");
        State::Fail
    }
}

/// One HTTP/2 request with a user agent in Latin-1 and an `X-Request-Id` that
/// is no text at all. Both are legal field values (RFC 9110 §5.5) and neither
/// is UTF-8.
fn try_access_log_holds_a_value_that_is_not_utf8() -> State {
    let front_address = create_local_address();
    let capture = WorkerLogCapture::new("access-log-not-utf8");
    let (config, listeners, state) = Worker::empty_http_config(front_address);
    let mut worker = Worker::start_new_worker_owned_with_logging(
        WORKER_TAG,
        config,
        listeners,
        state,
        &capture.target(),
        "info",
    );
    let mut builder = ListenerBuilder::new_http(front_address.into());
    builder.with_h2c_prior_knowledge(true);
    worker.send_proxy_request_type(RequestType::AddHttpListener(
        builder.to_http(None).expect("valid HTTP listener"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address)
    }));
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    let mut backend = AsyncBackend::spawn_detached_backend(
        "ACCESS-LOG-NOT-UTF8-BACKEND",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pong"),
    );
    worker.read_to_last();

    let status = h2_status(
        front_address,
        &[
            (b":method", b"GET"),
            (b":scheme", b"http"),
            (b":authority", b"localhost"),
            (b":path", b"/latin-1"),
            (b"user-agent", b"caf\xe9 1.0"),
            (b"x-request-id", b"\xff\xa0"),
        ],
    );
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let _ = backend.stop_and_get_aggregator();

    let lines = capture.lines_containing("-ACCESS");
    let line_ok = matches!(&lines[..], [line]
    if with_trace_column_as_none(body(line)).ends_with(
        "[user-agent=caf%E9_1.0] None http localhost GET /latin-1 200 | H2::Complete"
    ));
    if status == Some(200) && line_ok && stopped {
        State::Success
    } else {
        println!("{WORKER_TAG} - status={status:?} stopped={stopped} lines={lines:#?}");
        State::Fail
    }
}

/// `with_trace_column_as_none` reads the trace column of a build with the
/// `opentelemetry` feature, here a line that build logged for the control
/// request, and leaves every other line as it is.
///
/// TO SEE THIS RED: return `body.to_owned()` at once. Measured: the first
/// assertion fails, the line still holding `Some(0f1d… ed3d… -)`.
#[test]
fn the_trace_column_is_compared_as_none() {
    let traced = "[01MA4A0P5EZZP2AMT3TGTZBYSM 01MA4A0P5D58QJHQX8D70R4Z9F cluster_0 cluster_0-0] \
                  127.0.0.1:58992 127.0.0.1:20020 10ms/10ms/376μs/36μs/31μs 95 79 \
                  [user-agent=curl/8.18.0_(x86_64)_{en}] \
                  Some(0f1d559e4661c46fa8de75845bccbbdb ed3d568097056581 -) \
                  http localhost GET /ok 200 | H1::Complete";
    assert!(
        with_trace_column_as_none(traced).ends_with(
            "[user-agent=curl/8.18.0_(x86_64)_{en}] None http localhost GET /ok 200 | H1::Complete"
        ),
        "{}",
        with_trace_column_as_none(traced)
    );
    let untraced = "[a b - -] 127.0.0.1:1 - 1μs 1 1 [] None http - GET /empty 400 | H1::Complete";
    assert_eq!(with_trace_column_as_none(untraced), untraced);
    let not_ids = "[a b - -] 127.0.0.1:1 - 1μs 1 1 [] Some(forged) http - GET / 400 | H1::Complete";
    assert_eq!(with_trace_column_as_none(not_ids), not_ids);
}

/// Seven requests, HTTP/1.1 and HTTP/2, whose `Host`, `:authority`, `:path`
/// or user agent hold what a reader of the access log takes for a separator:
/// each logs one line, of as many columns as an ordinary request, holding
/// nothing but what Sōzu writes.
///
/// Two consecutive clean runs: the test is deterministic, the second run
/// only shows that nothing of the first one leaks into the next worker.
#[test]
fn test_access_log_client_values_stay_in_their_column() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "Access log: a client's values stay in their column",
            try_access_log_client_values_stay_in_their_column,
        ),
        State::Success
    );
}

/// A client chooses how long its path is. In a log file, a path longer than
/// the buffer of the writer used to come before the beginning of its own
/// line, so the client chose how a line begins.
///
/// TO SEE THIS RED: in `MultiLineWriter::write`
/// (`crates/command/src/writer.rs`), drop `self.buf.is_empty()`. The line of
/// the second request then begins with its path.
#[test]
fn test_access_log_keeps_a_long_path_in_its_line() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "Access log: a long path stays in its line",
            try_access_log_keeps_a_long_path_in_its_line,
        ),
        State::Success
    );
}

#[test]
fn test_access_log_of_a_404_names_no_backend() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "the access log of a 404 behind a request that a backend served",
            try_access_log_of_a_404_names_no_backend
        ),
        State::Success
    );
}

/// The access log holds the user agent of a client that does not write UTF-8,
/// each octet that is not text as `%XX`, and the worker outlives such an
/// `X-Request-Id`.
///
/// TO SEE THIS RED: in `HttpContext::on_request_headers`
/// (`crates/proto/src/protocol/kawa_h1/editor.rs`), record the two values with
/// `.and_then(|data| from_utf8(data).ok())` again. The worker panics on the
/// `X-Request-Id`; without that header, the line has no user agent.
#[test]
fn test_access_log_holds_a_value_that_is_not_utf8() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "Access log: a value that is not UTF-8",
            try_access_log_holds_a_value_that_is_not_utf8,
        ),
        State::Success
    );
}

/// The access log says which timer ended a request: the head of the first
/// one never ends, and the backend of the second one never answers. The 504
/// page leaves out `Connection: close`, so the third request comes on the
/// connection of the second, and its line says that it completed.
fn try_access_log_names_the_timer_that_ended_a_request() -> State {
    let front_address = create_local_address();
    let capture = WorkerLogCapture::new("access-log-timeouts");
    let (config, listeners, state) = Worker::empty_http_config(front_address);
    let mut worker = Worker::start_new_worker_owned_with_logging(
        WORKER_TAG,
        config,
        listeners,
        state,
        &capture.target(),
        "info",
    );
    let mut listener = ListenerBuilder::new_http(front_address.into())
        .with_request_timeout(Some(1))
        .with_back_timeout(Some(1))
        .to_http(None)
        .expect("valid HTTP listener");
    listener.answers.insert(
        "504".to_owned(),
        "HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n".to_owned(),
    );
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
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address)
    }));
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    // The kernel accepts the connection of Sōzu, and nobody reads it.
    let _silent_backend = bind_std_listener(back_address, "silent backend");
    worker.read_to_last();

    let late = h1_status(front_address, b"GET /late HTTP/1.1\r\nHost: loc");

    let mut client = TcpStream::connect(front_address).expect("connect to sozu");
    let mut exchange = |request: &[u8]| {
        client.write_all(request).expect("send the request");
        let answer = read_until(&mut client, |received| {
            received.windows(4).any(|window| window == b"\r\n\r\n")
        });
        String::from_utf8_lossy(&answer).into_owned()
    };
    let silent = exchange(b"GET /silent HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let next = exchange(b"GET /next HTTP/1.1\r\nHost: unknown\r\n\r\n");
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let answers_ok = late == Some(408)
        && silent.starts_with("HTTP/1.1 504 ")
        && next.starts_with("HTTP/1.1 404 ");
    let lines = capture.lines_containing("-ACCESS");
    let lines_ok = lines.len() == 3
        && lines
            .iter()
            .zip([
                " 408 | client_timeout",
                " localhost GET /silent 504 | backend_timeout",
                " unknown GET /next 404 | H1::Complete",
            ])
            .all(|(line, end)| line.ends_with(end));
    if answers_ok && lines_ok && stopped {
        State::Success
    } else {
        println!(
            "{WORKER_TAG} - late={late:?} silent={silent:?} next={next:?} stopped={stopped} \
             lines={lines:#?}"
        );
        State::Fail
    }
}

/// An operator who looks for `client_timeout` or `backend_timeout` in the
/// access log finds the requests a timer ended, and none but those.
///
/// TO SEE THIS RED: in `Stream::generate_access_log`
/// (`crates/proto/src/protocol/mux/stream.rs`), prefer the message of the
/// caller: the first two lines end with `H1::Complete`. Or drop
/// `self.access_log_message = None` from `HttpContext::reset`
/// (`crates/proto/src/protocol/kawa_h1/editor.rs`), with the assertion that
/// names it: the third line ends with `backend_timeout`.
#[test]
fn test_access_log_names_the_timer_that_ended_a_request() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "Access log: the timer that ended a request",
            try_access_log_names_the_timer_that_ended_a_request,
        ),
        State::Success
    );
}

/// Sessions that no peer ends. The backend of the first one is silent for longer than
/// `back_timeout`, the cluster of the second one has no backend, and the worker stops
/// while a TCP session and a WebSocket one wait for their peers.
fn try_access_log_tells_of_the_sessions_that_sozu_ends() -> State {
    let fronts = [(); 4].map(|()| create_local_address());
    let [silent_front, lonely_front, kept_front, websocket_front] = fronts;
    let mut listeners = Listeners::default();
    for front in [silent_front, lonely_front, kept_front] {
        attach_reserved_tcp_listener(&mut listeners, front);
    }
    attach_reserved_http_listener(&mut listeners, websocket_front);
    let capture = WorkerLogCapture::new("access-log-ends");
    let (config, listeners, state) = Worker::empty_config_with_listeners(listeners);
    let mut worker = Worker::start_new_worker_owned_with_logging(
        WORKER_TAG,
        config,
        listeners,
        state,
        &capture.target(),
        "info",
    );
    let clusters = ["silent", "lonely", "kept", "websocket"];
    for (cluster, front) in clusters.into_iter().zip(fronts) {
        let (listener, proxy, frontend) = if front == websocket_front {
            (
                RequestType::AddHttpListener(
                    ListenerBuilder::new_http(front.into())
                        .to_http(None)
                        .expect("valid HTTP listener"),
                ),
                ListenerType::Http,
                RequestType::AddHttpFrontend(Worker::default_http_frontend(cluster, front)),
            )
        } else {
            let back_timeout = (front == silent_front).then_some(1);
            (
                RequestType::AddTcpListener(
                    ListenerBuilder::new_tcp(front.into())
                        .with_back_timeout(back_timeout)
                        .to_tcp(None)
                        .expect("valid TCP listener"),
                ),
                ListenerType::Tcp,
                RequestType::AddTcpFrontend(Worker::default_tcp_frontend(cluster, front)),
            )
        };
        worker.send_proxy_request_type(listener);
        worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: front.into(),
            proxy: proxy.into(),
            from_scm: false,
        }));
        worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(cluster)));
        worker.send_proxy_request_type(frontend);
    }
    let [_silent, mut kept, mut websocket] = [
        ("silent", ""),
        ("kept", "pong"),
        (
            "websocket",
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\
             Upgrade: websocket\r\n\r\n",
        ),
    ]
    .map(|(cluster, answer)| {
        let address = create_local_address();
        let id = format!("{cluster}-0");
        let backend = Worker::default_backend(cluster, id, address, None);
        worker.send_proxy_request_type(RequestType::AddBackend(backend));
        let mut backend = SyncBackend::new(cluster, address, answer);
        backend.connect();
        backend
    });
    worker.read_to_last();

    let open = |front: SocketAddr, request: &str, backend: &mut SyncBackend| {
        let mut client = Client::new("client", front, request);
        client.connect();
        client.send();
        backend.accept(0);
        backend.receive(0);
        backend.send(0);
        (client.receive(), client)
    };
    let (pong, _kept_client) = open(kept_front, "ping", &mut kept);
    let upgrade = "GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\n\
                   Upgrade: websocket\r\n\r\n";
    let (switched, _websocket_client) = open(websocket_front, upgrade, &mut websocket);
    let answers_ok = pong.as_deref() == Some("pong")
        && switched.is_some_and(|answer| answer.starts_with("HTTP/1.1 101 "));
    for front in [lonely_front, silent_front] {
        let mut client = TcpStream::connect(front).expect("connect to sozu");
        client.write_all(b"ping").expect("send a first byte");
        assert_eq!(read_until(&mut client, |_| false), b"", "nobody answers");
    }
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let lines = capture.lines_containing("-ACCESS");
    let expected = [
        (
            " lonely -] ",
            "ERROR-ACCESS",
            " TCP - | no backend available",
        ),
        (
            " silent silent-0] ",
            "ERROR-ACCESS",
            " TCP - | backend socket timeout",
        ),
        (" kept kept-0] ", "ERROR-ACCESS", " TCP - | session close"),
        (
            " websocket websocket-0] ",
            "INFO-ACCESS",
            " GET /ws 101 | H1::Upgrade",
        ),
        (
            " websocket websocket-0] ",
            "ERROR-ACCESS",
            " GET /ws 101 | session close",
        ),
    ];
    let lines_ok = lines.len() == expected.len()
        && expected.iter().all(|(named, level, end)| {
            let is_told =
                |line: &String| line.contains(named) && line.contains(level) && line.ends_with(end);
            lines.iter().any(is_told)
        });
    if answers_ok && lines_ok && stopped {
        State::Success
    } else {
        println!("{WORKER_TAG} - answers_ok={answers_ok} stopped={stopped} lines={lines:#?}");
        State::Fail
    }
}

/// An operator finds in the access log the sessions that Sōzu ends itself, TCP and
/// WebSocket ones, with the reason. They left no trace there.
///
/// TO SEE THIS RED: delete the call to `log_end` in `TcpSession::timeout`,
/// `TcpSession::dial_backend` or `TcpSession::close` (`crates/proto/src/tcp.rs`), or the
/// call to `log_request` in `Pipe::close` (`crates/proto/src/protocol/pipe.rs`).
#[test]
fn test_access_log_tells_of_the_sessions_that_sozu_ends() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "Access log: the sessions that Sōzu ends itself",
            try_access_log_tells_of_the_sessions_that_sozu_ends,
        ),
        State::Success
    );
}
