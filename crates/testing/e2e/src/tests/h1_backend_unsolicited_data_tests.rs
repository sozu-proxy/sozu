//! Bytes an HTTP/1.1 backend sends with no request outstanding never answer
//! a request.
//!
//! HTTP/1.1 has no request identifier: a response belongs to a request by
//! its position on the connection (RFC 9112 §9.2). The same section closes
//! the gap that leaves: "If a client receives data on a connection that
//! doesn't have outstanding requests, the client MUST NOT consider that data
//! to be a valid response; the client SHOULD close the connection, since
//! message delimitation is now ambiguous".
//!
//! Sōzu keeps a backend connection in its session's keep-alive pool once a
//! response has ended, and reads nothing from it while it is there. Before
//! this rule was applied, whatever the backend wrote in the meantime waited
//! in the kernel and was parsed as the answer to the next request attached
//! to the connection. The client then received a response to a request it
//! never made, and every later response on that connection answered the
//! request before its own: the response queue stayed shifted by one. A
//! backend writes out of turn through a response-splitting or a smuggling
//! bug of its own, a body sent after a `HEAD` or `304` head, or a
//! `Content-Length` shorter than the body. The victim is the next request
//! of the same client connection, so the shift crosses users wherever a
//! shared hop (a CDN, another reverse proxy) multiplexes several of them
//! onto one connection to Sōzu.
//!
//! Three places now refuse those bytes, all in `crates/proto/src/protocol/mux/`:
//! `ConnectionH1::end_stream` does not pool a connection whose response
//! buffer or socket holds anything past the response,
//! the dead-backend sweep of `Mux::ready_inner` closes a pooled connection
//! as soon as its socket reports input, and `Router::plan_connect` passes
//! over a pooled connection whose input nobody examined yet. Unit coverage
//! lives beside each.
//!
//! Every test here drives a real worker and a backend that answers
//! `seen:<path>` to each request, so a response names the request it
//! answers. Each one first waits until the backend has seen the worker
//! close the connection it wrote out of turn on: bytes that reach the
//! socket in the instant a request is being attached cannot be told from an
//! early response by any HTTP/1.1 client, and that instant is not what
//! these tests are about.
//!
//! Each connection closed for such bytes is counted in
//! `backend.unsolicited_data`, which every test reads from the worker. One
//! kind of out-of-turn write is not an anomaly and is not counted: the `408
//! Request Timeout` a server sends on a connection it times out, just
//! before it closes it.
//!
//! No rule sees such bytes in time when they come behind the next request. Two
//! messages announce them, and are the last ones of their connection: a response
//! with both `Content-Length` and `Transfer-Encoding`, which a proxy between Sōzu
//! and the backend may read as longer than Sōzu does, and a request with
//! trailers, which a backend that does not read them takes for the next request.
//!
//! ## Test list
//! 1. [`test_h1_bytes_a_backend_sends_while_idle_never_answer_the_next_request`]
//! 2. [`test_h1_backend_that_writes_past_its_response_is_not_reused`]
//! 3. [`test_h2_bytes_an_h1_backend_sends_while_idle_never_answer_the_next_stream`]
//! 4. [`test_h1_timeout_notice_on_an_idle_connection_is_closed_and_not_counted`]
//! 5. [`test_h1_a_response_with_two_framings_is_the_last_of_its_backend_connection`]
//! 6. [`test_h2_a_response_with_two_framings_is_the_last_of_its_backend_connection`]
//! 7. [`test_h1_a_request_with_trailers_is_the_last_of_its_backend_connection`]
//! 8. [`test_h2_a_request_with_trailers_is_the_last_of_its_backend_connection`]

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use http_body_util::BodyExt;
use sozu_command_lib::proto::command::{
    QueryMetricsOptions, RequestHttpFrontend, ResponseStatus, filtered_metrics,
    request::RequestType, response_content::ContentType,
};

use super::{
    h2_utils::{
        H2_FLAG_END_STREAM, H2_FRAME_DATA, H2Frame, advance_one_frame, h2_handshake,
        raw_h2_connection, read_all_available, setup_h2_listener_only,
    },
    tests::create_local_address,
};
use crate::{
    mock::{
        EVENT_BUDGET,
        https_client::{HttpsClient, build_h2_client, format_error_chain},
    },
    port_registry::bind_std_listener,
    sozu::worker::Worker,
};

/// How long to wait for something that must happen.
const ARRIVAL: Duration = Duration::from_secs(5);

/// How long the backend waits, once a response is on the wire, before it
/// writes out of turn: long enough for the worker to have forwarded the
/// response and pooled the connection.
const OUT_OF_TURN_DELAY: Duration = EVENT_BUDGET;

/// The response nobody asked for.
const STRAY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nPOISON";

/// The path whose response is followed, [`OUT_OF_TURN_DELAY`] later, by
/// [`STRAY`] on the same connection.
const STRAY_LATER: &str = "/stray-later";

/// The path whose response and [`STRAY`] leave in one `write`.
const STRAY_NOW: &str = "/stray-now";

/// What a server writes on a connection it times out, before it closes it.
const TIMEOUT_NOTICE: &[u8] =
    b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

/// The path whose response is followed, [`OUT_OF_TURN_DELAY`] later, by
/// [`TIMEOUT_NOTICE`] on the same connection. The backend then leaves the
/// connection open, where a real server closes it, so that the close the
/// test waits for can only be the worker's.
const TIMEOUT_NOTICE_LATER: &str = "/timeout-notice-later";

/// The path whose response has two framings. It ends at its last chunk, and a
/// proxy that reads it by its `Content-Length` still has [`STRAY`] to relay:
/// that comes in front of the answer to the next request of the connection.
const TWO_FRAMINGS: &str = "/two-framings";

/// The path whose request has a body and trailers. The backend takes these for a
/// request, which it is slow to answer: [`STRAY`] comes in front of the answer
/// to the next request of the connection.
const TRAILERS: &str = "/trailers";

/// What [`TRAILERS`] is sent behind its head, over HTTP/1.1.
const BODY_AND_TRAILERS: &str = "5\r\nhello\r\n0\r\nX-Sum: 1\r\n\r\n";

/// The counter of connections closed for bytes their backend sent out of
/// turn.
const UNSOLICITED_DATA: &str = "backend.unsolicited_data";

/// What the backend saw, shared with its connection threads.
#[derive(Default)]
struct Seen {
    /// Connections accepted.
    connections: AtomicUsize,
    /// Connections the worker closed: the backend read their EOF or reset.
    closed_by_worker: AtomicUsize,
    /// Out-of-turn writes: [`STRAY`] responses and [`TIMEOUT_NOTICE`]s. The
    /// responses to [`TWO_FRAMINGS`] and [`TRAILERS`] count for one each, whose
    /// [`STRAY`] is still owed.
    strays: AtomicUsize,
    /// `(connection index, request path)`, in arrival order.
    requests: Mutex<Vec<(usize, String)>>,
}

/// An HTTP/1.1 keep-alive backend that answers `seen:<path>` to every
/// request, and writes out of turn: [`STRAY`] after [`STRAY_LATER`] and
/// [`STRAY_NOW`], [`TIMEOUT_NOTICE`] after [`TIMEOUT_NOTICE_LATER`], and
/// [`STRAY`] behind the request that follows [`TWO_FRAMINGS`] or [`TRAILERS`].
/// One thread per connection: the worker dials a second connection while the
/// first is still open.
struct OutOfTurnBackend {
    stop: Arc<AtomicBool>,
    seen: Arc<Seen>,
    acceptor: Option<JoinHandle<()>>,
}

impl OutOfTurnBackend {
    fn start(address: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Seen::default());
        let listener = bind_std_listener(address, "out-of-turn H1 backend");
        listener
            .set_nonblocking(true)
            .expect("the backend listener must be nonblocking");
        let acceptor = {
            let stop = Arc::clone(&stop);
            let seen = Arc::clone(&seen);
            thread::spawn(move || {
                let mut connections = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let index = seen.connections.fetch_add(1, Ordering::SeqCst);
                            let stop = Arc::clone(&stop);
                            let seen = Arc::clone(&seen);
                            connections.push(thread::spawn(move || {
                                serve_connection(stream, index, &stop, &seen)
                            }));
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("the backend listener failed to accept: {e}"),
                    }
                }
                for connection in connections {
                    connection
                        .join()
                        .expect("a backend connection thread panicked");
                }
            })
        };
        Self {
            stop,
            seen,
            acceptor: Some(acceptor),
        }
    }

    /// Wait until `counter` reaches `at_least`, bounded by `within`, and
    /// report whether it did.
    fn wait_for(counter: &AtomicUsize, at_least: usize, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while counter.load(Ordering::SeqCst) < at_least {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// The connection index each request arrived on, by path.
    fn connection_of(&self, path: &str) -> Option<usize> {
        self.seen
            .requests
            .lock()
            .expect("the request log is never poisoned")
            .iter()
            .find(|(_, seen)| seen == path)
            .map(|(connection, _)| *connection)
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(acceptor) = self.acceptor.take() {
            acceptor.join().expect("the backend acceptor panicked");
        }
    }
}

/// Serve one backend connection until the worker closes it or the test
/// stops the backend.
fn serve_connection(mut stream: TcpStream, index: usize, stop: &AtomicBool, seen: &Seen) {
    stream
        .set_nonblocking(false)
        .expect("a backend connection must block on reads");
    stream
        .set_read_timeout(Some(Duration::from_millis(50)))
        .expect("a backend connection must take a read timeout");
    let mut pending = Vec::new();
    let mut owed: &[u8] = &[];
    let mut chunk = [0u8; 4096];
    while !stop.load(Ordering::Relaxed) {
        match stream.read(&mut chunk) {
            Ok(0) => {
                seen.closed_by_worker.fetch_add(1, Ordering::SeqCst);
                return;
            }
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(_) => {
                // A reset: the worker closed a socket that held unread bytes.
                seen.closed_by_worker.fetch_add(1, Ordering::SeqCst);
                return;
            }
        }
        // Every request of these tests is a bodiless GET, but for `TRAILERS`.
        while let Some(end) = pending.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&pending[..end]).into_owned();
            let path = head
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            let mut end = end + 4;
            if path == TRAILERS {
                // Its body holds no empty line: the next one closes its trailers.
                let behind = &pending[end..];
                let Some(closing) = behind.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    break;
                };
                end += closing + 4;
            }
            pending.drain(..end);
            seen.requests
                .lock()
                .expect("the request log is never poisoned")
                .push((index, path.clone()));

            let body = format!("seen:{path}");
            let mut answer = std::mem::take(&mut owed).to_vec();
            if path == TWO_FRAMINGS || path == TRAILERS {
                owed = STRAY;
            }
            if path == TWO_FRAMINGS {
                let chunks = format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
                let length = chunks.len() + owed.len();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\
                     Transfer-Encoding: chunked\r\n\r\n"
                );
                answer.extend(head.bytes().chain(chunks.bytes()));
            } else {
                let length = body.len();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
                answer.extend(head.bytes().chain(body.bytes()));
            }
            if path == STRAY_NOW {
                answer.extend_from_slice(STRAY);
            }
            if stream.write_all(&answer).is_err() {
                return;
            }
            if [STRAY_NOW, TWO_FRAMINGS, TRAILERS].contains(&path.as_str()) {
                seen.strays.fetch_add(1, Ordering::SeqCst);
            }
            let out_of_turn = match path.as_str() {
                STRAY_LATER => Some(STRAY),
                TIMEOUT_NOTICE_LATER => Some(TIMEOUT_NOTICE),
                _ => None,
            };
            if let Some(bytes) = out_of_turn {
                thread::sleep(OUT_OF_TURN_DELAY);
                if stream.write_all(bytes).is_err() {
                    return;
                }
                seen.strays.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}

/// A worker with one plain HTTP listener on `front` and one cluster,
/// `localhost`, whose only backend is at `back`.
fn spawn_http_worker(label: &str, front: SocketAddr, back: SocketAddr) -> Worker {
    let (config, listeners, state) = Worker::empty_http_config(front);
    let mut worker = Worker::start_new_worker_owned(label, config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddHttpListener(
        sozu_command_lib::config::ListenerBuilder::new_http(front.into())
            .to_http(None)
            .expect("the HTTP listener config builds"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(
        sozu_command_lib::proto::command::ActivateListener {
            interface: None,
            address: front.into(),
            proxy: sozu_command_lib::proto::command::ListenerType::Http.into(),
            from_scm: false,
        },
    ));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front)
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back,
        None,
    )));
    worker.read_to_last();
    worker
}

/// The worker's `backend.unsolicited_data` for `cluster_0`: the cluster-level
/// entry and every per-backend entry, summed, since the worker's metric
/// detail decides which of the two carries it. `0` when the counter was
/// never incremented.
fn unsolicited_data_count(worker: &mut Worker) -> i64 {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![String::from("cluster_0")],
        backend_ids: vec![],
        metric_names: vec![String::from(UNSOLICITED_DATA)],
        no_clusters: false,
        workers: false,
    }));
    let expected_id = worker.command_id.last.clone();
    let metrics = loop {
        let response = worker
            .read_proxy_response()
            .expect("the worker must answer the metrics query");
        if response.id != expected_id {
            // An event the worker emitted on its own.
            continue;
        }
        assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
        match response.content.and_then(|content| content.content_type) {
            Some(ContentType::WorkerMetrics(metrics)) => break metrics,
            Some(_) => panic!("the metrics query was answered with another content type"),
            None => panic!("the metrics query was answered without content"),
        }
    };
    let Some(cluster) = metrics.clusters.get("cluster_0") else {
        return 0;
    };
    cluster
        .cluster
        .get(UNSOLICITED_DATA)
        .into_iter()
        .chain(
            cluster
                .backends
                .iter()
                .filter_map(|backend| backend.metrics.get(UNSOLICITED_DATA)),
        )
        .filter_map(|metric| match metric.inner {
            Some(filtered_metrics::Inner::Count(value)) => Some(value),
            _ => None,
        })
        .sum()
}

/// Send one keep-alive `GET path` on `client`, a `POST` for [`TRAILERS`], and
/// read its whole response: the head, then exactly the `Content-Length` it
/// announces, or the one chunk of a [`TWO_FRAMINGS`] response. Returns the body,
/// or what was read when the response never completed.
fn get(client: &mut TcpStream, path: &str) -> Result<String, String> {
    let request = if path == TRAILERS {
        format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n\
             {BODY_AND_TRAILERS}"
        )
    } else {
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n")
    };
    client
        .write_all(request.as_bytes())
        .map_err(|e| format!("the request for {path} could not be written: {e}"))?;
    let deadline = Instant::now() + ARRIVAL;
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(head_end) = received.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&received[..head_end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok());
            let body_start = head_end + 4;
            let body = String::from_utf8_lossy(&received[body_start..]);
            if let Some(length) = length {
                if received.len() >= body_start + length {
                    return Ok(
                        String::from_utf8_lossy(&received[body_start..body_start + length])
                            .into_owned(),
                    );
                }
            } else if !head.contains("transfer-encoding: chunked") {
                return Err(format!("the response to {path} has no framing: {head}"));
            } else if let Some(chunk) = body.strip_suffix("\r\n0\r\n\r\n") {
                let (_size, data) = chunk.split_once("\r\n").unwrap_or_default();
                return Ok(data.to_owned());
            }
        }
        match client.read(&mut chunk) {
            Ok(0) => {
                return Err(format!(
                    "the connection closed before the response to {path} completed: {:?}",
                    String::from_utf8_lossy(&received)
                ));
            }
            Ok(n) => received.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "the response to {path} never completed: {:?}",
                        String::from_utf8_lossy(&received)
                    ));
                }
            }
            Err(e) => return Err(format!("the response to {path} could not be read: {e}")),
        }
    }
}

/// A keep-alive HTTP/1.1 client connection to `front`.
fn h1_client(front: SocketAddr) -> TcpStream {
    let client = TcpStream::connect(front).expect("the client must connect to the listener");
    client
        .set_read_timeout(Some(Duration::from_millis(50)))
        .expect("the client must take a read timeout");
    client
}

/// What one run observed, asserted on once the worker has stopped.
#[derive(Debug)]
struct Outcome {
    /// The body received for each request, in order.
    bodies: Vec<(&'static str, Result<String, String>)>,
    /// The backend wrote out of turn.
    stray_written: bool,
    /// The backend saw the worker close the connection it wrote on.
    closed_by_worker: bool,
    /// Connections the backend accepted.
    connections: usize,
    /// The connection the first and second requests arrived on.
    first_on: Option<usize>,
    second_on: Option<usize>,
    /// The worker's `backend.unsolicited_data` once the requests were
    /// answered.
    counted: i64,
    stopped: bool,
}

impl Outcome {
    /// Every request got the response that names it, on a connection of its
    /// own once the first was tainted, and the stray response went nowhere
    /// but into the counter.
    fn assert_no_stray_answer(&self, label: &str) {
        self.assert_closed_and_redialled(label);
        assert_eq!(
            self.counted, 1,
            "{label}: the one connection closed for stray bytes must be counted once in \
             `{UNSOLICITED_DATA}`, got {self:#?}"
        );
    }

    /// Every request got the response that names it, and the connection the
    /// backend wrote out of turn on was closed and replaced.
    fn assert_closed_and_redialled(&self, label: &str) {
        assert!(
            self.stray_written,
            "{label}: premise: the backend wrote out of turn, got {self:#?}"
        );
        for (path, body) in &self.bodies {
            assert_eq!(
                body.as_deref(),
                Ok(format!("seen:{path}").as_str()),
                "{label}: the response to {path} must be the backend's answer to {path}, \
                 never bytes it sent out of turn, got {self:#?}"
            );
        }
        assert!(
            self.closed_by_worker,
            "{label}: the worker must close the connection its backend wrote out of turn on, \
             got {self:#?}"
        );
        assert_eq!(
            self.connections, 2,
            "{label}: the request after the stray bytes must be dialled a connection of its \
             own, got {self:#?}"
        );
        assert_eq!(self.first_on, Some(0), "{label}: got {self:#?}");
        assert_eq!(
            self.second_on,
            Some(1),
            "{label}: the second request must not travel on the tainted connection, \
             got {self:#?}"
        );
        assert!(self.stopped, "{label}: the worker did not stop cleanly");
    }
}

/// Drive `first` then `/second` and `/third` on one HTTP/1.1 client
/// connection, waiting between the first two for the backend to have
/// written out of turn and to have seen the worker close that connection.
fn run_h1(label: &str, first: &'static str) -> Outcome {
    let front = create_local_address();
    let back = create_local_address();
    let backend = OutOfTurnBackend::start(back);
    let mut worker = spawn_http_worker(label, front, back);
    let mut client = h1_client(front);

    let mut bodies = vec![(first, get(&mut client, first))];
    let stray_written = OutOfTurnBackend::wait_for(&backend.seen.strays, 1, ARRIVAL);
    // Not asserted here: without the fix the worker never closes, and the
    // next response is what shows the damage.
    let closed_by_worker =
        OutOfTurnBackend::wait_for(&backend.seen.closed_by_worker, 1, Duration::from_secs(2));
    for path in ["/second", "/third"] {
        bodies.push((path, get(&mut client, path)));
    }

    let outcome = Outcome {
        bodies,
        stray_written,
        closed_by_worker,
        connections: backend.seen.connections.load(Ordering::SeqCst),
        first_on: backend.connection_of(first),
        second_on: backend.connection_of("/second"),
        counted: unsolicited_data_count(&mut worker),
        stopped: {
            drop(client);
            worker.soft_stop();
            worker.wait_for_server_stop()
        },
    };
    backend.stop();
    println!("{label}: {outcome:#?}");
    outcome
}

/// The response-queue desynchronisation itself: a backend answers, the
/// worker pools the connection, and the backend then writes a second
/// response nobody asked for. The client's next request must be answered
/// by the backend's answer to that request.
///
/// TO SEE THIS RED: drop `|| unsolicited != UnsolicitedInput::Nothing` from
/// `dead` in `Mux::ready_inner` (`crates/proto/src/protocol/mux/mod.rs`) and
/// `&& !backend.has_unexamined_input()` from `Router::plan_connect`
/// (`crates/proto/src/protocol/mux/router.rs`). The worker then leaves the
/// connection in the pool and reuses it: `/second` is answered `POISON`
/// and `/third` is answered `seen:/second`. With the first removed alone,
/// the reuse scan still dials `/second` a connection of its own, and the
/// test fails on the tainted connection never being closed.
#[test]
fn test_h1_bytes_a_backend_sends_while_idle_never_answer_the_next_request() {
    run_h1("H1-UNSOLICITED-IDLE", STRAY_LATER).assert_no_stray_answer("H1-UNSOLICITED-IDLE");
}

/// The surplus arrives in the read that ends the response. The worker used
/// to drop those bytes and pool the connection: the next request happened
/// to be answered correctly, on a connection whose backend had lost track
/// of where its messages end. It is closed instead.
///
/// TO SEE THIS RED: in the `BackendStatus::Connected` arm of
/// `ConnectionH1::end_stream` (`crates/proto/src/protocol/mux/h1.rs`), drop the
/// branch that finds unparsed bytes in the response buffer. The worker of
/// this debug build then stops on the post-condition of
/// `ConnectionH1::end_exchange` (`a pooled connection must hold no byte past
/// its response`). Before the rule existed, the backend saw one connection
/// carry all three requests and never saw it closed.
#[test]
fn test_h1_backend_that_writes_past_its_response_is_not_reused() {
    run_h1("H1-UNSOLICITED-SURPLUS", STRAY_NOW).assert_no_stray_answer("H1-UNSOLICITED-SURPLUS");
}

/// A `408 Request Timeout` on an idle connection is how some servers say
/// they are timing it out. The connection is closed and the next request
/// dialled a new one, as for any byte received out of turn, but a backend
/// doing this does nothing wrong: `backend.unsolicited_data` stays at zero,
/// where the stray response of the first test counts one.
///
/// The backend of this test leaves the connection open after the notice, so
/// the worker sees the notice alone, never a FIN with it. That is the case
/// that needs the notice recognised: a FIN in the same poller report closes
/// the connection without it being examined at all.
///
/// TO SEE THIS RED: drop the `is_request_timeout_status_line` arm of
/// `H1Shell::probe_unsolicited_input` (`crates/proto/src/protocol/mux/h1.rs`).
/// The notice is then counted like a stray response: `counted` is 1.
#[test]
fn test_h1_timeout_notice_on_an_idle_connection_is_closed_and_not_counted() {
    let label = "H1-IDLE-TIMEOUT-NOTICE";
    let outcome = run_h1(label, TIMEOUT_NOTICE_LATER);
    outcome.assert_closed_and_redialled(label);
    assert_eq!(
        outcome.counted, 0,
        "{label}: the notice of a timeout is not a protocol error and must not be counted \
         in `{UNSOLICITED_DATA}`, got {outcome:#?}"
    );
}

/// The same backend behind an HTTP/2 frontend: the streams of one client
/// connection share the session's HTTP/1.1 keep-alive pool, so the stray
/// response would answer the client's next stream.
///
/// TO SEE THIS RED: the two removals of
/// [`test_h1_bytes_a_backend_sends_while_idle_never_answer_the_next_request`].
/// The second stream is then answered `POISON`.
#[test]
fn test_h2_bytes_an_h1_backend_sends_while_idle_never_answer_the_next_stream() {
    let label = "H2-UNSOLICITED-IDLE";
    run_h2(label, STRAY_LATER).assert_no_stray_answer(label);
}

/// A response that carries both `Content-Length` and `Transfer-Encoding` ends
/// at its last chunk (RFC 9112 §6.3 rule 3), unless a proxy between Sōzu and
/// the backend reads it by its length: that one then relays the rest of it, and
/// here that comes behind the next request. The backend connection is closed
/// rather than used again. The client one is kept, since the client gets one
/// framing, and nothing is counted: the backend sent nothing out of turn yet.
///
/// TO SEE THIS RED: in the `BackendStatus::Connected` arm of
/// `ConnectionH1::end_stream` (`crates/proto/src/protocol/mux/h1.rs`), drop
/// `&& !stream_context.response_has_two_framings`. `/second` is then answered
/// `POISON`.
#[test]
fn test_h1_a_response_with_two_framings_is_the_last_of_its_backend_connection() {
    let label = "H1-TWO-FRAMINGS";
    let outcome = run_h1(label, TWO_FRAMINGS);
    outcome.assert_closed_and_redialled(label);
    assert_eq!(outcome.counted, 0, "{label}: got {outcome:#?}");
}

/// The same backend behind an HTTP/2 frontend, whose streams share the pool.
///
/// TO SEE THIS RED: the removal of
/// [`test_h1_a_response_with_two_framings_is_the_last_of_its_backend_connection`].
#[test]
fn test_h2_a_response_with_two_framings_is_the_last_of_its_backend_connection() {
    let label = "H2-TWO-FRAMINGS";
    let outcome = run_h2(label, TWO_FRAMINGS);
    outcome.assert_closed_and_redialled(label);
    assert_eq!(outcome.counted, 0, "{label}: got {outcome:#?}");
}

/// A backend that does not read the trailers of a request takes them for the
/// next one, and answers them. That answer would pass for the one of the request
/// written behind: the backend connection is closed rather than used again.
///
/// TO SEE THIS RED: in the `BackendStatus::Connected` arm of
/// `ConnectionH1::end_stream` (`crates/proto/src/protocol/mux/h1.rs`), drop
/// `&& !stream_context.request_has_trailers`. `/second` is then answered
/// `POISON`.
#[test]
fn test_h1_a_request_with_trailers_is_the_last_of_its_backend_connection() {
    let label = "H1-TRAILERS";
    let outcome = run_h1(label, TRAILERS);
    outcome.assert_closed_and_redialled(label);
    assert_eq!(outcome.counted, 0, "{label}: got {outcome:#?}");
}

/// The same backend behind an HTTP/2 frontend, whose streams share the pool.
///
/// TO SEE THIS RED: the removal of
/// [`test_h1_a_request_with_trailers_is_the_last_of_its_backend_connection`].
#[test]
fn test_h2_a_request_with_trailers_is_the_last_of_its_backend_connection() {
    let label = "H2-TRAILERS";
    let back = create_local_address();
    let backend = OutOfTurnBackend::start(back);
    let (mut worker, front_port, _front_address) = setup_h2_listener_only(label);
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back,
        None,
    )));
    worker.read_to_last();

    let mut client = raw_h2_connection(SocketAddr::from(([127, 0, 0, 1], front_port)));
    h2_handshake(&mut client);
    let bodies = [
        raw_h2_body(&mut client, 1, TRAILERS),
        raw_h2_body(&mut client, 3, "/second"),
    ];
    drop(client);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let second_on = backend.connection_of("/second");
    backend.stop();

    assert_eq!(bodies, ["seen:/trailers", "seen:/second"], "{label}");
    assert_eq!(
        second_on,
        Some(1),
        "{label}: `/second` must be dialled a connection of its own"
    );
    assert!(stopped, "{label}: the worker did not stop cleanly");
}

/// The body of the answer to `path`, asked as the stream `stream_id` of
/// `client`, with a body and trailers for [`TRAILERS`]. The frames are written
/// by hand: the client of [`run_h2`] sends no trailers.
fn raw_h2_body(client: &mut (impl Read + Write), stream_id: u32, path: &str) -> String {
    let with_trailers = path == TRAILERS;
    // `:method` and `:scheme` are fields of the static table (RFC 7541
    // Appendix A). `:path` and `:authority` take their names from it.
    let mut head = vec![if with_trailers { 0x83 } else { 0x82 }, 0x87];
    for (name, value) in [(0x04, path), (0x01, "localhost")] {
        head.extend([name, value.len() as u8]);
        head.extend(value.bytes());
    }
    let mut frames = H2Frame::headers(stream_id, head, true, !with_trailers).encode();
    if with_trailers {
        let trailers = [&[0x00, 5][..], b"x-sum", &[1], b"1"].concat();
        frames.extend(H2Frame::data(stream_id, b"hello".to_vec(), false).encode());
        frames.extend(H2Frame::headers(stream_id, trailers, true, true).encode());
    }
    client
        .write_all(&frames)
        .and_then(|()| client.flush())
        .expect("the client must write its request");

    let deadline = Instant::now() + ARRIVAL;
    let mut received = Vec::new();
    let mut body = Vec::new();
    while Instant::now() < deadline {
        received.extend(read_all_available(client, Duration::from_millis(20)));
        while let Some((kind, flags, stream, payload)) = advance_one_frame(&mut received) {
            if stream != stream_id {
                continue;
            }
            if kind == H2_FRAME_DATA {
                body.extend(payload);
            }
            if flags & H2_FLAG_END_STREAM != 0 {
                return String::from_utf8_lossy(&body).into_owned();
            }
        }
    }
    format!(
        "no whole answer to {path}, only {:?}",
        String::from_utf8_lossy(&body)
    )
}

/// [`run_h1`], with the requests as streams of one HTTP/2 client connection.
fn run_h2(label: &str, first: &'static str) -> Outcome {
    let back = create_local_address();
    let backend = OutOfTurnBackend::start(back);
    let (mut worker, front_port, _front_address) = setup_h2_listener_only(label);
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back,
        None,
    )));
    worker.read_to_last();

    // One runtime for the three requests: the client keeps the HTTP/2
    // connection the first one opened, so they are three streams of one
    // session and share its backend pool. The waits block this thread only;
    // the connection is driven on the runtime's workers.
    let client = build_h2_client();
    let runtime = tokio::runtime::Runtime::new().expect("the client runtime must start");
    let (bodies, stray_written, closed_by_worker) = runtime.block_on(async {
        let mut bodies = vec![(first, h2_get(&client, front_port, first).await)];
        let stray_written = OutOfTurnBackend::wait_for(&backend.seen.strays, 1, ARRIVAL);
        let closed_by_worker =
            OutOfTurnBackend::wait_for(&backend.seen.closed_by_worker, 1, Duration::from_secs(2));
        for path in ["/second", "/third"] {
            bodies.push((path, h2_get(&client, front_port, path).await));
        }
        (bodies, stray_written, closed_by_worker)
    });
    drop(runtime);

    let outcome = Outcome {
        bodies,
        stray_written,
        closed_by_worker,
        connections: backend.seen.connections.load(Ordering::SeqCst),
        first_on: backend.connection_of(first),
        second_on: backend.connection_of("/second"),
        counted: unsolicited_data_count(&mut worker),
        stopped: {
            drop(client);
            worker.soft_stop();
            worker.wait_for_server_stop()
        },
    };
    backend.stop();
    println!("{label}: {outcome:#?}");
    outcome
}

/// One `GET path` as a stream of `client`'s HTTP/2 connection to the
/// listener on `front_port`: the body of a 2xx answer, or what went wrong.
async fn h2_get(client: &HttpsClient, front_port: u16, path: &str) -> Result<String, String> {
    let request = hyper::Request::get(format!("https://localhost:{front_port}{path}"))
        .body(String::new())
        .expect("the request must build");
    let exchange = async {
        let response = client
            .request(request)
            .await
            .map_err(|e| format!("the stream for {path} failed: {}", format_error_chain(&e)))?;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|e| format!("the body of {path} failed: {}", format_error_chain(&e)))?
            .to_bytes();
        let body = String::from_utf8_lossy(&body).into_owned();
        if status.is_success() {
            Ok(body)
        } else {
            Err(format!(
                "the stream for {path} was answered {status}: {body:?}"
            ))
        }
    };
    tokio::time::timeout(ARRIVAL, exchange)
        .await
        .unwrap_or_else(|_| Err(format!("the stream for {path} was never answered")))
}
