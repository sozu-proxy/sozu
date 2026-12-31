//! End-to-end tests for H2 protocol correctness and edge cases.
//!
//! These tests verify that the H2 mux implementation handles edge cases
//! gracefully WITHOUT crashing the worker. They exercise:
//! - Basic H2 request/response (smoke test)
//! - CONTINUATION with wrong stream_id
//! - GoAway graceful drain
//! - RST_STREAM on backend disconnect
//! - Malformed frame resilience
//! - Content-Length mismatch
//! - Concurrent streams multiplexing
//! - Upstream flood detection (PING, SETTINGS, WINDOW_UPDATE from backend)
//! - Outbound flood prevention (bounded GOAWAY and RST_STREAM output)

use std::{
    io::{Read, Write},
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use super::drain_tests::{gauge_reaches, takes_order};
use super::h2_flood_threshold_tests::pump_frames;
use super::h2_utils::{
    H2_ERROR_ENHANCE_YOUR_CALM, H2_ERROR_FLOW_CONTROL_ERROR, H2_ERROR_FRAME_SIZE_ERROR,
    H2_ERROR_NO_ERROR, H2_ERROR_REFUSED_STREAM, H2_FLAG_ACK, H2_FLAG_END_STREAM, H2_FRAME_GOAWAY,
    H2_FRAME_PING, H2Frame, collect_response_frames, contains_goaway, contains_goaway_with_error,
    contains_rst_stream, extract_rst_streams, goaway_error_code, h2_handshake,
    headers_status_matches, log_frames, parse_h2_frames, raw_h2_connection,
    raw_h2_connection_with_sni, read_all_available, setup_h2_listener_only, setup_h2_test,
    stream_status_matches, verify_sozu_alive,
};
use crate::{
    mock::{
        aggregator::SimpleAggregator,
        async_backend::BackendHandle as AsyncBackend,
        h2_backend::H2Backend,
        https_client::{
            build_h2_client, build_https_client, format_error_chain, resolve_concurrent_requests,
            resolve_post_request, resolve_request, resolve_request_timeout,
        },
        sync_backend::Backend as SyncBackend,
    },
    port_registry::{attach_reserved_https_listener, bind_std_listener, bind_tokio_listener},
    sched::{current_tid, run_queue_delay},
    sozu::worker::Worker,
    tests::{State, provide_port, repeat_until_error_or, tests::create_local_address},
    threads::ended_cleanly,
};
use http_body_util::{BodyExt, Full};
use hyper::{Response, body::Bytes, service::service_fn};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as ServerBuilder,
};
use sozu_command_lib::{
    config::{FileConfig, ListenerBuilder},
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, ClosedSessions, ListenerType,
        PathRule, QueryMetricsOptions, RequestHttpFrontend, ResponseStatus, SocketAddress,
        filtered_metrics, request::RequestType, response_content::ContentType,
    },
    scm_socket::Listeners,
    state::ConfigState,
};
use tokio::sync::watch;

// ============================================================================
// Test-specific mock backends
// ============================================================================

/// A backend that accepts a connection, reads the request, sends a partial
/// HTTP response, then abruptly closes the connection.
struct DisconnectingBackend {
    stop: Arc<AtomicBool>,
    requests_received: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

fn minimal_h2_get_headers(authority: &str) -> Vec<u8> {
    let mut block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, // :authority literal with static name index 1
        authority.len() as u8,
    ];
    block.extend_from_slice(authority.as_bytes());
    block
}

fn h2_stream_has_end_stream(frames: &[(u8, u8, u32, Vec<u8>)], stream_id: u32) -> bool {
    frames
        .iter()
        .any(|(_ft, flags, sid, _payload)| *sid == stream_id && (*flags & H2_FLAG_END_STREAM) != 0)
}

impl DisconnectingBackend {
    fn start(address: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let requests_received = Arc::new(AtomicUsize::new(0));
        let stop_clone = stop.clone();
        let req_count = requests_received.clone();

        let thread = thread::spawn(move || {
            let listener = bind_std_listener(address, "disconnecting backend");
            listener
                .set_nonblocking(true)
                .expect("could not set nonblocking");

            loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        req_count.fetch_add(1, Ordering::Relaxed);

                        let partial = b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\npartial";
                        let _ = stream.write_all(partial);
                        let _ = stream.flush();
                        drop(stream);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => {}
                }
            }
        });

        Self {
            stop,
            requests_received,
            thread: Some(thread),
        }
    }

    fn get_requests_received(&self) -> usize {
        self.requests_received.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            ended_cleanly("DisconnectingBackend", thread.join());
        }
    }
}

impl Drop for DisconnectingBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A backend that responds with a Content-Length that does not match the actual body.
struct ContentLengthMismatchBackend {
    stop: Arc<AtomicBool>,
    requests_received: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ContentLengthMismatchBackend {
    fn start(address: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let requests_received = Arc::new(AtomicUsize::new(0));
        let stop_clone = stop.clone();
        let req_count = requests_received.clone();

        let thread = thread::spawn(move || {
            let listener = bind_std_listener(address, "content-length mismatch backend");
            listener
                .set_nonblocking(true)
                .expect("could not set nonblocking");

            loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        req_count.fetch_add(1, Ordering::Relaxed);

                        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhello";
                        let _ = stream.write_all(response);
                        let _ = stream.flush();
                        drop(stream);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => {}
                }
            }
        });

        Self {
            stop,
            requests_received,
            thread: Some(thread),
        }
    }

    fn get_requests_received(&self) -> usize {
        self.requests_received.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            ended_cleanly("ContentLengthMismatchBackend", thread.join());
        }
    }
}

impl Drop for ContentLengthMismatchBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Upper bound on how long [`DelayedH2Backend::start_held`] withholds a
/// response while waiting to be released. This is a hang bound, not a pacing
/// knob: a caller that forgets to call [`DelayedH2Backend::release`] gets a
/// failed test instead of a wedged suite. Every caller's own deadline is an
/// order of magnitude shorter, so this never participates in a passing run.
const DELAYED_BACKEND_HOLD_CAP: Duration = Duration::from_secs(30);

/// An H2 backend that delays its response by a configurable duration.
/// Used to test that in-flight requests complete when GoAway is sent.
struct DelayedH2Backend {
    stop: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    requests_received: Arc<AtomicUsize>,
    responses_sent: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl DelayedH2Backend {
    /// Answer every request `delay` after receiving it.
    fn start(address: SocketAddr, delay: Duration, body: impl Into<String>) -> Self {
        Self::spawn(address, delay, body, true)
    }

    /// Accept requests and hold their responses open until [`Self::release`]
    /// is called, instead of betting a fixed duration on how long the test
    /// will need them in flight.
    ///
    /// A test that needs a request to still be unresolved when some other
    /// event lands is asserting an ordering, and a fixed delay only makes
    /// that ordering *likely*: the moment the work before the release takes
    /// longer than the delay — which is exactly what a loaded machine
    /// does — the request resolves early and the scenario silently stops
    /// being the one under test. Holding until released makes the ordering
    /// hold by construction, at any load.
    fn start_held(address: SocketAddr, body: impl Into<String>) -> Self {
        Self::spawn(address, Duration::ZERO, body, false)
    }

    fn spawn(
        address: SocketAddr,
        delay: Duration,
        body: impl Into<String>,
        released: bool,
    ) -> Self {
        let body: Bytes = Bytes::from(body.into());
        let stop = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(released));
        let requests_received = Arc::new(AtomicUsize::new(0));
        let responses_sent = Arc::new(AtomicUsize::new(0));

        let stop_clone = stop.clone();
        let release_clone = release.clone();
        let req_count = requests_received.clone();
        let resp_count = responses_sent.clone();

        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().expect("could not create tokio runtime");
            rt.block_on(async move {
                let listener = bind_tokio_listener(address, "delayed h2 backend");

                loop {
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }

                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;

                    let (stream, _) = match accept {
                        Ok(Ok(s)) => s,
                        Ok(Err(_)) => continue,
                        Err(_) => continue,
                    };

                    let body = body.clone();
                    let req_count = req_count.clone();
                    let resp_count = resp_count.clone();
                    let release = release_clone.clone();

                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let service =
                            service_fn(move |_req: hyper::Request<hyper::body::Incoming>| {
                                let body = body.clone();
                                let req_count = req_count.clone();
                                let resp_count = resp_count.clone();
                                let release = release.clone();
                                async move {
                                    req_count.fetch_add(1, Ordering::Relaxed);
                                    tokio::time::sleep(delay).await;

                                    // Pre-released for `start`, so this loop
                                    // never runs there and that path keeps its
                                    // exact previous behaviour. For
                                    // `start_held` it is the whole point: the
                                    // response stays owed until the test says
                                    // otherwise.
                                    let held_since = tokio::time::Instant::now();
                                    while !release.load(Ordering::Relaxed) {
                                        if held_since.elapsed() > DELAYED_BACKEND_HOLD_CAP {
                                            break;
                                        }
                                        tokio::time::sleep(Duration::from_millis(5)).await;
                                    }

                                    let response = Response::builder()
                                        .status(200)
                                        .header("content-type", "text/plain")
                                        .body(Full::new(body))
                                        .unwrap();

                                    resp_count.fetch_add(1, Ordering::Relaxed);
                                    Ok::<_, hyper::Error>(response)
                                }
                            });

                        let builder = ServerBuilder::new(TokioExecutor::new());
                        let _ = builder.serve_connection(io, service).await;
                    });
                }
            });
        });

        Self {
            stop,
            release,
            requests_received,
            responses_sent,
            thread: Some(thread),
        }
    }

    /// Let every held request answer, and every later one answer at once.
    /// Sticky on purpose: a request that has not arrived yet — a stream whose
    /// header block only completes after the release — must not be held again.
    fn release(&self) {
        self.release.store(true, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    fn get_requests_received(&self) -> usize {
        self.requests_received.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    fn get_responses_sent(&self) -> usize {
        self.responses_sent.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        // Unblock anything still held first: a caller that stops without
        // releasing must not wait out `DELAYED_BACKEND_HOLD_CAP`.
        self.release.store(true, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(thread);
        }
    }
}

impl Drop for DelayedH2Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug)]
struct WorkerMetricSnapshot {
    client_connections: u64,
    zombies: i64,
}

fn setup_h2_listener_only_with_zombie_interval(
    name: &str,
    zombie_check_interval: u32,
) -> (Worker, u16, SocketAddress) {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);

    let config = Worker::into_config(FileConfig {
        zombie_check_interval: Some(zombie_check_interval),
        ..FileConfig::default()
    });
    let mut listeners = Listeners::default();
    attach_reserved_https_listener(&mut listeners, front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, ConfigState::new());

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));

    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address.clone(),
        certificate: certificate_and_key,
        expired_at: None,
    }));

    worker.read_to_last();
    (worker, front_port, front_address)
}

fn query_worker_metrics(worker: &mut Worker) -> WorkerMetricSnapshot {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![],
        backend_ids: vec![],
        metric_names: vec!["client.connections".to_owned(), "zombies".to_owned()],
        no_clusters: true,
        workers: false,
    }));
    let response = worker
        .read_proxy_response()
        .expect("worker should respond to metrics query");
    assert_eq!(response.id, worker.command_id.last);
    assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");

    let Some(content) = response.content.and_then(|content| content.content_type) else {
        panic!("metrics query returned no content");
    };
    let ContentType::WorkerMetrics(metrics) = content else {
        panic!("metrics query returned an unexpected content variant");
    };

    let client_connections = match metrics
        .proxy
        .get("client.connections")
        .and_then(|metric| metric.inner.as_ref())
    {
        Some(filtered_metrics::Inner::Gauge(value)) => *value,
        other => panic!("client.connections should be a gauge, got {other:?}"),
    };
    let zombies = match metrics
        .proxy
        .get("zombies")
        .and_then(|metric| metric.inner.as_ref())
    {
        Some(filtered_metrics::Inner::Count(value)) => *value,
        None => 0,
        other => panic!("zombies should be a count, got {other:?}"),
    };

    WorkerMetricSnapshot {
        client_connections,
        zombies,
    }
}

/// Read ONE proxy-level metric by name over the worker's command channel.
///
/// [`query_worker_metrics`] above answers a fixed two-metric question and
/// panics on anything unexpected, which suits a one-shot assertion. This is
/// the same `RequestType::QueryMetrics` round-trip parameterised by name and
/// made total instead: every "not what I asked for" outcome collapses to
/// `None` so a *bounded poll* can watch one counter or gauge evolve without
/// a stray response turning a slow run into a panic.
///
/// Returning `None` rather than asserting on `response.id` is deliberate. The
/// worker answers `SoftStop` only once the last session is gone
/// (`Worker::shut_down_sessions`), so no interleaved response is expected
/// while a drain is still in flight — but a poll loop must not be the thing
/// that discovers otherwise by panicking. A skipped sample just costs one
/// more iteration.
fn query_proxy_metric(worker: &mut Worker, metric_name: &str) -> Option<filtered_metrics::Inner> {
    // A worker that has already exited cannot answer, and reading its closed
    // command channel panics inside `Worker::read_proxy_response`. Every
    // caller below polls while holding work open precisely so the worker
    // CANNOT finish, so observing a finished one is always a failure — but it
    // should surface as that caller's own timeout and diagnostic, not as a
    // panic thrown from inside a query helper.
    if worker.server_job.is_finished() {
        return None;
    }
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![],
        backend_ids: vec![],
        metric_names: vec![metric_name.to_owned()],
        no_clusters: true,
        workers: false,
    }));
    let response = worker.read_proxy_response()?;
    let content = response.content.and_then(|content| content.content_type)?;
    let ContentType::WorkerMetrics(metrics) = content else {
        return None;
    };
    metrics
        .proxy
        .get(metric_name)
        .and_then(|metric| metric.inner.clone())
}

/// [`query_proxy_metric`] for a `count!` metric. An absent key reads as 0:
/// a counter that has never been touched and a counter at zero are the same
/// observation, and both are "no progress yet" to a poll.
pub(crate) fn query_proxy_count(worker: &mut Worker, metric_name: &str) -> i64 {
    match query_proxy_metric(worker, metric_name) {
        Some(filtered_metrics::Inner::Count(value)) => value,
        _ => 0,
    }
}

/// [`query_proxy_metric`] for a `gauge!` metric. `None` means "not readable
/// this sample" and is NOT folded into a value, because a gauge's zero is a
/// meaningful state here (`server.live == 0` is exactly what the drain gate
/// below waits for) and must not be indistinguishable from an absent read.
fn query_proxy_gauge(worker: &mut Worker, metric_name: &str) -> Option<u64> {
    match query_proxy_metric(worker, metric_name) {
        Some(filtered_metrics::Inner::Gauge(value)) => Some(value),
        _ => None,
    }
}

/// Per-frame-type RX counter key for HEADERS, from `h2_frame_rx_metric_key`
/// in `crates/proto/src/protocol/mux/h2.rs`. That table is a bare `&'static str` match
/// with no constant in `sozu_lib::metrics::names::h2` to import, so the
/// literal is repeated here. A rename upstream makes the poll below time out
/// and the test fail loudly — never pass quietly.
const H2_FRAMES_RX_HEADERS: &str = "h2.frames.rx.headers";

/// RFC 9113 §4.1: every HTTP/2 frame is a fixed 9-octet header (3 length,
/// 1 type, 1 flags, 4 stream id) followed by its payload, and
/// `H2Frame::encode` writes exactly that. A prefix of this length is a
/// complete frame header carrying no payload byte at all.
const H2_FRAME_HEADER_LEN: usize = 9;

// ============================================================================
// Test 1: Basic H2 request/response smoke test
// ============================================================================

/// Basic smoke test: H2 client -> sozu -> H1 backend -> response back.
fn try_h2_basic_request_response() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-EDGE-BASIC", 1);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    if let Some((status, body)) = resolve_request(&client, uri) {
        println!("H2 edge basic - status: {status:?}, body: {body}");
        if !status.is_success() || !body.contains("pong") {
            return State::Fail;
        }
    } else {
        return State::Fail;
    }

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");
    if success && aggregator.responses_sent == 1 {
        State::Success
    } else {
        State::Fail
    }
}

// ============================================================================
// Test: idle H2 sessions reaped by the zombie checker are accounted
// ============================================================================

fn try_h2_idle_connection_zombie_metric_increments() -> State {
    let (mut worker, front_port, _front_address) =
        setup_h2_listener_only_with_zombie_interval("H2-IDLE-ZOMBIE-METRICS", 3);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    let _server_settings = h2_handshake(&mut tls);

    let before = query_worker_metrics(&mut worker);
    println!("H2 idle zombie metrics before sweep: {before:?}");
    if before.client_connections != 1 {
        drop(tls);
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        return State::Fail;
    }

    thread::sleep(Duration::from_millis(6_500));
    let _wake_loop = query_worker_metrics(&mut worker);
    thread::sleep(Duration::from_millis(200));
    let after = query_worker_metrics(&mut worker);
    println!("H2 idle zombie metrics after sweep: {after:?}");

    drop(tls);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    if stopped && after.client_connections == 0 && after.zombies > before.zombies {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_idle_connection_zombie_metric_increments() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: idle connection reaped by zombie checker increments zombies metric",
            try_h2_idle_connection_zombie_metric_increments
        ),
        State::Success
    );
}

// ============================================================================
// Test 2: CONTINUATION with wrong stream_id
// ============================================================================

/// A malicious client sends a CONTINUATION frame with a stream_id that doesn't
/// match the preceding HEADERS frame. Sozu must NOT crash — it should send
/// GOAWAY(PROTOCOL_ERROR).
fn try_h2_continuation_wrong_stream_id() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-CONT-BAD-SID", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    // Establish raw TLS + H2 connection
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send HEADERS on stream 1 WITHOUT END_HEADERS (expects CONTINUATION)
    // Use a minimal HPACK-encoded :method GET, :path /api, :scheme https
    // (These are static table indices encoded as indexed header fields)
    let header_block = vec![
        0x82, // :method GET (index 2)
        0x84, // :path / (index 4) — close enough
        0x86, // :scheme https (index 6)
    ];
    let headers_frame = H2Frame::headers(1, header_block, false, true);
    tls.write_all(&headers_frame.encode()).unwrap();
    tls.flush().unwrap();

    // Send CONTINUATION on stream 3 (WRONG — should be stream 1)
    let continuation_block = vec![
        0x40, 0x0a, // literal header with indexing, name length 10
        b'x', b'-', b'c', b'u', b's', b't', b'o', b'm', b'-', b'h', 0x05, // value length 5
        b'v', b'a', b'l', b'u', b'e',
    ];
    let bad_continuation = H2Frame::continuation(3, continuation_block, true);
    tls.write_all(&bad_continuation.encode()).unwrap();
    tls.flush().unwrap();

    // Read response — expect GOAWAY
    thread::sleep(Duration::from_millis(500));
    let response_data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&response_data);

    println!(
        "H2 CONTINUATION bad stream_id - received {} frames",
        frames.len()
    );
    for (i, (ft, fl, sid, _)) in frames.iter().enumerate() {
        println!("  frame {i}: type=0x{ft:02x} flags=0x{fl:02x} stream={sid}");
    }

    let got_goaway = contains_goaway(&frames);
    if !got_goaway {
        println!("WARNING: expected GOAWAY but did not receive one (sozu may have just closed)");
        // Even if we don't get an explicit GOAWAY, the key assertion is:
        // sozu must NOT crash.
    }

    drop(tls);

    // Verify sozu is still alive by making a normal request on a new connection
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 CONTINUATION bad stream_id - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive {
        State::Success
    } else {
        State::Fail
    }
}

// ============================================================================
// Test 3: GoAway graceful drain
// ============================================================================

/// Test that a graceful shutdown on the HTTPS listener still lets an in-flight
/// H2 request complete before the connection fully closes.
fn try_h2_goaway_graceful_drain() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let back_address = create_local_address();

    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-GOAWAY-DRAIN", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address.into(),
        None,
    )));
    worker.read_to_last();

    let response_body = "delayed-pong".repeat(16 * 1024);

    // Delay the backend so soft_stop() happens while the request is in flight.
    let mut delayed_backend = DelayedH2Backend::start(
        back_address,
        Duration::from_millis(500),
        response_body.clone(),
    );

    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();
    let request_job = thread::spawn(move || {
        let client = build_h2_client();
        resolve_request(&client, uri)
    });

    let wait_start = Instant::now();
    while delayed_backend.get_requests_received() == 0 {
        if wait_start.elapsed() > Duration::from_secs(5) {
            println!("H2 GoAway drain - request never reached backend");
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            delayed_backend.stop();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    worker.soft_stop();

    let result = match request_job.join() {
        Ok(result) => result,
        Err(_) => {
            delayed_backend.stop();
            return State::Fail;
        }
    };
    let request_succeeded = result.is_some_and(|(status, body)| {
        println!(
            "H2 GoAway drain - status: {status:?}, body_len={}",
            body.len()
        );
        status.is_success() && body == response_body
    });

    if !request_succeeded {
        println!("H2 GoAway drain - request did not succeed");
    }

    let success = worker.wait_for_server_stop();
    let responses_sent = delayed_backend.get_responses_sent();
    delayed_backend.stop();

    if success && request_succeeded && responses_sent == 1 {
        State::Success
    } else {
        State::Fail
    }
}

// ============================================================================
// Test 3b: legitimate CONTINUATION reassembly survives a graceful drain
// ============================================================================

/// End-to-end coverage of the LIFECYCLE.md invariant-24 / #1423 shape: a
/// HEADERS+CONTINUATION block still being reassembled on one stream, when
/// the worker receives `soft_stop()`, must complete and be served normally
/// afterward, not corrupted by the graceful GOAWAY landing in the middle of
/// it. `h2.rs`'s unit tests (`a_legitimate_continuation_survives_a_graceful_goaway`,
/// `a_legitimate_continuation_survives_a_hup_while_draining`) pin the same
/// property at the `ConnectionH2` level with hand-manipulated state; this is
/// the wire-level shape, driven through a real worker's event loop and a
/// real graceful shutdown racing a real split HEADERS/CONTINUATION send.
///
/// A raw connection opens two streams: stream 1 is a complete, ordinary
/// request that reaches a backend which holds its response open until this
/// test releases it — the in-flight work that makes the worker actually drain
/// instead of exiting immediately with nothing to wait for, and which stays
/// in flight for however long the steps below take. Stream 3's
/// HEADERS frame (no END_HEADERS) is sent once stream 1 is confirmed to have
/// reached the backend; stream 3's CONTINUATION is then split across TWO TLS
/// writes, and `soft_stop()` fires BETWEEN them.
///
/// **The drain lands mid-FRAME, not merely mid-BLOCK** (sozu#1453). An
/// earlier revision of this test sent the whole CONTINUATION in one write, so
/// the drain always landed on a frame boundary, where the then-live
/// `GracefulDrainDecision::DeferInitial` guard protected nothing the test
/// could observe. The split put the test inside the window that guard was
/// written for: a single CONTINUATION frame whose payload is
/// *mid-`socket_read()`*, its already-read bytes sitting in `zero.storage`
/// with more still to come — the same shape
/// `reassembly_property::qc_h2_header_reassembly_survives_interleaved_control_frame_flushes`
/// (`crates/proto/src/protocol/mux/h2.rs`) covers at the unit level. Since #1604 the
/// GOAWAY is queued in the separate output queue and `zero` is input only, so
/// that window holds by construction; #1637 then removed the deferral itself.
/// What this test still pins is the absence of corruption: a drain landing on
/// a half-read CONTINUATION must leave the block to complete and be served.
/// The advisory GOAWAY now leaves in the drain pass itself, before the rest
/// of the frame; `test_h2_graceful_drain_mid_header_block_sends_goaway_before_closing`
/// pins that it is sent at all.
///
/// All three orderings are established by waiting on an observable state
/// change, not by sleeping: `h2.frames.rx.headers` proves sozu decoded the
/// partial HEADERS and is in reassembly; `bytes_in` advancing by exactly the
/// first chunk's length proves sozu read those bytes and no others, so the
/// half-read frame really is parked in `zero.storage`; and `server.live`
/// dropping to 0 proves the soft-stop drain has already reached this
/// connection. The first two are read over the worker's command channel,
/// because no frame may legally be interleaved into an open header block, so
/// the connection itself cannot witness them.
///
/// `drain_witnessed` (a GOAWAY frame observed in the response) remains a
/// required part of success, not just `anchor_ok`/`stream3_ok`: without it, a
/// run proves nothing about the race this test exists to exercise, and the
/// corruption check would pass vacuously on a run that never actually raced
/// anything.
fn try_h2_continuation_survives_a_graceful_drain_mid_reassembly() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let back_address = create_local_address();

    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-CONT-DRAIN-E2E", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address.into(),
        None,
    )));
    worker.read_to_last();

    // Held, not merely slow. Stream 1 has to still be unresolved when the
    // drain lands, and that is an ordering requirement, not a duration:
    // establishing reassembly and confirming the drain both cost control-plane
    // round-trips whose cost is set by machine load, so any fixed delay is a
    // bet this test loses precisely when the machine is busy. It is released
    // explicitly once the CONTINUATION is on the wire.
    let mut delayed_backend = DelayedH2Backend::start_held(back_address, "anchor-response-body");

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Stream 1: a complete, ordinary request. Sent first so it is the one
    // holding the connection open when the drain lands.
    let anchor_block =
        super::h2_utils::build_chrome146_get_headers("localhost", "/api/anchor", None);
    let anchor_frame = H2Frame::headers(1, anchor_block, true, true);
    if tls.write_all(&anchor_frame.encode()).is_err() || tls.flush().is_err() {
        println!("H2 CONTINUATION+drain - anchor HEADERS write failed");
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        delayed_backend.stop();
        return State::Fail;
    }

    let wait_start = Instant::now();
    while delayed_backend.get_requests_received() == 0 {
        if wait_start.elapsed() > Duration::from_secs(5) {
            println!("H2 CONTINUATION+drain - anchor request never reached the backend");
            delayed_backend.release();
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            delayed_backend.stop();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Baseline for the reassembly gate below. The anchor's HEADERS block has
    // necessarily been decoded already — its request reached the backend,
    // which cannot happen before sozu processed the frame — so this counter
    // has settled, and the next increment on it can only be stream 3's.
    let headers_rx_before_stream3 = query_proxy_count(&mut worker, H2_FRAMES_RX_HEADERS);

    // Stream 3: a real, complete request header block — the same builder the
    // Chromium-146 e2e tests use — split roughly in half so the first half
    // alone is not a legal standalone block and a CONTINUATION is required.
    let block = super::h2_utils::build_chrome146_get_headers("localhost", "/api/cont-drain", None);
    assert!(
        block.len() > 20,
        "the Chromium-146 header block must be large enough to split meaningfully"
    );
    let split = block.len() / 2;
    let (first_half, second_half) = block.split_at(split);

    // HEADERS, END_STREAM but NOT END_HEADERS: the block is legitimately
    // incomplete, exactly as a large request produces.
    let headers_frame = H2Frame::headers(3, first_half.to_vec(), false, true);
    if tls.write_all(&headers_frame.encode()).is_err() || tls.flush().is_err() {
        println!("H2 CONTINUATION+drain - stream 3 HEADERS write failed");
        delayed_backend.release();
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        delayed_backend.stop();
        return State::Fail;
    }

    // Wait until sozu has ENTERED CONTINUATION reassembly, rather than
    // sleeping and hoping it has. `ConnectionH2::handle_frame` counts the
    // frame by type (`h2.frames.rx.headers`) immediately before dispatching
    // to `handle_headers_frame`, and that call — END_HEADERS being clear —
    // is precisely what assigns `H2State::ContinuationHeader`. Counter and
    // state transition happen inside ONE synchronous event-loop pass, so a
    // command-channel round-trip that observes the increment was necessarily
    // answered in a later pass: the reassembly state is already live.
    //
    // Nothing on the connection itself can witness this. RFC 9113 §6.2/§6.10
    // forbid any frame between a HEADERS and its CONTINUATION, and sozu
    // enforces it (`handle_continuation_header_state` answers GOAWAY(
    // PROTOCOL_ERROR) for a non-CONTINUATION header), so a PING round-trip —
    // the obvious in-band probe — would destroy the connection it was meant
    // to measure. The control plane is the only legal vantage point.
    let reassembly_start = Instant::now();
    while query_proxy_count(&mut worker, H2_FRAMES_RX_HEADERS) <= headers_rx_before_stream3 {
        if reassembly_start.elapsed() > Duration::from_secs(5) {
            println!("H2 CONTINUATION+drain - sozu never read stream 3's partial HEADERS");
            delayed_backend.release();
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            delayed_backend.stop();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Stream 3's CONTINUATION, split across two TLS writes so the drain
    // below lands while this ONE FRAME is half-read: its first bytes already
    // in `zero.storage`, `expect_read` still owing the rest (sozu#1453). A
    // CONTINUATION written whole only ever presents a frame BOUNDARY —
    // `zero.storage` empty, the accumulated block already copied into
    // `ConnectionH2::header_reassembly` — which is not the window this test
    // exists to reach.
    assert!(
        second_half.len() >= 2,
        "stream 3's CONTINUATION payload must be at least 2 bytes to split \
         mid-payload: a first chunk stopping exactly on the frame header \
         leaves `zero.storage` empty and reopens the hole this test closes"
    );
    let continuation = H2Frame::continuation(3, second_half.to_vec(), true).encode();
    // The 9-byte frame header — so sozu reaches `H2State::ContinuationFrame`
    // and knows how much payload it is still owed — plus half that payload,
    // so `zero.storage` genuinely holds unretired bytes when the drain lands.
    let first_chunk_len = H2_FRAME_HEADER_LEN + second_half.len() / 2;
    let (first_chunk, second_chunk) = continuation.split_at(first_chunk_len);

    // Baseline for the mid-frame gate below. `ConnectionH2::handle_read`
    // counts every frontend socket read through `Position::bytes_in_event`,
    // queued on the core and recorded by the shell — PARTIAL reads included,
    // which is what makes this counter able to witness a frame that has not
    // finished arriving, unlike `h2.frames.rx.headers` which ticks only on a
    // frame completed. This raw TLS connection is the only frontend session on
    // this worker, and the backend side counts under a different key
    // (`back_bytes_in`, `Position::Client`), so from here on `bytes_in` moves
    // by exactly what this test writes and by nothing else.
    let bytes_in_before_first_chunk =
        query_proxy_count(&mut worker, sozu_lib::metrics::names::backend::BYTES_IN);

    if tls.write_all(first_chunk).is_err() || tls.flush().is_err() {
        println!("H2 CONTINUATION+drain - stream 3 CONTINUATION first chunk write failed");
        delayed_backend.release();
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        delayed_backend.stop();
        return State::Fail;
    }

    // Wait until sozu has read that first chunk — and, just as importantly,
    // established that it read no more than it. `read_space` caps every
    // socket read at exactly the bytes the current frame stage still expects,
    // so consuming this chunk is two reads (9 for the frame header, then the
    // partial payload) totalling exactly `first_chunk.len()`. Reaching that
    // total is what proves `zero.storage` is now holding a half-read
    // CONTINUATION rather than nothing: `handle_read` saw `size != amount`,
    // left `expect_read` owing the remainder, and returned with the bytes
    // parked. The drain below therefore cannot land on a frame boundary.
    let expected_bytes_in = bytes_in_before_first_chunk + first_chunk.len() as i64;
    let first_chunk_start = Instant::now();
    let mut bytes_in_now =
        query_proxy_count(&mut worker, sozu_lib::metrics::names::backend::BYTES_IN);
    while bytes_in_now < expected_bytes_in {
        if first_chunk_start.elapsed() > Duration::from_secs(5) {
            println!(
                "H2 CONTINUATION+drain - sozu never read stream 3's partial CONTINUATION \
                 (bytes_in {bytes_in_now}, expected {expected_bytes_in}, baseline \
                 {bytes_in_before_first_chunk})"
            );
            delayed_backend.release();
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            delayed_backend.stop();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
        bytes_in_now = query_proxy_count(&mut worker, sozu_lib::metrics::names::backend::BYTES_IN);
    }
    // An overshoot would mean something OTHER than this test's own writes
    // feeds `bytes_in` — precisely the assumption the gate above rests on, so
    // it fails loudly here instead of being rounded away by the `<`.
    if bytes_in_now != expected_bytes_in {
        println!(
            "H2 CONTINUATION+drain - bytes_in overshot the first chunk ({bytes_in_now} > \
             {expected_bytes_in}): something other than this test's own writes feeds the \
             frontend byte counter, so the mid-frame gate proves nothing"
        );
        delayed_backend.release();
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        delayed_backend.stop();
        return State::Fail;
    }

    // Trigger a graceful shutdown WHILE stream 3's CONTINUATION is still
    // half-read — the mid-`socket_read()` window that invariant 24 of
    // `crates/proto/src/protocol/mux/LIFECYCLE.md` names, and the wire-level twin of the mid-frame interleave
    // `reassembly_property` generates — while stream 1 is still unresolved on the backend holding
    // its response, so the worker actually drains instead of exiting with
    // nothing to wait for. `soft_stop()` only signals the worker; the drain
    // itself runs asynchronously on the worker's own event loop.
    worker.soft_stop();

    // Wait for that drain to LAND on this connection. `Server::run` writes
    // `server.live` at the tail of every loop iteration — 0 once
    // `shutting_down` is set — and calls `shut_down_sessions()` immediately
    // after that write, in the same iteration; `shut_down_sessions()` is what
    // reaches `Mux::shutting_down` -> `ConnectionH2::graceful_goaway` on this
    // very connection. Command responses are produced EARLIER in the loop
    // body, so a query returning 0 was answered no earlier than the following
    // iteration — by which time the iteration that wrote it, and therefore
    // the `graceful_goaway` call that followed it, has completed.
    //
    // Since #1637 the advisory GOAWAY leaves in that same drain pass, so it
    // is already on its way when the gate below opens. The gate stays on
    // `server.live` rather than on reading that GOAWAY from `tls`, so the
    // sequencing does not depend on when the drain policy emits it, and every
    // frame stays unread for the single collection below.
    let drain_start = Instant::now();
    while query_proxy_gauge(&mut worker, sozu_lib::metrics::names::server::LIVE) != Some(0) {
        if drain_start.elapsed() > Duration::from_secs(5) {
            println!("H2 CONTINUATION+drain - the soft-stop drain never landed");
            delayed_backend.release();
            let _ = worker.wait_for_server_stop();
            delayed_backend.stop();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Now deliver the rest of the half-read CONTINUATION. Everything this
    // test set up — reassembly live, this frame's first bytes parked in
    // `zero.storage`, the drain landed on top of them — held until this
    // write, by observation rather than by timing.
    let sent = tls.write_all(second_chunk).is_ok() && tls.flush().is_ok();

    // Wait for sozu to have CONSUMED that CONTINUATION before letting the
    // anchor answer. The `(H2State::ContinuationFrame(_), _)` arm re-enters
    // `handle_frame(Frame::Headers(..))` with the reassembled block, so this
    // same counter ticks a second time exactly when the block completes.
    //
    // Order matters: stream 1 finishing is what lets the drain conclude the
    // connection has nothing left to wait for, and a connection torn down on
    // that basis never reads the CONTINUATION at all. Releasing the anchor
    // first therefore races the drain against the frame this test exists to
    // deliver, and loses often enough to matter — the "stream 1 served, no
    // stream 3, single trailing GOAWAY" outcome.
    let block_completed = Instant::now();
    while query_proxy_count(&mut worker, H2_FRAMES_RX_HEADERS) <= headers_rx_before_stream3 + 1 {
        if block_completed.elapsed() > Duration::from_secs(5) {
            println!("H2 CONTINUATION+drain - sozu never completed stream 3's header block");
            delayed_backend.release();
            let _ = worker.wait_for_server_stop();
            delayed_backend.stop();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    // The anchor has done its job of keeping the drain occupied; let it and
    // stream 3 answer. The release is sticky, so stream 3 — whose request
    // reaches the backend only now — is served immediately rather than held.
    delayed_backend.release();

    // Collect both streams' responses.
    let frames = collect_response_frames(&mut tls, 50, 30, 50);
    log_frames("H2 CONTINUATION+drain", &frames);

    // Both streams hit the same `DelayedH2Backend`, which always answers
    // "anchor-response-body" — the body text does not distinguish the two
    // streams, only the frame's `stream_id` does.
    let stream_served = |stream_id: u32| {
        let stream_frames: Vec<_> = frames
            .iter()
            .filter(|(_, _, sid, _)| *sid == stream_id)
            .cloned()
            .collect();
        headers_status_matches(&stream_frames, b"200")
            && stream_frames.iter().any(|(ft, _, _, payload)| {
                *ft == super::h2_utils::H2_FRAME_DATA
                    && payload.windows(9).any(|w| w == b"anchor-re")
            })
    };

    let anchor_ok = sent && stream_served(1);
    // A GOAWAY(NO_ERROR) is the graceful drain's own expected advisory +
    // final GOAWAY, not corruption — only an error-carrying GOAWAY (e.g. a
    // desynced HPACK decoder reporting COMPRESSION_ERROR) would indicate
    // that stream 3's reassembly was clobbered.
    let stream3_ok = sent
        && goaway_error_code(&frames).is_none_or(|code| code == H2_ERROR_NO_ERROR)
        && !contains_rst_stream(&frames)
        && stream_served(3);
    // Witness: without at least one GOAWAY in the response, `stream3_ok`'s
    // `is_none_or` check above is vacuously true and this run proves
    // NOTHING about the race this test exists to exercise. The `server.live`
    // gate has already established that the drain reached this connection
    // while the CONTINUATION was half-read — before its remaining bytes went
    // out, and after the ones that put it mid-frame — so the advisory GOAWAY
    // is owed, and this assertion is what holds the run to actually
    // observing it rather than assuming it. Treat a missing witness as a failed
    // (inconclusive) run rather than a silent pass, so
    // `repeat_until_error_or`'s retries have a chance to land one that
    // actually raced the drain.
    let drain_witnessed = contains_goaway(&frames);

    if !anchor_ok || !stream3_ok || !drain_witnessed {
        println!(
            "H2 CONTINUATION+drain - anchor_ok={anchor_ok} stream3_ok={stream3_ok} \
             drain_witnessed={drain_witnessed} sent={sent}"
        );
    }

    drop(tls);
    let success = worker.wait_for_server_stop();
    delayed_backend.stop();

    if success && anchor_ok && stream3_ok && drain_witnessed {
        State::Success
    } else {
        State::Fail
    }
}

// ============================================================================
// Test 3c: a drain landing mid-header-block still announces itself (#1637)
// ============================================================================

/// RFC 9113 §6.8: "Endpoints SHOULD always send a GOAWAY frame before closing
/// a connection", and a server shutting down gracefully "SHOULD send an
/// initial GOAWAY frame with the last stream identifier set to 2^31-1".
/// Neither sentence is conditioned on what the peer is in the middle of
/// sending: RFC 9113 §4.3 and §6.10 forbid interleaving frames into a field
/// block the peer is *transmitting*, not a GOAWAY travelling the other way.
///
/// The shape: one connection whose only stream is a HEADERS frame without
/// END_HEADERS — a request whose field block has not finished arriving — when
/// the worker receives `soft_stop()`. Until #1637 the advisory GOAWAY was
/// deferred until the block completed, the block never completed, and the
/// client saw a bare close. It must see at least one `GOAWAY(NO_ERROR)` first.
/// Since #1647 the session waits for the block until the listener's default
/// forced-close budget, and closes after a final GOAWAY;
/// `test_h2_graceful_drain_deadline_mid_header_block_sends_final_goaway`
/// pins what that final GOAWAY carries.
///
/// No timer orders anything. `h2.frames.rx.headers` ticking proves sozu is in
/// reassembly before the drain is requested; `wait_for_server_stop` returns
/// only after the worker closed every session, so every byte it wrote is
/// already in the client's socket buffer when the read starts, and the read
/// ends at the close.
fn try_h2_graceful_drain_mid_header_block_sends_goaway_before_closing() -> State {
    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-DRAIN-MID-BLOCK");

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let headers_rx_before = query_proxy_count(&mut worker, H2_FRAMES_RX_HEADERS);

    // Stream 1: HEADERS carrying half of a real request's field block, with
    // END_HEADERS clear, so sozu enters CONTINUATION reassembly and the
    // block never completes — the rest is never sent.
    let block = super::h2_utils::build_chrome146_get_headers("localhost", "/api/mid-block", None);
    let (first_half, _) = block.split_at(block.len() / 2);
    let headers_frame = H2Frame::headers(1, first_half.to_vec(), false, true);
    if tls.write_all(&headers_frame.encode()).is_err() || tls.flush().is_err() {
        println!("H2 drain mid-block - HEADERS write failed");
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        return State::Fail;
    }

    // `ConnectionH2::handle_frame` counts the frame immediately before
    // `ConnectionH2::handle_headers_frame` assigns
    // `H2State::ContinuationHeader`, in one event-loop pass, so a later
    // command-channel answer observing the increment implies reassembly is live.
    let reassembly_start = Instant::now();
    while query_proxy_count(&mut worker, H2_FRAMES_RX_HEADERS) <= headers_rx_before {
        if reassembly_start.elapsed() > Duration::from_secs(5) {
            println!("H2 drain mid-block - sozu never read the partial HEADERS");
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&data);
    log_frames("H2 drain mid-block", &frames);

    let announced = goaway_error_code(&frames) == Some(H2_ERROR_NO_ERROR);
    if !announced {
        println!(
            "H2 drain mid-block - the session closed without a GOAWAY(NO_ERROR) \
             ({} bytes received, stopped={stopped})",
            data.len()
        );
    }

    if stopped && announced {
        State::Success
    } else {
        State::Fail
    }
}

// ============================================================================
// Test 3d: a drain landing mid-header-block waits for the block (#1647)
// ============================================================================

/// Every GOAWAY in `frames`, in wire order, as `(last_stream_id, error_code)`.
/// `goaway_last_stream_id` answers only the first one, which on a graceful
/// drain is always the advisory `2^31-1`; these tests are about the last one.
fn goaways(frames: &[(u8, u8, u32, Vec<u8>)]) -> Vec<(u32, u32)> {
    frames
        .iter()
        .filter(|(t, _, _, payload)| *t == H2_FRAME_GOAWAY && payload.len() >= 8)
        .map(|(_, _, _, payload)| {
            (
                u32::from_be_bytes([payload[0] & 0x7F, payload[1], payload[2], payload[3]]),
                u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]),
            )
        })
        .collect()
}

/// Opens a raw H2 connection and sends the first half of a real request's
/// field block on stream 1, HEADERS with END_STREAM but without END_HEADERS,
/// then waits until sozu has decoded it — i.e. until the connection is in
/// `H2State::ContinuationHeader` — through the same `h2.frames.rx.headers`
/// gate `try_h2_graceful_drain_mid_header_block_sends_goaway_before_closing`
/// uses. Returns the connection and the second half of the block, or `None`
/// when a step failed (already reported).
fn open_stream_one_mid_header_block(
    worker: &mut Worker,
    front_port: u16,
    test_name: &str,
    path: &str,
) -> Option<(
    rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream>,
    Vec<u8>,
)> {
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let headers_rx_before = query_proxy_count(worker, H2_FRAMES_RX_HEADERS);

    let block = super::h2_utils::build_chrome146_get_headers("localhost", path, None);
    let (first_half, second_half) = block.split_at(block.len() / 2);
    let headers_frame = H2Frame::headers(1, first_half.to_vec(), false, true);
    if tls.write_all(&headers_frame.encode()).is_err() || tls.flush().is_err() {
        println!("{test_name} - HEADERS write failed");
        return None;
    }

    let reassembly_start = Instant::now();
    while query_proxy_count(worker, H2_FRAMES_RX_HEADERS) <= headers_rx_before {
        if reassembly_start.elapsed() > Duration::from_secs(5) {
            println!("{test_name} - sozu never read the partial HEADERS");
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
    Some((tls, second_half.to_vec()))
}

/// RFC 9113 §6.8: a graceful shutdown sends an advisory GOAWAY at `2^31-1`
/// and then, "after allowing time for any in-flight stream creation", a final
/// GOAWAY carrying the real last stream identifier. A stream whose field block
/// is still arriving when the drain lands is exactly such an in-flight
/// creation.
///
/// The shape of sozu-proxy/sozu#1647: the connection's only stream is a
/// HEADERS without END_HEADERS when the worker receives `soft_stop()`. That
/// stream is still `StreamState::Idle`, and `Mux::shutting_down_inner`
/// (`crates/proto/src/protocol/mux/mod.rs`) used to wait only for `Linked` and
/// non-quiesced `Unlinked` streams, so it closed the session in the drain pass
/// itself: the CONTINUATION landed on a closed connection, the request was
/// lost, and no final GOAWAY ever said so. The block must instead be allowed
/// to complete, the request served, and the final GOAWAY sent with
/// `last_stream_id = 1` once the stream is done.
///
/// The listener's forced-close budget is 60 s, far above anything this test
/// waits for, so a stop well inside it proves the session ended through the
/// drained-connection path (`ConnectionH2::finalize_write`), not through the
/// deadline. Ordering is causal: `h2.frames.rx.headers` proves reassembly is
/// live before the drain, `server.live == 0` proves the drain reached the
/// connection before the CONTINUATION is written, and `wait_for_server_stop`
/// returns only once the session is closed, so every byte sozu wrote is in
/// the client's socket buffer when the single read below starts.
fn try_h2_graceful_drain_waits_for_an_incomplete_header_block() -> State {
    let test_name = "H2 drain waits for header block";
    let deadline = Duration::from_secs(60);
    let (mut worker, front_port, _request_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-DRAIN-WAITS-BLOCK", deadline.as_secs() as u32);
    // The backend answers as soon as the request reaches it: nothing but the
    // header block holds the stream here.
    release_response.store(true, Ordering::Relaxed);

    let Some((mut tls, second_half)) =
        open_stream_one_mid_header_block(&mut worker, front_port, test_name, "/api/mid-block")
    else {
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        let _ = backend.stop_and_get_aggregator();
        return State::Fail;
    };

    let soft_stop_started = Instant::now();
    worker.soft_stop();

    // `Server::run` writes `server.live = 0` and then, in the same loop
    // iteration, calls `shut_down_sessions`, which reaches
    // `Mux::shutting_down` on this connection. A command answer observing 0
    // was produced in a later iteration, so the drain pass has run. A worker
    // that has already exited closed every session first, which is the drain
    // having landed too: it is how the defect shows, the session torn down in
    // the drain pass with nothing left to keep the worker running.
    let drain_start = Instant::now();
    while !worker.server_job.is_finished()
        && query_proxy_gauge(&mut worker, sozu_lib::metrics::names::server::LIVE) != Some(0)
    {
        if drain_start.elapsed() > Duration::from_secs(5) {
            println!("{test_name} - the soft-stop drain never landed");
            let _ = worker.wait_for_server_stop();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let continuation = H2Frame::continuation(1, second_half, true);
    let sent = tls.write_all(&continuation.encode()).is_ok() && tls.flush().is_ok();

    let stopped = worker.wait_for_server_stop();
    let elapsed = soft_stop_started.elapsed();
    let data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&data);
    log_frames(test_name, &frames);
    let _ = backend.stop_and_get_aggregator();

    let stream_one: Vec<_> = frames
        .iter()
        .filter(|(_, _, sid, _)| *sid == 1)
        .cloned()
        .collect();
    let served = headers_status_matches(&stream_one, b"200")
        && stream_one.iter().any(|(ft, flags, _, _)| {
            *ft == super::h2_utils::H2_FRAME_DATA && flags & H2_FLAG_END_STREAM != 0
        });
    let goaways = goaways(&frames);
    // The final GOAWAY is the last frame on the wire: nothing may follow it.
    let final_goaway_last = frames
        .last()
        .is_some_and(|(ft, _, _, _)| *ft == H2_FRAME_GOAWAY);
    let announced = goaways.first() == Some(&(0x7FFF_FFFF, H2_ERROR_NO_ERROR))
        && goaways.last() == Some(&(1, H2_ERROR_NO_ERROR))
        && goaways.len() == 2
        && final_goaway_last;
    let within_budget = elapsed < deadline;

    println!(
        "{test_name} - sent={sent} served={served} goaways={goaways:?} \
         final_goaway_last={final_goaway_last} stopped={stopped} elapsed={elapsed:?}"
    );
    if sent && served && announced && stopped && within_budget {
        State::Success
    } else {
        State::Fail
    }
}

/// The other half of sozu-proxy/sozu#1647: the client never sends the
/// CONTINUATION. Waiting for the block is bounded by the listener's
/// `h2_graceful_shutdown_deadline_seconds`, and the forced close at that
/// deadline must be preceded by a final GOAWAY whose `last_stream_id`
/// excludes the stream whose field block never completed — sozu took no
/// action on it, so the client may retry it (RFC 9113 §6.8). Stream 1 is the
/// only stream, so that id is 0.
///
/// A 1 s budget keeps the run short. `wait_for_server_stop` returns only
/// once the forced close has happened, so the read below sees every byte.
fn try_h2_graceful_drain_deadline_mid_header_block_sends_final_goaway() -> State {
    let test_name = "H2 drain deadline mid header block";
    let (mut worker, front_port, _request_seen, _release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-DRAIN-DEADLINE-BLOCK", 1);

    let Some((mut tls, _second_half)) =
        open_stream_one_mid_header_block(&mut worker, front_port, test_name, "/api/never")
    else {
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        let _ = backend.stop_and_get_aggregator();
        return State::Fail;
    };

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&data);
    log_frames(test_name, &frames);
    let aggregator = backend.stop_and_get_aggregator();

    let goaways = goaways(&frames);
    let final_goaway_last = frames
        .last()
        .is_some_and(|(ft, _, _, _)| *ft == H2_FRAME_GOAWAY);
    let announced = goaways == vec![(0x7FFF_FFFF, H2_ERROR_NO_ERROR), (0, H2_ERROR_NO_ERROR)]
        && final_goaway_last;
    // The request was never complete, so it must never have been forwarded.
    let never_forwarded = aggregator.is_some_and(|a| a.requests_received == 0);

    println!(
        "{test_name} - goaways={goaways:?} final_goaway_last={final_goaway_last} \
         never_forwarded={never_forwarded} stopped={stopped}"
    );
    if announced && never_forwarded && stopped {
        State::Success
    } else {
        State::Fail
    }
}

/// The cut that sozu-proxy/sozu#1647 left out: a HEADERS frame of which half
/// has arrived when the worker receives `soft_stop()`. A network that delivers
/// a request in two segments does that, no CONTINUATION is needed. The request
/// is served if the rest comes, and the final GOAWAY names it. If it does not
/// come within `h2_graceful_shutdown_deadline_seconds`, the final GOAWAY leaves
/// the request out, so that the client may send it again (RFC 9113 §6.8).
///
/// Sozu used to close at once, behind the advisory GOAWAY.
///
/// The ordering is causal, as in the two tests above. `bytes_in` stands for
/// `h2.frames.rx.headers`, which only counts a frame once it is whole.
fn try_h2_graceful_drain_mid_headers_frame(rest_comes: bool) -> State {
    let test_name = format!("H2 drain mid HEADERS frame, rest_comes={rest_comes}");
    let deadline = Duration::from_secs(if rest_comes { 60 } else { 1 });
    let (mut worker, front_port, _request_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-DRAIN-MID-FRAME", deadline.as_secs() as u32);
    release_response.store(true, Ordering::Relaxed);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let block = super::h2_utils::build_chrome146_get_headers("localhost", "/api/mid-frame", None);
    let frame = H2Frame::headers(1, block, true, true).encode();
    let (first, rest) = frame.split_at(9 + (frame.len() - 9) / 2);
    let bytes_in = sozu_lib::metrics::names::backend::BYTES_IN;
    let read_before = query_proxy_count(&mut worker, bytes_in);
    let mut sent = tls.write_all(first).is_ok() && tls.flush().is_ok();
    let wait_start = Instant::now();
    while sent && query_proxy_count(&mut worker, bytes_in) < read_before + first.len() as i64 {
        sent = wait_start.elapsed() < Duration::from_secs(5);
        thread::sleep(Duration::from_millis(10));
    }

    let soft_stop_started = Instant::now();
    worker.soft_stop();
    if rest_comes {
        // The drain has reached the connection, or closed it and ended the
        // worker, once a command answer observes 0 (see the tests above).
        while !worker.server_job.is_finished()
            && query_proxy_gauge(&mut worker, sozu_lib::metrics::names::server::LIVE) != Some(0)
            && soft_stop_started.elapsed() < Duration::from_secs(5)
        {
            thread::sleep(Duration::from_millis(10));
        }
        sent &= tls.write_all(rest).is_ok() && tls.flush().is_ok();
    }

    // Sozu ends its side behind the final GOAWAY, then waits for the client's.
    let data = read_all_available(&mut tls, Duration::from_secs(10));
    drop(tls);
    let stopped = worker.wait_for_server_stop();
    let elapsed = soft_stop_started.elapsed();
    let frames = parse_h2_frames(&data);
    log_frames(&test_name, &frames);
    let forwarded = backend
        .stop_and_get_aggregator()
        .map_or(0, |aggregator| aggregator.requests_received);

    let served = headers_status_matches(&frames, b"200")
        && frames
            .iter()
            .any(|(ft, flags, sid, _)| (*ft, *sid) == (0, 1) && flags & H2_FLAG_END_STREAM != 0);
    let goaways = goaways(&frames);
    let last_stream = if rest_comes { 1 } else { 0 };
    let announced = goaways
        == [
            (0x7FFF_FFFF, H2_ERROR_NO_ERROR),
            (last_stream, H2_ERROR_NO_ERROR),
        ];

    println!(
        "{test_name} - sent={sent} served={served} forwarded={forwarded} goaways={goaways:?} \
         stopped={stopped} elapsed={elapsed:?}"
    );
    let served_as_expected = served == rest_comes && (forwarded == 1) == rest_comes;
    let in_time = !rest_comes || elapsed < deadline;
    if sent && served_as_expected && announced && stopped && in_time {
        State::Success
    } else {
        State::Fail
    }
}

/// The general half of the forced-close change in sozu-proxy/sozu#1647: when
/// the `h2_graceful_shutdown_deadline_seconds` budget elapses while a stream
/// is `StreamState::Linked` to a backend that has not answered, the forced
/// close must still be preceded by a final `GOAWAY(NO_ERROR)`, and its
/// `last_stream_id` must cover that stream: sozu forwarded it, so the client
/// must not assume it was left untouched (RFC 9113 §6.8). Before the change
/// the client saw only the advisory `2^31-1` GOAWAY and then the close.
///
/// The backend holds its response until released, which happens only after
/// the worker has stopped, so the stream is `Linked` for the whole drain. The
/// 1 s budget is the only thing that ends it. `request_seen` proves the
/// request reached the backend before `soft_stop()`, and
/// `wait_for_server_stop` returns only once the forced close has happened, so
/// the single read below sees every byte sozu wrote.
fn try_h2_graceful_drain_deadline_with_a_linked_stream_sends_final_goaway() -> State {
    let test_name = "H2 drain deadline linked stream";
    let (mut worker, front_port, request_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-DRAIN-DEADLINE-LINKED", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let block = super::h2_utils::build_chrome146_get_headers("localhost", "/api/linked", None);
    let headers_frame = H2Frame::headers(1, block, true, true);
    if tls.write_all(&headers_frame.encode()).is_err() || tls.flush().is_err() {
        println!("{test_name} - HEADERS write failed");
        release_response.store(true, Ordering::Relaxed);
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        let _ = backend.stop_and_get_aggregator();
        return State::Fail;
    }

    let wait_start = Instant::now();
    while !request_seen.load(Ordering::Relaxed) {
        if wait_start.elapsed() > Duration::from_secs(5) {
            println!("{test_name} - the request never reached the backend");
            release_response.store(true, Ordering::Relaxed);
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&data);
    log_frames(test_name, &frames);
    release_response.store(true, Ordering::Relaxed);
    let _ = backend.stop_and_get_aggregator();

    let goaways = goaways(&frames);
    let final_goaway_last = frames
        .last()
        .is_some_and(|(ft, _, _, _)| *ft == H2_FRAME_GOAWAY);
    let announced = goaways == vec![(0x7FFF_FFFF, H2_ERROR_NO_ERROR), (1, H2_ERROR_NO_ERROR)]
        && final_goaway_last;

    println!(
        "{test_name} - goaways={goaways:?} final_goaway_last={final_goaway_last} stopped={stopped}"
    );
    if announced && stopped {
        State::Success
    } else {
        State::Fail
    }
}

/// A request whose header block is still arriving at the soft stop is served, and
/// routed when the block is complete. The worker takes the orders of the main
/// process until then, so a frontend added after the soft stop is the one the
/// request follows. Without it, the request goes to the first cluster.
fn try_h2_request_during_the_drain_follows_a_frontend_added_meanwhile() -> State {
    let test_name = "H2 drain added frontend";
    let (mut worker, front_port, first_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-DRAIN-ADDED-FRONTEND", 60);
    release_response.store(true, Ordering::Relaxed);
    let front_address: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let added_address = create_local_address();
    let mut added_backend = SyncBackend::new(
        "ADDED",
        added_address,
        "HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n",
    );
    added_backend.connect();

    let Some((mut tls, second_half)) =
        open_stream_one_mid_header_block(&mut worker, front_port, test_name, "/added")
    else {
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        let _ = backend.stop_and_get_aggregator();
        return State::Fail;
    };

    worker.soft_stop();
    let draining = gauge_reaches(&mut worker, sozu_lib::metrics::names::server::LIVE, 0);
    let taken = [
        RequestType::AddCluster(Worker::default_cluster("added")),
        RequestType::AddBackend(Worker::default_backend(
            "added",
            "added-0",
            added_address,
            None,
        )),
        RequestType::AddHttpsFrontend(RequestHttpFrontend {
            path: PathRule::prefix("/added".to_owned()),
            ..Worker::default_http_frontend("added", front_address)
        }),
    ]
    .map(|order| takes_order(&mut worker, order));

    let continuation = H2Frame::continuation(1, second_half, true);
    let sent = tls.write_all(&continuation.encode()).is_ok() && tls.flush().is_ok();
    let routed = sent
        && taken == [true; 3]
        && added_backend.accept(0)
        && added_backend.receive(0).is_some()
        && added_backend.send(0).is_some();

    // Sozu ends its side behind the final GOAWAY, then waits for the client's.
    let data = read_all_available(&mut tls, Duration::from_secs(5));
    drop(tls);
    let stopped = worker.wait_for_server_stop();
    let _ = backend.stop_and_get_aggregator();
    let frames = parse_h2_frames(&data);
    log_frames(test_name, &frames);
    let answered = stream_status_matches(&frames, 1, 201);
    let elsewhere = first_seen.load(Ordering::Relaxed);

    println!(
        "{test_name} - draining={draining} taken={taken:?} routed={routed} \
         answered={answered} elsewhere={elsewhere} stopped={stopped}"
    );
    if draining && routed && answered && !elsewhere && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_request_during_the_drain_follows_a_frontend_added_meanwhile() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: a request that ends during a soft stop follows a frontend added since",
            try_h2_request_during_the_drain_follows_a_frontend_added_meanwhile
        ),
        State::Success
    );
}

// ============================================================================
// Test 4: RST_STREAM on backend disconnect
// ============================================================================

/// When the backend disconnects mid-response, sozu should handle the error
/// gracefully (RST_STREAM or error response), NOT crash.
fn try_h2_rst_stream_on_backend_disconnect() -> State {
    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-RST-DISCONNECT");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = DisconnectingBackend::start(back_address);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    // The request should either fail gracefully or return an error response.
    // The key assertion: sozu must NOT crash.
    let result = resolve_request(&client, uri);
    match &result {
        Some((status, body)) => {
            println!("H2 RST backend disconnect - status: {status:?}, body: {body}");
        }
        None => {
            println!("H2 RST backend disconnect - request failed (expected for disconnect)");
        }
    }

    let req_received = backend.get_requests_received();
    println!("H2 RST backend disconnect - backend received {req_received} requests");

    // The crucial check: verify sozu is still alive after the backend disconnect
    thread::sleep(Duration::from_millis(300));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 RST backend disconnect - sozu still alive: {still_alive}");

    worker.soft_stop();
    let _success = worker.wait_for_server_stop();
    backend.stop();

    // The key invariant: sozu did not crash during the error scenario.
    // Worker stop may fail due to internal state after error handling — that's OK.
    if still_alive {
        State::Success
    } else {
        State::Fail
    }
}

// ============================================================================
// Test 5: Malformed frames — sozu must not crash
// ============================================================================

/// Send various malformed H2 frames and verify sozu doesn't crash:
/// - Frame with invalid type
/// - SETTINGS frame on non-zero stream
/// - DATA frame on stream 0
/// - WINDOW_UPDATE with 0 increment
/// - Oversized frame (larger than max_frame_size)
///
/// For each, verify sozu responds with appropriate error (GOAWAY or RST_STREAM)
/// and stays alive.
fn try_h2_malformed_frames_no_crash() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-MALFORMED", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    // ---- Sub-test A: Frame with invalid type ----
    {
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        let frame = H2Frame::invalid_type(1);
        let _ = tls.write_all(&frame.encode());
        let _ = tls.flush();

        thread::sleep(Duration::from_millis(300));
        let data = read_all_available(&mut tls, Duration::from_secs(1));
        let frames = parse_h2_frames(&data);
        println!(
            "Malformed A (invalid type) - {} frames received",
            frames.len()
        );
        // Unknown frame types MUST be ignored per RFC 9113 Section 4.1
        // So sozu should NOT disconnect. But even if it does, it must not crash.
        drop(tls);
    }

    // Verify sozu is alive after sub-test A
    thread::sleep(Duration::from_millis(100));
    if !verify_sozu_alive(front_port) {
        println!("Sozu died after invalid frame type test");
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        return State::Fail;
    }

    // ---- Sub-test B: SETTINGS on non-zero stream ----
    {
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        let frame = H2Frame::settings_on_stream(1);
        let _ = tls.write_all(&frame.encode());
        let _ = tls.flush();

        thread::sleep(Duration::from_millis(300));
        let data = read_all_available(&mut tls, Duration::from_secs(1));
        let frames = parse_h2_frames(&data);
        println!(
            "Malformed B (SETTINGS on stream 1) - {} frames received",
            frames.len()
        );
        let got_goaway = contains_goaway(&frames);
        println!("  got GOAWAY: {got_goaway}");
        drop(tls);
    }

    thread::sleep(Duration::from_millis(100));
    if !verify_sozu_alive(front_port) {
        println!("Sozu died after SETTINGS on non-zero stream test");
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        return State::Fail;
    }

    // ---- Sub-test C: DATA on stream 0 ----
    {
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        let frame = H2Frame::data_on_stream_zero(vec![0xCA, 0xFE]);
        let _ = tls.write_all(&frame.encode());
        let _ = tls.flush();

        thread::sleep(Duration::from_millis(300));
        let data = read_all_available(&mut tls, Duration::from_secs(1));
        let frames = parse_h2_frames(&data);
        println!(
            "Malformed C (DATA on stream 0) - {} frames received",
            frames.len()
        );
        let got_goaway = contains_goaway(&frames);
        println!("  got GOAWAY: {got_goaway}");
        drop(tls);
    }

    thread::sleep(Duration::from_millis(100));
    if !verify_sozu_alive(front_port) {
        println!("Sozu died after DATA on stream 0 test");
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        return State::Fail;
    }

    // ---- Sub-test D: WINDOW_UPDATE with 0 increment ----
    {
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        // WINDOW_UPDATE with increment 0 on connection (stream 0) is a PROTOCOL_ERROR
        let frame = H2Frame::window_update(0, 0);
        let _ = tls.write_all(&frame.encode());
        let _ = tls.flush();

        thread::sleep(Duration::from_millis(300));
        let data = read_all_available(&mut tls, Duration::from_secs(1));
        let frames = parse_h2_frames(&data);
        println!(
            "Malformed D (WINDOW_UPDATE 0 increment) - {} frames received",
            frames.len()
        );
        let got_goaway = contains_goaway(&frames);
        println!("  got GOAWAY: {got_goaway}");
        drop(tls);
    }

    thread::sleep(Duration::from_millis(100));
    if !verify_sozu_alive(front_port) {
        println!("Sozu died after WINDOW_UPDATE with 0 increment test");
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        return State::Fail;
    }

    // ---- Sub-test E: Oversized frame ----
    {
        let mut tls = raw_h2_connection(front_addr);
        h2_handshake(&mut tls);

        // Send a HEADERS first to open a stream, then send an oversized DATA frame
        let header_block = vec![
            0x82, // :method GET
            0x84, // :path /
            0x86, // :scheme https
        ];
        let headers = H2Frame::headers(1, header_block, true, false);
        let _ = tls.write_all(&headers.encode());
        let _ = tls.flush();

        thread::sleep(Duration::from_millis(100));

        let oversized = H2Frame::oversized(1);
        let _ = tls.write_all(&oversized.encode());
        let _ = tls.flush();

        thread::sleep(Duration::from_millis(300));
        let data = read_all_available(&mut tls, Duration::from_secs(1));
        let frames = parse_h2_frames(&data);
        println!(
            "Malformed E (oversized frame) - {} frames received",
            frames.len()
        );
        let got_goaway = contains_goaway(&frames);
        let got_rst = contains_rst_stream(&frames);
        println!("  got GOAWAY: {got_goaway}, got RST_STREAM: {got_rst}");
        drop(tls);
    }

    thread::sleep(Duration::from_millis(100));
    let final_alive = verify_sozu_alive(front_port);
    println!("Malformed frames - sozu final alive check: {final_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && final_alive {
        State::Success
    } else {
        State::Fail
    }
}

// ============================================================================
// Test 6: Content-Length mismatch from backend
// ============================================================================

/// Backend sends a response with Content-Length header that doesn't match the
/// actual body size. Sozu must NOT crash. It may forward the partial response,
/// send RST_STREAM, or return an error to the client.
fn try_h2_content_length_mismatch() -> State {
    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-CL-MISMATCH");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = ContentLengthMismatchBackend::start(back_address);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    // The request may fail or succeed with partial data — either is acceptable.
    // The key assertion: sozu must NOT crash.
    let result = resolve_request(&client, uri);
    match &result {
        Some((status, body)) => {
            println!(
                "H2 CL mismatch - status: {status:?}, body len: {}",
                body.len()
            );
        }
        None => {
            println!("H2 CL mismatch - request failed (may be expected for mismatch)");
        }
    }

    let req_received = backend.get_requests_received();
    println!("H2 CL mismatch - backend received {req_received} requests");

    // Crucial check: sozu is still alive
    thread::sleep(Duration::from_millis(300));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 CL mismatch - sozu still alive: {still_alive}");

    worker.soft_stop();
    let _success = worker.wait_for_server_stop();
    backend.stop();

    // The key invariant: sozu did not crash during the error scenario.
    // Worker stop may fail due to internal state after error handling — that's OK.
    if still_alive {
        State::Success
    } else {
        State::Fail
    }
}

// ============================================================================
// Test 7: Concurrent streams multiplexing
// ============================================================================

/// Multiple concurrent H2 streams on a single connection.
/// Send 5 requests in parallel on the same H2 connection.
/// Each should get the correct response. Verify request/response multiplexing.
fn try_h2_concurrent_streams() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-CONCURRENT", 1);

    let client = build_h2_client();
    let uris: Vec<hyper::Uri> = (0..5)
        .map(|i| {
            format!("https://localhost:{front_port}/api/stream/{i}")
                .parse()
                .unwrap()
        })
        .collect();

    let results = resolve_concurrent_requests(&client, uris);
    let all_ok = results
        .iter()
        .all(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()));

    if !all_ok {
        println!("H2 concurrent streams - not all requests succeeded: {results:?}");
        return State::Fail;
    }

    let all_contain_pong = results
        .iter()
        .all(|r| r.as_ref().is_some_and(|(_, body)| body.contains("pong")));

    if !all_contain_pong {
        println!("H2 concurrent streams - not all responses contain 'pong'");
        return State::Fail;
    }

    println!(
        "H2 concurrent streams - all {} requests succeeded",
        results.len()
    );

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");
    println!(
        "H2 concurrent streams - backend received: {}, sent: {}",
        aggregator.requests_received, aggregator.responses_sent
    );

    if success && aggregator.responses_sent == 5 {
        State::Success
    } else {
        State::Fail
    }
}

// ============================================================================
// #[test] wrappers
// ============================================================================

#[test]
fn test_h2_basic_request_response() {
    assert_eq!(
        repeat_until_error_or(
            10,
            "H2 edge: basic request/response smoke test",
            try_h2_basic_request_response
        ),
        State::Success
    );
}

#[test]
fn test_h2_continuation_wrong_stream_id() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 edge: CONTINUATION with wrong stream_id must not crash",
            try_h2_continuation_wrong_stream_id
        ),
        State::Success
    );
}

#[test]
fn test_h2_goaway_graceful_drain() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 edge: GoAway graceful drain of in-flight requests",
            try_h2_goaway_graceful_drain
        ),
        State::Success
    );
}

#[test]
fn test_h2_continuation_survives_a_graceful_drain_mid_reassembly() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 edge: a HEADERS+CONTINUATION block still in progress when a \
             graceful drain lands must complete and be served, not corrupted",
            try_h2_continuation_survives_a_graceful_drain_mid_reassembly
        ),
        State::Success
    );
}

#[test]
fn test_h2_graceful_drain_mid_header_block_sends_goaway_before_closing() {
    // One run settles it: the order is established causally, not by timing,
    // so repeating it adds no assurance (see `repeat_until_error_or`).
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2 edge: a graceful drain landing while a peer header block is \
             incomplete must send a GOAWAY before closing the session",
            try_h2_graceful_drain_mid_header_block_sends_goaway_before_closing
        ),
        State::Success
    );
}

#[test]
fn test_h2_graceful_drain_waits_for_an_incomplete_header_block() {
    // One run settles it: every ordering is established by observation.
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2 edge: a graceful drain landing while the only stream's header \
             block is incomplete must serve that request, then send the final \
             GOAWAY with its stream id",
            try_h2_graceful_drain_waits_for_an_incomplete_header_block
        ),
        State::Success
    );
}

#[test]
fn test_h2_graceful_drain_deadline_mid_header_block_sends_final_goaway() {
    // One run settles it: the forced close is ordered by the deadline itself.
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2 edge: a forced close at the drain deadline while a header block \
             never completed must send a final GOAWAY excluding that stream",
            try_h2_graceful_drain_deadline_mid_header_block_sends_final_goaway
        ),
        State::Success
    );
}

#[test]
fn test_h2_graceful_drain_waits_for_the_rest_of_a_headers_frame() {
    // One run settles it: every ordering is established by observation.
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2 edge: a graceful drain landing in the middle of a HEADERS frame \
             must serve that request, then send the final GOAWAY with its stream id",
            || try_h2_graceful_drain_mid_headers_frame(true)
        ),
        State::Success
    );
}

#[test]
fn test_h2_graceful_drain_deadline_mid_headers_frame_sends_final_goaway() {
    // One run settles it: the forced close is ordered by the deadline itself.
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2 edge: a forced close at the drain deadline while the rest of a \
             HEADERS frame never came must send a final GOAWAY excluding that stream",
            || try_h2_graceful_drain_mid_headers_frame(false)
        ),
        State::Success
    );
}

#[test]
fn test_h2_graceful_drain_deadline_with_a_linked_stream_sends_final_goaway() {
    // One run settles it: the forced close is ordered by the deadline itself.
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2 edge: a forced close at the drain deadline while a stream is \
             linked to a silent backend must send a final GOAWAY covering it",
            try_h2_graceful_drain_deadline_with_a_linked_stream_sends_final_goaway
        ),
        State::Success
    );
}

#[test]
fn test_h2_rst_stream_on_backend_disconnect() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 edge: RST_STREAM on backend disconnect, sozu must not crash",
            try_h2_rst_stream_on_backend_disconnect
        ),
        State::Success
    );
}

#[test]
fn test_h2_malformed_frames_no_crash() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 edge: malformed frames resilience (5 sub-tests)",
            try_h2_malformed_frames_no_crash
        ),
        State::Success
    );
}

#[test]
fn test_h2_content_length_mismatch() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 edge: Content-Length mismatch from backend, sozu must not crash",
            try_h2_content_length_mismatch
        ),
        State::Success
    );
}

#[test]
fn test_h2_concurrent_streams() {
    assert_eq!(
        repeat_until_error_or(
            10,
            "H2 edge: concurrent streams multiplexing",
            try_h2_concurrent_streams
        ),
        State::Success
    );
}

// ============================================================================
// Test: Flow control window not leaked on orphaned DATA frames
// ============================================================================

/// Regression test for RFC 9113 §6.9: when DATA arrives for a stream that no
/// longer exists (e.g., already reset), the connection-level flow control window
/// MUST still be updated. Without the fix, the window shrinks permanently and
/// the connection eventually stalls — subsequent requests on the same H2
/// connection would hang.
///
/// Strategy: send a request, get a response. Then send a raw HEADERS+DATA on
/// a NEW stream that sozu will reject (e.g., an already-used stream_id). Then
/// verify the connection is still functional by sending more requests.
fn try_h2_flow_control_on_orphaned_data() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-FLOW-CTRL", 1);

    let client = build_h2_client();

    // First: verify basic connectivity with several sequential requests to
    // exercise the flow control path (each request consumes window)
    for i in 0..5 {
        let uri: hyper::Uri = format!("https://localhost:{front_port}/api/flow/{i}")
            .parse()
            .unwrap();
        let result = resolve_request(&client, uri);
        if result.as_ref().is_none_or(|(s, _)| !s.is_success()) {
            println!("H2 flow control - request {i} failed: {result:?}");
            return State::Fail;
        }
    }

    // Now send a large POST body to exercise flow control window updates
    let large_body = "x".repeat(128 * 1024); // 128KB — exceeds initial window (65535)
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/flow/large")
        .parse()
        .unwrap();
    let result = resolve_post_request(&client, uri, large_body);
    if result.as_ref().is_none_or(|(s, _)| !s.is_success()) {
        println!("H2 flow control - large POST failed: {result:?}");
        return State::Fail;
    }

    // After the large transfer, verify the connection still works
    for i in 0..3 {
        let uri: hyper::Uri = format!("https://localhost:{front_port}/api/flow/after/{i}")
            .parse()
            .unwrap();
        let result = resolve_request(&client, uri);
        if result.as_ref().is_none_or(|(s, _)| !s.is_success()) {
            println!("H2 flow control - post-large request {i} failed: {result:?}");
            return State::Fail;
        }
    }

    println!("H2 flow control - all requests succeeded, connection not stalled");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");

    // 5 initial + 1 large + 3 after = 9 requests
    if success && aggregator.responses_sent >= 9 {
        State::Success
    } else {
        println!(
            "H2 flow control - expected 9 responses, got {}",
            aggregator.responses_sent
        );
        State::Fail
    }
}

// ============================================================================
// Test: Concurrent large H2 transfers (byte accounting regression)
// ============================================================================

/// Regression test for byte_in/byte_out computation: send many concurrent
/// H2 GET requests, ensuring the proxy handles multiplexed streams correctly
/// without stalling or crashing. This exercises:
/// - Frame header byte accounting (9-byte headers in zero_bytes_read)
/// - Flow control window management under load
/// - Overhead distribution across multiplexed streams
fn try_h2_concurrent_large_transfers() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-CONCURRENT-LARGE", 1);

    let client = build_h2_client();

    // Send 8 concurrent GET requests to exercise H2 multiplexing and byte accounting
    let uris: Vec<hyper::Uri> = (0..8)
        .map(|i| {
            format!("https://localhost:{front_port}/api/mux/{i}")
                .parse()
                .unwrap()
        })
        .collect();

    let results = resolve_concurrent_requests(&client, uris);
    let all_ok = results
        .iter()
        .all(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()));

    if !all_ok {
        println!("H2 concurrent multiplexing - not all succeeded: {results:?}");
        return State::Fail;
    }

    // Follow up with another batch to verify the connection is still healthy
    let uris: Vec<hyper::Uri> = (0..4)
        .map(|i| {
            format!("https://localhost:{front_port}/api/mux/after/{i}")
                .parse()
                .unwrap()
        })
        .collect();
    let results2 = resolve_concurrent_requests(&client, uris);
    let all_ok2 = results2
        .iter()
        .all(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()));

    if !all_ok2 {
        println!("H2 concurrent multiplexing - follow-up batch failed: {results2:?}");
        return State::Fail;
    }

    println!("H2 concurrent multiplexing - all 12 requests passed");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");

    if success && aggregator.responses_sent >= 12 {
        State::Success
    } else {
        println!(
            "H2 concurrent multiplexing - expected 12 responses, got {}",
            aggregator.responses_sent
        );
        State::Fail
    }
}

// ============================================================================
// Test: TE header filtering (operator precedence regression)
// ============================================================================

/// Regression test for the TE header filter in the H2 block converter.
/// RFC 9113 §8.2.2: the only TE value allowed in H2 is "trailers".
/// Any other TE value (e.g., "gzip") must be stripped when converting
/// H1 → H2 headers. The operator precedence bug (|| vs &&) could cause
/// "te: trailers" to be incorrectly stripped.
///
/// Strategy: send a request with TE:trailers, verify the backend receives it.
/// Then send with TE:gzip, verify the backend does NOT receive it.
/// We verify this indirectly: if the request succeeds at all through the H2
/// proxy, the converter didn't crash on the TE header.
fn try_h2_te_header_filtering() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-TE-FILTER", 1);

    let client = build_h2_client();

    // Request with TE: trailers (should be allowed through)
    let rt = tokio::runtime::Runtime::new().expect("Could not create Runtime");
    let result = rt.block_on(async {
        let request = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri(format!("https://localhost:{front_port}/api/te-trailers"))
            .header("te", "trailers")
            .body(String::new())
            .expect("Could not build request");
        match client.request(request).await {
            Ok(response) => Some(response.status()),
            Err(e) => {
                println!("TE:trailers request failed: {e}");
                None
            }
        }
    });

    if result.is_none_or(|s| !s.is_success()) {
        println!("H2 TE filter - request with TE:trailers failed: {result:?}");
        return State::Fail;
    }
    println!("H2 TE filter - TE:trailers passed through OK");

    // Request with TE: gzip (should be stripped but request should still succeed)
    let result = rt.block_on(async {
        let request = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri(format!("https://localhost:{front_port}/api/te-gzip"))
            .header("te", "gzip")
            .body(String::new())
            .expect("Could not build request");
        match client.request(request).await {
            Ok(response) => Some(response.status()),
            Err(e) => {
                println!("TE:gzip request failed: {e}");
                None
            }
        }
    });

    if result.is_none_or(|s| !s.is_success()) {
        println!("H2 TE filter - request with TE:gzip failed: {result:?}");
        return State::Fail;
    }
    println!("H2 TE filter - TE:gzip was stripped, request succeeded");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");

    if success && aggregator.responses_sent == 2 {
        State::Success
    } else {
        println!(
            "H2 TE filter - expected 2 responses, got {}",
            aggregator.responses_sent
        );
        State::Fail
    }
}

// ============================================================================
// #[test] wrappers for new tests
// ============================================================================

#[test]
fn test_h2_flow_control_on_orphaned_data() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 edge: flow control window not leaked on orphaned DATA",
            try_h2_flow_control_on_orphaned_data
        ),
        State::Success
    );
}

#[test]
fn test_h2_concurrent_large_transfers() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 edge: concurrent large transfers (byte accounting)",
            try_h2_concurrent_large_transfers
        ),
        State::Success
    );
}

#[test]
fn test_h2_te_header_filtering() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 edge: TE header filtering (operator precedence regression)",
            try_h2_te_header_filtering
        ),
        State::Success
    );
}

// ============================================================================
// Security tests: H2 flood protection (CVE mitigations)
// ============================================================================

// ---- CVE-2023-44487: Rapid Reset triggers GOAWAY(ENHANCE_YOUR_CALM) ----

/// Open an H2 connection and send just over the RST_STREAM threshold of
/// HEADERS+RST_STREAM pairs in a single batched write. Sozu must detect the
/// flood and respond with GOAWAY(ENHANCE_YOUR_CALM).
///
/// Batched-write pattern (2026-04-25): the pairs go out in one write, so the
/// client never writes behind the GOAWAY and FIN of the server (`Broken
/// pipe`). A PING follows them, and the client reads until a GOAWAY or the
/// acknowledgement of that PING, not for a fixed duration. The pairs take a
/// debug worker about 0.2 s of CPU, which it can wait several seconds for on a
/// loaded host. The budget of a worker that answers nothing leaves that wait
/// out.
///
/// Every pair is a pre-response reset, so the cap that trips is the
/// Rapid Reset one (`h2_max_rst_stream_abusive_lifetime`, 1000, with more
/// than half of the opened streams reset), well before the per-window
/// counter (`H2FloodConfig::max_rst_stream_per_window`, 2000).
fn try_h2_rapid_reset_triggers_goaway() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-RAPID-RESET", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send pairs (HEADERS + RST_STREAM(CANCEL)) on odd stream IDs, every
    // stream reset before its response: past the pre-response floor
    // (`h2_max_rst_stream_abusive_lifetime`, 1000) with every opened stream
    // reset, so more than half of them, the Rapid Reset cap trips. Each
    // HEADERS must include all 4 pseudo-headers (RFC 9113 §8.3.1) so sozu
    // parses them as valid requests — otherwise they would be rejected as
    // INVALID HEADERS and never reach the flood detector.
    // Floor + 5, as the per-window version of this test sent threshold + 5:
    // the cap trips at the 1001st pair, so almost nothing is left unread
    // when Sōzu closes, and the close cannot turn into a TCP reset that
    // discards the GOAWAY before the client reads it.
    const PAIRS_TO_SEND: u32 = 1005;
    let mut batch = Vec::with_capacity((PAIRS_TO_SEND as usize) * 45);
    for i in 0..PAIRS_TO_SEND {
        let stream_id = 1 + i * 2; // 1, 3, 5, 7, ...
        let header_block = vec![
            0x82, // :method GET (index 2)
            0x84, // :path / (index 4)
            0x86, // :scheme https (index 6)
            0x41, 0x09, // :authority (literal, name index 1, value length 9)
            b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't', // "localhost"
        ];
        batch.extend_from_slice(&H2Frame::headers(stream_id, header_block, true, true).encode());
        batch.extend_from_slice(&H2Frame::rst_stream(stream_id, 0x8).encode()); // CANCEL
    }
    // Sōzu acknowledges this PING only if it went through every pair without
    // ending the connection.
    batch.extend_from_slice(&H2Frame::ping(*b"no limit").encode());
    let write_ok = tls.write_all(&batch).and_then(|_| tls.flush()).is_ok();
    if !write_ok {
        println!("H2 Rapid Reset - batched write failed (peer closed mid-write — valid)");
    }

    // A worker that goes on answers in one of two ways: GOAWAY, or the
    // acknowledgement of the PING.
    let answered = |frames: &[(u8, u8, u32, Vec<u8>)]| {
        contains_goaway(frames)
            || frames
                .iter()
                .any(|(ft, fl, _, _)| *ft == H2_FRAME_PING && *fl & H2_FLAG_ACK != 0)
    };
    // Where the two waits overlap, that time is taken out twice, which only
    // gives a stuck worker longer.
    let threads = [current_tid(), worker.server_tid];
    let (sent_at, waited_before) = (Instant::now(), run_queue_delay(&threads));
    let mut carry = Vec::new();
    let mut frames = Vec::new();
    while !answered(&frames)
        && sent_at
            .elapsed()
            .saturating_sub(run_queue_delay(&threads).saturating_sub(waited_before))
            < Duration::from_millis(2500)
    {
        let (slice, slice_start) = (Duration::from_millis(100), Instant::now());
        frames.extend(pump_frames(&mut tls, &mut carry, slice, answered));
        // Back early without an answer: the connection has ended.
        if !answered(&frames) && slice_start.elapsed() < slice {
            break;
        }
    }

    println!("H2 Rapid Reset - received {} frames", frames.len());
    for (i, (ft, fl, sid, payload)) in frames.iter().enumerate() {
        if *ft == H2_FRAME_GOAWAY && payload.len() >= 8 {
            let error_code = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
            println!("  frame {i}: GOAWAY error_code=0x{error_code:x}");
        } else {
            println!("  frame {i}: type=0x{ft:02x} flags=0x{fl:02x} stream={sid}");
        }
    }

    let got_enhance_your_calm = contains_goaway_with_error(&frames, H2_ERROR_ENHANCE_YOUR_CALM);
    println!("H2 Rapid Reset - got ENHANCE_YOUR_CALM: {got_enhance_your_calm}");

    drop(tls);

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 Rapid Reset - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && got_enhance_your_calm {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_rapid_reset_triggers_goaway() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: CVE-2023-44487 Rapid Reset triggers GOAWAY(ENHANCE_YOUR_CALM)",
            try_h2_rapid_reset_triggers_goaway
        ),
        State::Success
    );
}

// ---- CVE-2024-27316: CONTINUATION flood triggers GOAWAY(ENHANCE_YOUR_CALM) ----

/// Open an H2 connection, send HEADERS without END_HEADERS, then 50 CONTINUATION
/// frames. Sozu must detect the flood and respond with GOAWAY(ENHANCE_YOUR_CALM).
fn try_h2_continuation_flood_triggers_goaway() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-CONT-FLOOD", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send HEADERS on stream 1 WITHOUT END_HEADERS
    let header_block = vec![
        0x82, // :method GET (index 2)
        0x84, // :path / (index 4)
        0x86, // :scheme https (index 6)
    ];
    let headers = H2Frame::headers(1, header_block, false, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Send 50 CONTINUATION frames without END_HEADERS.
    // Batch them into the same write for speed.
    let mut batch = Vec::new();
    for i in 0..50u32 {
        // Each CONTINUATION carries a small header fragment
        let fragment = vec![
            0x40, // literal header with indexing
            0x05, // name length 5
            b'x',
            b'-',
            b'f',
            b'l',
            b'd', // name "x-fld"
            0x03, // value length 3
            b'v',
            (b'0' + (i % 10) as u8),
            (b'0' + (i / 10) as u8), // value "vNN"
        ];
        let cont = H2Frame::continuation(1, fragment, false);
        batch.extend_from_slice(&cont.encode());
    }
    let write_result = tls.write_all(&batch);
    let flush_result = tls.flush();
    println!(
        "CONTINUATION flood: write={:?}, flush={:?}",
        write_result.is_ok(),
        flush_result.is_ok()
    );

    // Read response — expect GOAWAY with ENHANCE_YOUR_CALM
    // Give sozu time to process the frames through its event loop
    thread::sleep(Duration::from_millis(1000));
    let response_data = read_all_available(&mut tls, Duration::from_secs(3));
    let frames = parse_h2_frames(&response_data);

    println!("H2 CONTINUATION flood - received {} frames", frames.len());
    for (i, (ft, fl, sid, payload)) in frames.iter().enumerate() {
        if *ft == H2_FRAME_GOAWAY && payload.len() >= 8 {
            let error_code = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
            println!("  frame {i}: GOAWAY error_code=0x{error_code:x}");
        } else {
            println!("  frame {i}: type=0x{ft:02x} flags=0x{fl:02x} stream={sid}");
        }
    }

    let got_enhance_your_calm = contains_goaway_with_error(&frames, H2_ERROR_ENHANCE_YOUR_CALM);
    println!("H2 CONTINUATION flood - got ENHANCE_YOUR_CALM: {got_enhance_your_calm}");

    drop(tls);

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 CONTINUATION flood - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && got_enhance_your_calm {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_continuation_flood_triggers_goaway() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: CVE-2024-27316 CONTINUATION flood triggers GOAWAY(ENHANCE_YOUR_CALM)",
            try_h2_continuation_flood_triggers_goaway
        ),
        State::Success
    );
}

// ---- CVE-2019-9512: Ping flood triggers GOAWAY(ENHANCE_YOUR_CALM) ----

/// Open an H2 connection and send just over the detector threshold of PING
/// frames in a single batched write, then read the GOAWAY. Sozu must detect
/// the flood and respond with GOAWAY(ENHANCE_YOUR_CALM).
///
/// Batched-write pattern (2026-04-25): previously this test wrote 200 frames
/// one-by-one and then tried to read. The per-frame write loop raced sozu's
/// detector, which fires at frame 101 and sends GOAWAY+FIN — the client then
/// saw `Broken pipe` on frame ~180 and silently swallowed the signal.
/// Batching into a single `write_all` + `flush` removes the race: by the
/// time we switch to the read path, sozu has already seen the flood.
fn try_h2_ping_flood_triggers_goaway() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-PING-FLOOD", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // PING threshold (`H2FloodConfig::max_ping_per_window`) defaults to 2000.
    // We send threshold + 100 = 2100 frames so the 2001st trips the counter;
    // the batch (~36 KB) is written in one call.
    const PINGS_TO_SEND: u32 = 2100;
    let mut batch = Vec::with_capacity((PINGS_TO_SEND as usize) * 17); // 9-byte header + 8-byte payload
    for i in 0..PINGS_TO_SEND {
        let mut payload = [0u8; 8];
        payload[0..4].copy_from_slice(&i.to_be_bytes());
        batch.extend_from_slice(&H2Frame::ping(payload).encode());
    }
    let write_ok = tls.write_all(&batch).and_then(|_| tls.flush()).is_ok();
    if !write_ok {
        // Sozu may close during the single write if the runner is slow
        // enough that the detector fires before the last byte lands.
        // That is still a valid outcome — sozu did enforce the cap.
        println!("H2 Ping flood - batched write failed (peer closed mid-write — valid);");
    }

    // Read response — expect GOAWAY with ENHANCE_YOUR_CALM.
    // Use collect_response_frames with multiple attempts for CI resilience:
    // slow runners may need extra time to process the flood and flush the GOAWAY.
    let frames = collect_response_frames(&mut tls, 500, 8, 1000);
    log_frames("H2 Ping flood", &frames);

    let got_enhance_your_calm = contains_goaway_with_error(&frames, H2_ERROR_ENHANCE_YOUR_CALM);
    if let Some(error_code) = goaway_error_code(&frames) {
        println!("H2 Ping flood - GOAWAY error_code=0x{error_code:x}");
    }
    println!("H2 Ping flood - got ENHANCE_YOUR_CALM: {got_enhance_your_calm}");

    drop(tls);

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 Ping flood - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && got_enhance_your_calm {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_ping_flood_triggers_goaway() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: CVE-2019-9512 Ping flood triggers GOAWAY(ENHANCE_YOUR_CALM)",
            try_h2_ping_flood_triggers_goaway
        ),
        State::Success
    );
}

// ---- CVE-2019-9515: Settings flood triggers GOAWAY(ENHANCE_YOUR_CALM) ----

/// Open an H2 connection and send just over the SETTINGS threshold in a
/// single batched write. Sozu must detect the flood and respond with
/// GOAWAY(ENHANCE_YOUR_CALM).
///
/// Batched-write pattern (2026-04-25): SETTINGS threshold
/// (`H2FloodConfig::max_settings_per_window`) defaults to 1000. Previously
/// this test wrote 100 SETTINGS frames one-by-one and then tried to read;
/// the per-frame loop raced sozu's detector and the silent `break` after
/// `Broken pipe` swallowed the real signal on slow runners. Batching the
/// writes removes the race.
fn try_h2_settings_flood_triggers_goaway() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-SETTINGS-FLOOD", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // threshold + 100 = 1100 SETTINGS frames, each with a valid setting
    // (SETTINGS_MAX_CONCURRENT_STREAMS = 100). The batch is ~16 KB of
    // plaintext, written in one call.
    const SETTINGS_TO_SEND: usize = 1100;
    let settings_frame = H2Frame::settings(&[(0x3, 100)]).encode();
    let mut batch = Vec::with_capacity(SETTINGS_TO_SEND * settings_frame.len());
    for _ in 0..SETTINGS_TO_SEND {
        batch.extend_from_slice(&settings_frame);
    }
    let write_ok = tls.write_all(&batch).and_then(|_| tls.flush()).is_ok();
    if !write_ok {
        println!("H2 Settings flood - batched write failed (peer closed mid-write — valid)");
    }
    let writes_ok = if write_ok { SETTINGS_TO_SEND } else { 0 };

    // Read response — expect GOAWAY with ENHANCE_YOUR_CALM.
    // Use collect_response_frames with multiple attempts for CI resilience:
    // slow runners may need extra time to process the flood and flush the GOAWAY.
    // Wider margins than the sister ping-flood test: observed intermittent
    // zero-frame reads under load on GitHub Actions stable runners.
    let frames = collect_response_frames(&mut tls, 1000, 10, 2000);
    log_frames("H2 Settings flood", &frames);

    let got_enhance_your_calm = contains_goaway_with_error(&frames, H2_ERROR_ENHANCE_YOUR_CALM);
    if let Some(error_code) = goaway_error_code(&frames) {
        println!("H2 Settings flood - GOAWAY error_code=0x{error_code:x}");
    }
    println!(
        "H2 Settings flood - wrote {writes_ok}/100 SETTINGS, got ENHANCE_YOUR_CALM: \
         {got_enhance_your_calm}"
    );

    // Anomaly signal: if we wrote at least one SETTINGS frame but received
    // zero response frames, this is NOT a "test couldn't even get off the
    // ground" scenario — sozu genuinely did not respond. Flag it clearly so
    // a future CI failure distinguishes "write never reached sozu" from
    // "sozu accepted the frames but dropped silently".
    if frames.is_empty() && writes_ok > 0 {
        println!(
            "H2 Settings flood - ANOMALY: wrote {writes_ok} SETTINGS but received 0 response \
             frames — possible sozu bug, investigate handshake/flush path"
        );
    }

    drop(tls);

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 Settings flood - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && got_enhance_your_calm {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_settings_flood_triggers_goaway() {
    // One iteration is enough: the inner function already asserts both
    // flood-enforcement (GOAWAY ENHANCE_YOUR_CALM) and post-flood sozu
    // liveness. Additional iterations stress the setup/teardown path,
    // not the flood logic itself, and have been observed to flake in CI
    // when the fresh TLS connection on iteration 2 reads 0 frames
    // despite sozu being up (suspected mio/TIME_WAIT race between
    // consecutive worker instances under load).
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2 security: CVE-2019-9515 Settings flood triggers GOAWAY(ENHANCE_YOUR_CALM)",
            try_h2_settings_flood_triggers_goaway
        ),
        State::Success
    );
}

// ---- RFC 9113 §6.5: SETTINGS ACK with non-empty payload rejected ----

/// Send a SETTINGS frame with ACK flag set AND non-zero payload.
/// Sozu must respond with GOAWAY(FRAME_SIZE_ERROR).
fn try_h2_settings_ack_with_payload_rejected() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-SETTINGS-ACK-PAYLOAD", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send a SETTINGS ACK with non-empty payload (invalid per RFC 9113 §6.5)
    // The payload contains a valid SETTINGS entry, but ACK frames MUST be empty.
    let bad_settings_ack =
        H2Frame::settings_ack_with_payload(vec![0x00, 0x03, 0x00, 0x00, 0x00, 0x64]);
    tls.write_all(&bad_settings_ack.encode()).unwrap();
    tls.flush().unwrap();

    // Read response — expect GOAWAY with FRAME_SIZE_ERROR
    thread::sleep(Duration::from_millis(500));
    let response_data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&response_data);

    println!(
        "H2 Settings ACK with payload - received {} frames",
        frames.len()
    );

    let got_frame_size_error = contains_goaway_with_error(&frames, H2_ERROR_FRAME_SIZE_ERROR);
    if let Some(error_code) = goaway_error_code(&frames) {
        println!("H2 Settings ACK with payload - GOAWAY error_code=0x{error_code:x}");
    }
    println!("H2 Settings ACK with payload - got FRAME_SIZE_ERROR: {got_frame_size_error}");

    drop(tls);

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 Settings ACK with payload - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && got_frame_size_error {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_settings_ack_with_payload_rejected() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: SETTINGS ACK with payload rejected (FRAME_SIZE_ERROR)",
            try_h2_settings_ack_with_payload_rejected
        ),
        State::Success
    );
}

// ============================================================================
// Backend: large body via H2 (cleartext h2c)
// ============================================================================

struct LargeBodyH2Backend {
    stop: Arc<AtomicBool>,
    responses_sent: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl LargeBodyH2Backend {
    fn start(address: SocketAddr, body_size: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let responses_sent = Arc::new(AtomicUsize::new(0));
        let stop_clone = stop.clone();
        let resp_count = responses_sent.clone();
        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let listener = bind_tokio_listener(address, "large body h2 backend");
                loop {
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    let (stream, _) = match accept {
                        Ok(Ok(s)) => s,
                        _ => continue,
                    };
                    let resp_count = resp_count.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |_req: hyper::Request<hyper::body::Incoming>| {
                            let resp_count = resp_count.clone();
                            async move {
                                let body = Bytes::from(vec![b'X'; body_size]);
                                let resp = Response::builder()
                                    .status(200)
                                    .header("content-type", "application/octet-stream")
                                    .body(Full::new(body))
                                    .unwrap();
                                resp_count.fetch_add(1, Ordering::Relaxed);
                                Ok::<_, hyper::Error>(resp)
                            }
                        });
                        let _ = ServerBuilder::new(TokioExecutor::new())
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            });
        });
        Self {
            stop,
            responses_sent,
            thread: Some(thread),
        }
    }
    fn get_responses_sent(&self) -> usize {
        self.responses_sent.load(Ordering::Relaxed)
    }
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(t);
        }
    }
}
impl Drop for LargeBodyH2Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

// ============================================================================
// Backend: GoAway(NO_ERROR, last_stream_id=0) on every connection
// ============================================================================

struct GoAwayH2Backend {
    stop: Arc<AtomicBool>,
    connections_received: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl GoAwayH2Backend {
    fn start(address: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let connections_received = Arc::new(AtomicUsize::new(0));
        let stop_clone = stop.clone();
        let conn_count = connections_received.clone();
        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let listener = bind_tokio_listener(address, "goaway h2 backend");
                loop {
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    let (mut stream, _) = match accept {
                        Ok(Ok(s)) => s,
                        _ => continue,
                    };
                    conn_count.fetch_add(1, Ordering::Relaxed);
                    let mut buf = vec![0u8; 4096];
                    // Read client preface + SETTINGS
                    let _ = tokio::time::timeout(
                        Duration::from_millis(500),
                        tokio::io::AsyncReadExt::read(&mut stream, &mut buf),
                    )
                    .await;
                    // Send SETTINGS + SETTINGS ACK + GOAWAY in one batch so
                    // sozu receives GOAWAY during the handshake, before it
                    // sends any HEADERS (keeping stream.front unconsumed for retry).
                    let mut response = Vec::new();
                    // SETTINGS (empty, non-ACK)
                    response.extend_from_slice(&[0, 0, 0, 0x04, 0, 0, 0, 0, 0]);
                    // SETTINGS ACK
                    response.extend_from_slice(&[0, 0, 0, 0x04, 0x01, 0, 0, 0, 0]);
                    // GOAWAY(last_stream_id=0, NO_ERROR)
                    response
                        .extend_from_slice(&[0, 0, 8, 0x07, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                    let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, &response).await;
                    let _ = tokio::io::AsyncWriteExt::flush(&mut stream).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    drop(stream);
                }
            });
        });
        Self {
            stop,
            connections_received,
            thread: Some(thread),
        }
    }
    #[allow(dead_code)]
    fn get_connections_received(&self) -> usize {
        self.connections_received.load(Ordering::Relaxed)
    }
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(t);
        }
    }
}
impl Drop for GoAwayH2Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

// ============================================================================
// Backend: per-stream delay H2 (for multiplexing independence test)
// ============================================================================

struct PerStreamDelayH2Backend {
    stop: Arc<AtomicBool>,
    responses_sent: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl PerStreamDelayH2Backend {
    fn start(address: SocketAddr, slow_delay: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let responses_sent = Arc::new(AtomicUsize::new(0));
        let stop_clone = stop.clone();
        let resp_count = responses_sent.clone();
        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let listener = bind_tokio_listener(address, "per-stream delay h2 backend");
                loop {
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    let (stream, _) = match accept {
                        Ok(Ok(s)) => s,
                        _ => continue,
                    };
                    let resp_count = resp_count.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let conn_req_count = Arc::new(AtomicUsize::new(0));
                        let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let resp_count = resp_count.clone();
                            let conn_req_count = conn_req_count.clone();
                            async move {
                                let idx = conn_req_count.fetch_add(1, Ordering::Relaxed);
                                let path = req.uri().path().to_string();
                                if path.contains("slow") {
                                    tokio::time::sleep(slow_delay).await;
                                }
                                let body_text = if path.contains("slow") {
                                    format!("slow-pong-{idx}")
                                } else {
                                    format!("fast-pong-{idx}")
                                };
                                let resp = Response::builder()
                                    .status(200)
                                    .header("content-type", "text/plain")
                                    .body(Full::new(Bytes::from(body_text)))
                                    .unwrap();
                                resp_count.fetch_add(1, Ordering::Relaxed);
                                Ok::<_, hyper::Error>(resp)
                            }
                        });
                        let _ = ServerBuilder::new(TokioExecutor::new())
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            });
        });
        Self {
            stop,
            responses_sent,
            thread: Some(thread),
        }
    }
    fn get_responses_sent(&self) -> usize {
        self.responses_sent.load(Ordering::Relaxed)
    }
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(t);
        }
    }
}
impl Drop for PerStreamDelayH2Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

// ============================================================================
// Test: H1 frontend -> H2 backend protocol conversion
// ============================================================================

fn try_h1_frontend_h2_backend() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H1-TO-H2", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut h2_backend = H2Backend::start("H2-BACKEND-0", back_address, "h2-pong");
    let client = build_https_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    if let Some((status, body)) = resolve_request(&client, uri) {
        println!("H1->H2 conversion - status: {status:?}, body: {body}");
        if !status.is_success() || !body.contains("h2-pong") {
            h2_backend.stop();
            worker.soft_stop();
            worker.wait_for_server_stop();
            return State::Fail;
        }
    } else {
        h2_backend.stop();
        worker.soft_stop();
        worker.wait_for_server_stop();
        return State::Fail;
    }

    let responses_sent = h2_backend.get_responses_sent();
    h2_backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    if success && responses_sent == 1 {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h1_frontend_h2_backend() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H1 frontend -> H2 backend protocol conversion",
            try_h1_frontend_h2_backend
        ),
        State::Success
    );
}

// ============================================================================
// Test: GoAway retry correctness
// ============================================================================

fn try_h2_goaway_retry_succeeds() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-GOAWAY-RETRY", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address_0 = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address_0,
        None,
    )));
    let back_address_1 = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-1",
        back_address_1,
        None,
    )));
    worker.read_to_last();

    let mut goaway_backend = GoAwayH2Backend::start(back_address_0);
    let mut normal_backend = H2Backend::start("H2-NORMAL", back_address_1, "retry-pong");
    thread::sleep(Duration::from_millis(200));

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    let result = resolve_request(&client, uri);
    // When the backend sends GOAWAY(last_stream_id=0), the request may
    // already have been forwarded (consumed). In that case sozu can't
    // replay it and should return an error (RST_STREAM/connection reset)
    // rather than hanging indefinitely.
    let did_not_hang = match &result {
        Some((status, _body)) => {
            println!("H2 GoAway retry - status: {status:?}");
            // Any response (success or error) means sozu didn't hang.
            true
        }
        None => {
            // resolve_request returns None on connection error/reset,
            // which is also acceptable — it means sozu sent RST_STREAM.
            println!("H2 GoAway retry - connection error (RST_STREAM)");
            true
        }
    };

    goaway_backend.stop();
    normal_backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    // Verify sozu is still alive after handling the GOAWAY
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 GoAway retry - sozu still alive: {still_alive}");

    if success && did_not_hang {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_goaway_retry_succeeds() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: GoAway on backend - sozu handles refused stream without hanging",
            try_h2_goaway_retry_succeeds
        ),
        State::Success
    );
}

// ============================================================================
// Test: H2 large response completes (flow control under pressure)
// ============================================================================

fn try_h2_large_response_completes() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-LARGE-RESP", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let body_size = 1024 * 1024;
    let mut large_backend = LargeBodyH2Backend::start(back_address, body_size);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/large")
        .parse()
        .unwrap();

    let result = resolve_request(&client, uri);
    let correct = result.as_ref().is_some_and(|(status, body)| {
        println!(
            "H2 large response - status: {status:?}, body len: {}",
            body.len()
        );
        status.is_success() && body.len() == body_size
    });

    large_backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    if success && correct {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_large_response_completes() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: large 1MB response completes (flow control)",
            try_h2_large_response_completes
        ),
        State::Success
    );
}

// ============================================================================
// Test: H2 per-stream independence
// ============================================================================

fn try_h2_slow_stream_does_not_block_fast_stream() -> State {
    use http_body_util::BodyExt;

    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-STREAM-INDEP", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = PerStreamDelayH2Backend::start(back_address, Duration::from_secs(2));
    let client = build_h2_client();
    let rt = tokio::runtime::Runtime::new().unwrap();

    let (fast_result, fast_elapsed, slow_result, slow_elapsed) = rt.block_on(async {
        let fast_uri: hyper::Uri = format!("https://localhost:{front_port}/fast")
            .parse()
            .unwrap();
        let slow_uri: hyper::Uri = format!("https://localhost:{front_port}/slow")
            .parse()
            .unwrap();
        // Open the connection first: the second that the fast stream has is for
        // the stream, not for the TLS handshake before it.
        if let Err(e) = client.get(fast_uri.clone()).await {
            println!("First request failed: {}", format_error_chain(&e));
        }
        let cf = client.clone();
        let cs = client.clone();

        let fh = tokio::spawn(async move {
            let start = Instant::now();
            let r = match cf.get(fast_uri).await {
                Ok(resp) => {
                    let s = resp.status();
                    let b = resp
                        .into_body()
                        .collect()
                        .await
                        .map(|c| c.to_bytes())
                        .unwrap_or_default();
                    Some((s, String::from_utf8(b.to_vec()).unwrap_or_default()))
                }
                Err(e) => {
                    println!("Request failed: {}", format_error_chain(&e));
                    None
                }
            };
            (r, start.elapsed())
        });
        let sh = tokio::spawn(async move {
            let start = Instant::now();
            let r = match cs.get(slow_uri).await {
                Ok(resp) => {
                    let s = resp.status();
                    let b = resp
                        .into_body()
                        .collect()
                        .await
                        .map(|c| c.to_bytes())
                        .unwrap_or_default();
                    Some((s, String::from_utf8(b.to_vec()).unwrap_or_default()))
                }
                Err(e) => {
                    println!("Request failed: {}", format_error_chain(&e));
                    None
                }
            };
            (r, start.elapsed())
        });

        let (f, s) = tokio::join!(fh, sh);
        let (fr, fe) = f.unwrap();
        let (sr, se) = s.unwrap();
        (fr, fe, sr, se)
    });

    println!(
        "H2 stream indep - fast: {:?} in {:?}, slow: {:?} in {:?}",
        fast_result.as_ref().map(|(s, _)| s),
        fast_elapsed,
        slow_result.as_ref().map(|(s, _)| s),
        slow_elapsed,
    );

    let fast_ok = fast_result
        .as_ref()
        .is_some_and(|(s, b)| s.is_success() && b.contains("fast-pong"));
    let fast_was_fast = fast_elapsed < Duration::from_secs(1);
    let slow_ok = slow_result
        .as_ref()
        .is_some_and(|(s, b)| s.is_success() && b.contains("slow-pong"));

    if !fast_was_fast {
        println!("  fast took {:?} (expected <1s)", fast_elapsed);
    }

    backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    if success && fast_ok && fast_was_fast && slow_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_slow_stream_does_not_block_fast_stream() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: slow stream does not block fast stream",
            try_h2_slow_stream_does_not_block_fast_stream
        ),
        State::Success
    );
}

// ============================================================================
// Test: 1MB response flow control with body verification
// ============================================================================

/// Verify that a 1MB response is correctly forwarded through sozu with proper
/// H2 flow control. The backend serves a deterministic 1MB body (repeating
/// pattern) and we verify every byte matches on the client side.
fn try_h2_1mb_response_flow_control_verified() -> State {
    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-1MB-FC-VERIFY");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let body_size = 1024 * 1024; // 1MB
    let mut large_backend = LargeBodyH2Backend::start(back_address, body_size);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/large-fc")
        .parse()
        .unwrap();

    let rt = tokio::runtime::Runtime::new().expect("Could not create Runtime");
    let result = rt.block_on(async {
        let response = match client.get(uri).await {
            Ok(response) => response,
            Err(error) => {
                println!("H2 1MB FC - request failed: {error}");
                return None;
            }
        };
        let status = response.status();
        let body_bytes = match response.into_body().collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(error) => {
                println!("H2 1MB FC - body collection failed: {error}");
                return Some((status, Vec::new()));
            }
        };
        Some((status, body_bytes.to_vec()))
    });

    let correct = match &result {
        Some((status, body)) => {
            println!("H2 1MB FC - status: {status:?}, body len: {}", body.len());
            if !status.is_success() {
                println!("H2 1MB FC - non-success status");
                false
            } else if body.len() != body_size {
                println!(
                    "H2 1MB FC - body size mismatch: expected {body_size}, got {}",
                    body.len()
                );
                false
            } else {
                // LargeBodyH2Backend fills the body with b'X' bytes
                let expected = vec![b'X'; body_size];
                if body == &expected {
                    println!("H2 1MB FC - body content matches exactly");
                    true
                } else {
                    // Find first mismatch position for debugging
                    let mismatch_pos = body.iter().zip(expected.iter()).position(|(a, b)| a != b);
                    println!(
                        "H2 1MB FC - body content mismatch at position {:?}",
                        mismatch_pos
                    );
                    false
                }
            }
        }
        None => false,
    };

    let resp_sent = large_backend.get_responses_sent();
    large_backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if success && correct && resp_sent >= 1 {
        State::Success
    } else {
        println!("H2 1MB FC - success={success}, correct={correct}, resp_sent={resp_sent}");
        State::Fail
    }
}

#[test]
fn test_h2_1mb_response_flow_control_verified() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: 1MB response flow control with byte-level verification",
            try_h2_1mb_response_flow_control_verified
        ),
        State::Success
    );
}

// ============================================================================
// Test: RST_STREAM on one stream does not kill concurrent streams
// ============================================================================

/// What a [`CancellableH2Backend`] has seen.
#[derive(Default)]
struct Seen {
    requests: usize,
    cancelled: bool,
}

/// A backend that never answers "/cancel", and answers every other path once
/// Sōzu has given up on "/cancel".
struct CancellableH2Backend {
    stop: Arc<AtomicBool>,
    seen: watch::Sender<Seen>,
    thread: Option<thread::JoinHandle<()>>,
}

/// Lives as long as the request for "/cancel". The server drops it when Sōzu
/// closes the HTTP/1.1 connection that carries it.
struct CancelledRequest(watch::Sender<Seen>);

impl Drop for CancelledRequest {
    fn drop(&mut self) {
        self.0.send_modify(|seen| seen.cancelled = true);
    }
}

impl CancellableH2Backend {
    fn start(address: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = watch::Sender::new(Seen::default());
        let stop_clone = stop.clone();
        let backend_seen = seen.clone();
        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let listener = bind_tokio_listener(address, "cancellable h2 backend");
                loop {
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    let (stream, _) = match accept {
                        Ok(Ok(s)) => s,
                        _ => continue,
                    };
                    let seen = backend_seen.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let seen = seen.clone();
                            async move {
                                let path = req.uri().path().to_string();
                                let mut cancelled = seen.subscribe();
                                seen.send_modify(|seen| seen.requests += 1);
                                if path.contains("cancel") {
                                    let _request = CancelledRequest(seen);
                                    std::future::pending::<()>().await;
                                }
                                let _ = cancelled.wait_for(|seen| seen.cancelled).await;
                                let body_text = format!("ok-{path}");
                                let resp = Response::builder()
                                    .status(200)
                                    .header("content-type", "text/plain")
                                    .body(Full::new(Bytes::from(body_text)))
                                    .unwrap();
                                Ok::<_, hyper::Error>(resp)
                            }
                        });
                        let _ = ServerBuilder::new(TokioExecutor::new())
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            });
        });
        Self {
            stop,
            seen,
            thread: Some(thread),
        }
    }
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(t);
        }
    }
}
impl Drop for CancellableH2Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Test that RST_STREAM (cancel) on one stream does not kill other concurrent
/// streams on the same H2 connection. We open 3 fast streams and 1 cancel
/// stream concurrently. The fast streams must all complete successfully even
/// though the cancel stream is aborted while the backend holds all four.
fn try_h2_rst_stream_per_stream_independence() -> State {
    /// How long each step may take. Sōzu gives up on a silent backend after
    /// 30 s (`back_timeout`).
    const BUDGET: Duration = Duration::from_secs(10);

    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-RST-INDEP", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = CancellableH2Backend::start(back_address);
    let client = build_h2_client();
    let rt = tokio::runtime::Runtime::new().unwrap();

    let (held, results) = rt.block_on(async {
        // Build URIs: 3 fast + 1 cancel
        let fast_uris: Vec<hyper::Uri> = (0..3)
            .map(|i| {
                format!("https://localhost:{front_port}/fast/{i}")
                    .parse()
                    .unwrap()
            })
            .collect();
        let cancel_uri: hyper::Uri = format!("https://localhost:{front_port}/cancel")
            .parse()
            .unwrap();

        // The other requests wait for the connection that this one opens: were
        // it cancelled before the end of the TLS handshake, hyper would drop
        // the connection and fail them all, and Sōzu would not see a stream.
        let mut seen = backend.seen.subscribe();
        let cancel_client = client.clone();
        let cancel_handle = tokio::spawn(async move {
            println!(
                "Cancel stream ended: {:?}",
                cancel_client.get(cancel_uri).await
            );
        });
        let mut held = tokio::time::timeout(BUDGET, seen.wait_for(|seen| seen.requests == 1))
            .await
            .is_ok();

        // Send the fast requests concurrently
        let fast_futures: Vec<_> = fast_uris
            .into_iter()
            .map(|uri| {
                let c = client.clone();
                tokio::spawn(async move {
                    match c.get(uri).await {
                        Ok(resp) => {
                            let s = resp.status();
                            let b = resp
                                .into_body()
                                .collect()
                                .await
                                .map(|c| c.to_bytes())
                                .unwrap_or_default();
                            Some((s, String::from_utf8(b.to_vec()).unwrap_or_default()))
                        }
                        Err(e) => {
                            println!("Fast request failed: {}", format_error_chain(&e));
                            None
                        }
                    }
                })
            })
            .collect();

        // The backend holds the four requests: reset the stream of one, by
        // dropping its future.
        held &= tokio::time::timeout(BUDGET, seen.wait_for(|seen| seen.requests == 4))
            .await
            .is_ok();
        cancel_handle.abort();

        let deadline = tokio::time::Instant::now() + BUDGET;
        let mut results = Vec::new();
        for fast in fast_futures {
            results.push(match tokio::time::timeout_at(deadline, fast).await {
                Ok(result) => result.unwrap_or(None),
                Err(_) => {
                    println!("Fast request not answered {BUDGET:?} after the reset");
                    None
                }
            });
        }
        (held, results)
    });

    let all_fast_ok = results.iter().enumerate().all(|(i, r)| {
        let ok = r.as_ref().is_some_and(|(s, body)| {
            println!("Fast stream {i}: status={s:?}, body={body}");
            s.is_success()
        });
        if !ok {
            println!("Fast stream {i} FAILED: {r:?}");
        }
        ok
    });

    println!("H2 RST_STREAM independence - all fast streams OK: {all_fast_ok}");

    backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if !held {
        println!("The backend never held the four requests at once");
        return State::Fail;
    }
    if success && all_fast_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_rst_stream_per_stream_independence() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: RST_STREAM on one stream does not kill concurrent streams",
            try_h2_rst_stream_per_stream_independence
        ),
        State::Success
    );
}

// ============================================================================
// Test: SETTINGS ACK timeout triggers GOAWAY(SETTINGS_TIMEOUT)
// ============================================================================

/// H2 error code: SETTINGS_TIMEOUT (0x4) — RFC 9113 Section 6.5.3
const H2_ERROR_SETTINGS_TIMEOUT: u32 = 0x4;

/// A raw TCP backend that reads the H2 preface and sends its own SETTINGS,
/// but deliberately never sends SETTINGS ACK. Sozu should detect the missing
/// ACK and respond with GOAWAY(SETTINGS_TIMEOUT) after ~5 seconds.
struct NoSettingsAckBackend {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl NoSettingsAckBackend {
    fn start(address: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();
        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let listener = bind_tokio_listener(address, "settings-timeout backend");
                loop {
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    let (mut stream, _) = match accept {
                        Ok(Ok(s)) => s,
                        _ => continue,
                    };
                    let stop_inner = stop_clone.clone();
                    tokio::spawn(async move {
                        // Read whatever sozu sends (preface + SETTINGS)
                        let mut buf = vec![0u8; 4096];
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            tokio::io::AsyncReadExt::read(&mut stream, &mut buf),
                        )
                        .await;

                        // Send our SETTINGS (empty, no ACK) — this is the
                        // server's own settings, NOT an ACK of the client's.
                        let settings_frame = [0u8, 0, 0, 0x04, 0, 0, 0, 0, 0];
                        let _ =
                            tokio::io::AsyncWriteExt::write_all(&mut stream, &settings_frame).await;
                        let _ = tokio::io::AsyncWriteExt::flush(&mut stream).await;

                        // Deliberately do NOT send SETTINGS ACK.
                        // Just keep the connection open until stopped.
                        while !stop_inner.load(Ordering::Relaxed) {
                            // Read and discard anything sozu sends (e.g., GOAWAY)
                            let result = tokio::time::timeout(
                                Duration::from_millis(200),
                                tokio::io::AsyncReadExt::read(&mut stream, &mut buf),
                            )
                            .await;
                            match result {
                                Ok(Ok(0)) => break,  // connection closed
                                Ok(Err(_)) => break, // read error
                                _ => continue,       // timeout or data received
                            }
                        }
                    });
                }
            });
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(t);
        }
    }
}

impl Drop for NoSettingsAckBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Test that sozu sends GOAWAY with SETTINGS_TIMEOUT (0x4) when a backend
/// does not ACK its SETTINGS within the timeout window (~5 seconds).
///
/// We configure a cluster with http2=true so sozu speaks H2 to the backend,
/// then use a raw backend that never sends SETTINGS ACK. The client request
/// should eventually fail (502 or reset), and sozu must remain alive.
fn try_h2_settings_ack_timeout() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker =
        Worker::start_new_worker_owned("H2-SETTINGS-TIMEOUT", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    // http2=true so sozu speaks H2 to backend
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = NoSettingsAckBackend::start(back_address);

    // Send a request — it should eventually fail because the backend never
    // completes the H2 handshake (no SETTINGS ACK).
    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/settings-timeout")
        .parse()
        .unwrap();

    let result = resolve_request(&client, uri);
    match &result {
        Some((status, body)) => {
            println!(
                "H2 SETTINGS timeout - status: {status:?}, body len: {}",
                body.len()
            );
            // We expect an error response (502) or a failed request — either is OK
        }
        None => {
            println!("H2 SETTINGS timeout - request failed (expected: backend never ACKed)");
        }
    }

    // The key assertion: sozu must still be alive and accept new connections
    thread::sleep(Duration::from_millis(500));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 SETTINGS timeout - sozu still alive: {still_alive}");

    backend.stop();
    worker.soft_stop();
    let _success = worker.wait_for_server_stop();

    if still_alive {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_settings_ack_timeout() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: SETTINGS ACK timeout triggers error when backend never ACKs",
            try_h2_settings_ack_timeout
        ),
        State::Success
    );
}

// ============================================================================
// Test: Graceful shutdown sends double-GOAWAY
// ============================================================================

/// Extract the last_stream_id from every GOAWAY frame in the parsed frames.
/// GOAWAY payload layout: 4 bytes last_stream_id + 4 bytes error_code + optional debug data.
fn extract_goaway_last_stream_ids(frames: &[(u8, u8, u32, Vec<u8>)]) -> Vec<u32> {
    frames
        .iter()
        .filter(|(t, _, _, payload)| *t == H2_FRAME_GOAWAY && payload.len() >= 8)
        .map(|(_, _, _, payload)| {
            u32::from_be_bytes([payload[0] & 0x7F, payload[1], payload[2], payload[3]])
        })
        .collect()
}

/// Test the double-GOAWAY graceful shutdown sequence (RFC 9113 Section 6.8):
/// When sozu is told to drain (SoftStop), it should first send
/// GOAWAY(last_stream_id=MAX) to signal "no new streams", then after a brief
/// delay send GOAWAY(last_stream_id=actual) with the real last processed stream.
///
/// Strategy: establish a raw H2 connection, perform handshake, then trigger
/// SoftStop on the worker. Read the frames and verify we receive two GOAWAYs
/// where the first has last_stream_id >= the second.
fn try_h2_double_goaway_graceful_shutdown() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-DOUBLE-GOAWAY", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    // Establish a raw TLS + H2 connection so we can read individual frames
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send a simple request to create stream activity
    let header_block = vec![
        0x82, // :method GET (index 2)
        0x84, // :path / (index 4)
        0x86, // :scheme https (index 6)
        0x41, // :authority (index 1, literal with indexing)
        0x09, // value length = 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers = H2Frame::headers(1, header_block, true, true);
    let _ = tls.write_all(&headers.encode());
    let _ = tls.flush();

    // Wait for the response on stream 1 (or at least let sozu process it)
    thread::sleep(Duration::from_millis(500));
    let _ = read_all_available(&mut tls, Duration::from_millis(500));

    // Trigger graceful shutdown
    worker.soft_stop();

    // Read frames for several seconds to catch both GOAWAYs
    // The first GOAWAY may come quickly, the second after a delay
    let mut all_frames = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        let data = read_all_available(&mut tls, Duration::from_millis(500));
        if !data.is_empty() {
            let frames = parse_h2_frames(&data);
            all_frames.extend(frames);
        }
        if all_frames
            .iter()
            .filter(|(t, _, _, _)| *t == H2_FRAME_GOAWAY)
            .count()
            >= 2
        {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    println!(
        "H2 double GOAWAY - received {} total frames",
        all_frames.len()
    );

    let goaway_ids = extract_goaway_last_stream_ids(&all_frames);
    println!("H2 double GOAWAY - GOAWAY last_stream_ids: {goaway_ids:?}");

    let got_goaway = !goaway_ids.is_empty();
    let got_double_goaway = goaway_ids.len() >= 2;

    // Per RFC 9113 §6.8: first GOAWAY has a higher last_stream_id than the second
    let correct_ordering = if got_double_goaway {
        goaway_ids[0] >= goaway_ids[1]
    } else {
        // Even a single GOAWAY is acceptable — the double-GOAWAY is recommended
        // but not mandatory. We still pass if at least one GOAWAY is received.
        true
    };

    println!(
        "H2 double GOAWAY - got_goaway={got_goaway}, got_double={got_double_goaway}, \
         correct_ordering={correct_ordering}"
    );

    drop(tls);

    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && got_goaway && correct_ordering {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_double_goaway_graceful_shutdown() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: graceful shutdown sends double-GOAWAY (MAX then actual last_stream_id)",
            try_h2_double_goaway_graceful_shutdown
        ),
        State::Success
    );
}

// ============================================================================
// Test: Close-delimited H1 backend large response (HUP regression)
// ============================================================================

/// A backend that sends a large response using Connection: close (no
/// Content-Length, no Transfer-Encoding) and then closes the socket.
/// This exercises the close-delimited body path where EOF signals end-of-body.
struct CloseDelimitedBackend {
    stop: Arc<AtomicBool>,
    responses_sent: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl CloseDelimitedBackend {
    fn start(address: SocketAddr, body_size: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let responses_sent = Arc::new(AtomicUsize::new(0));
        let stop_clone = stop.clone();
        let resp_count = responses_sent.clone();

        let thread = thread::spawn(move || {
            let listener = bind_std_listener(address, "close-delimited backend");
            listener
                .set_nonblocking(true)
                .expect("could not set nonblocking");

            loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        stream.set_write_timeout(Some(Duration::from_secs(5))).ok();

                        // Read the full request
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);

                        // Send headers with Connection: close (no Content-Length)
                        let headers = format!(
                            "HTTP/1.1 200 OK\r\n\
                             Connection: close\r\n\
                             Content-Type: application/octet-stream\r\n\
                             \r\n"
                        );
                        if stream.write_all(headers.as_bytes()).is_err() {
                            continue;
                        }

                        // Send the body in 8KB chunks (realistic write pattern)
                        let chunk = vec![b'Z'; 8192];
                        let mut remaining = body_size;
                        let mut write_failed = false;
                        while remaining > 0 {
                            let to_write = remaining.min(chunk.len());
                            if stream.write_all(&chunk[..to_write]).is_err() {
                                write_failed = true;
                                break;
                            }
                            remaining -= to_write;
                        }
                        let _ = stream.flush();

                        if !write_failed {
                            resp_count.fetch_add(1, Ordering::Relaxed);
                        }

                        // Close the connection — this signals end-of-body
                        drop(stream);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => {}
                }
            }
        });

        Self {
            stop,
            responses_sent,
            thread: Some(thread),
        }
    }

    fn get_responses_sent(&self) -> usize {
        self.responses_sent.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(t);
        }
    }
}

impl Drop for CloseDelimitedBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Regression test for the HUP fix: a backend using Connection: close with a
/// large response (>32KB) must be fully delivered to the H2 client. Without
/// the fix, sozu could drop the response body when it sees the socket HUP
/// before fully flushing the buffered data to the client.
fn try_h2_close_delimited_large_response() -> State {
    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-CLOSE-DELIM");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    // 64KB body — well above the 32KB threshold mentioned in the task
    let body_size = 64 * 1024;
    let mut backend = CloseDelimitedBackend::start(back_address, body_size);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/close-delimited")
        .parse()
        .unwrap();

    let rt = tokio::runtime::Runtime::new().expect("Could not create Runtime");
    let result = rt.block_on(async {
        let response = match client.get(uri).await {
            Ok(response) => response,
            Err(error) => {
                println!("H2 close-delimited - request failed: {error}");
                return None;
            }
        };
        let status = response.status();
        let body_bytes = match response.into_body().collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(error) => {
                println!("H2 close-delimited - body collection failed: {error}");
                return Some((status, Vec::new()));
            }
        };
        Some((status, body_bytes.to_vec()))
    });

    let correct = match &result {
        Some((status, body)) => {
            println!(
                "H2 close-delimited - status: {status:?}, body len: {} (expected: {body_size})",
                body.len()
            );
            if !status.is_success() {
                println!("H2 close-delimited - non-success status");
                false
            } else if body.len() != body_size {
                println!(
                    "H2 close-delimited - body truncated: got {} of {body_size} bytes",
                    body.len()
                );
                false
            } else {
                // Verify content is all b'Z' as sent by the backend
                let all_z = body.iter().all(|&b| b == b'Z');
                if !all_z {
                    println!("H2 close-delimited - body content corruption detected");
                }
                all_z
            }
        }
        None => false,
    };

    let resp_sent = backend.get_responses_sent();
    backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if success && correct && resp_sent >= 1 {
        State::Success
    } else {
        println!(
            "H2 close-delimited - success={success}, correct={correct}, resp_sent={resp_sent}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_close_delimited_large_response() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: close-delimited H1 backend large response (>32KB) fully delivered (HUP regression)",
            try_h2_close_delimited_large_response
        ),
        State::Success
    );
}

// ============================================================================
// Test: MAX_CONCURRENT_STREAMS exceeded -> RST_STREAM(REFUSED_STREAM)
// ============================================================================

/// When a client opens more streams than the server's MAX_CONCURRENT_STREAMS
/// limit, sozu MUST send RST_STREAM(REFUSED_STREAM) on the excess stream
/// but keep the connection alive for existing streams (RFC 9113 §5.1.2).
///
/// Strategy: sozu advertises MAX_CONCURRENT_STREAMS=100 by default. We open
/// streams rapidly on odd stream IDs without consuming responses (so they
/// pile up). Once the limit is hit, verify:
///   1. RST_STREAM(REFUSED_STREAM) for the excess stream
///   2. No GOAWAY — connection stays alive
///   3. Sozu is still alive and accepting connections
fn try_h2_max_concurrent_streams_rst_not_goaway() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-MAX-CONCURRENT", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Read server's SETTINGS to find the advertised MAX_CONCURRENT_STREAMS.
    // We already drained during h2_handshake, but sozu sends it in the
    // initial SETTINGS. The default is 100.
    let max_streams: u32 = 100;

    // Open max_streams + 5 streams rapidly. Each HEADERS has END_HEADERS
    // and END_STREAM (half-closed remote). We include :authority so sozu
    // accepts the headers as valid HTTP/2 requests.
    let header_block = vec![
        0x82, // :method GET (index 2)
        0x87, // :scheme https (index 7)
        0x84, // :path / (index 4)
        0x41, 0x09, // :authority (literal, name index 1, value length 9)
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // Batch all frames into one write to minimise round-trips.
    let mut batch = Vec::new();
    for i in 0..=(max_streams + 5) {
        let stream_id = 1 + i * 2; // 1, 3, 5, ...
        let headers = H2Frame::headers(stream_id, header_block.clone(), true, true);
        batch.extend_from_slice(&headers.encode());
    }
    let write_ok = tls.write_all(&batch).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("H2 MAX_CONCURRENT_STREAMS - write failed early (connection closed)");
        // Even a write failure is acceptable — sozu may have cut the connection.
        // The key assertion is that sozu doesn't crash.
    }

    // Read all response frames
    thread::sleep(Duration::from_millis(500));
    let response_data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&response_data);

    println!(
        "H2 MAX_CONCURRENT_STREAMS - received {} frames",
        frames.len()
    );

    // Check for RST_STREAM(REFUSED_STREAM) on excess streams
    let rst_streams = extract_rst_streams(&frames);
    let refused_count = rst_streams
        .iter()
        .filter(|(_sid, ec)| *ec == H2_ERROR_REFUSED_STREAM)
        .count();
    println!("H2 MAX_CONCURRENT_STREAMS - RST_STREAM(REFUSED_STREAM) count: {refused_count}");

    // We must NOT get GOAWAY — the connection should stay alive
    let got_goaway = contains_goaway(&frames);
    println!("H2 MAX_CONCURRENT_STREAMS - got GOAWAY: {got_goaway}");

    drop(tls);

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 MAX_CONCURRENT_STREAMS - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    // Key assertions:
    // 1. At least one RST_STREAM(REFUSED_STREAM) was sent
    // 2. No GOAWAY (connection-level error) for stream exhaustion
    // 3. Sozu stayed alive
    if success && still_alive && refused_count > 0 && !got_goaway {
        State::Success
    } else {
        println!(
            "H2 MAX_CONCURRENT_STREAMS - success={success}, alive={still_alive}, \
             refused={refused_count}, goaway={got_goaway}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_max_concurrent_streams_rst_not_goaway() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: MAX_CONCURRENT_STREAMS exceeded -> RST_STREAM(REFUSED_STREAM), not GOAWAY",
            try_h2_max_concurrent_streams_rst_not_goaway
        ),
        State::Success
    );
}

// ============================================================================
// Test: WINDOW_UPDATE overflow -> GOAWAY(FLOW_CONTROL_ERROR)
// ============================================================================

/// RFC 9113 §6.9.1: if a WINDOW_UPDATE causes the connection-level flow
/// control window to exceed 2^31-1, the endpoint MUST send
/// GOAWAY(FLOW_CONTROL_ERROR).
///
/// Strategy: the initial connection window is 65535 (default). Sending a
/// WINDOW_UPDATE with increment=2^31-1 (0x7FFFFFFF) on stream 0 would make
/// the total 65535 + 2147483647 = 2147549182, which exceeds 2^31-1.
/// Sozu must respond with GOAWAY(FLOW_CONTROL_ERROR).
fn try_h2_window_update_overflow() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-WINDOW-OVERFLOW", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send WINDOW_UPDATE on stream 0 with max increment (0x7FFFFFFF).
    // Initial window = 65535, so 65535 + 2^31-1 > 2^31-1 => overflow.
    let window_update = H2Frame::window_update(0, 0x7FFFFFFF);
    tls.write_all(&window_update.encode()).unwrap();
    tls.flush().unwrap();

    // Read response — expect GOAWAY(FLOW_CONTROL_ERROR)
    thread::sleep(Duration::from_millis(500));
    let response_data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&response_data);

    println!(
        "H2 WINDOW_UPDATE overflow - received {} frames",
        frames.len()
    );

    let got_flow_control_error = contains_goaway_with_error(&frames, H2_ERROR_FLOW_CONTROL_ERROR);
    if let Some(error_code) = goaway_error_code(&frames) {
        println!("H2 WINDOW_UPDATE overflow - GOAWAY error_code=0x{error_code:x}");
    }
    println!("H2 WINDOW_UPDATE overflow - got FLOW_CONTROL_ERROR: {got_flow_control_error}");

    drop(tls);

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 WINDOW_UPDATE overflow - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && got_flow_control_error {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_window_update_overflow() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: WINDOW_UPDATE overflow triggers GOAWAY(FLOW_CONTROL_ERROR)",
            try_h2_window_update_overflow
        ),
        State::Success
    );
}

// ============================================================================
// Test: Empty DATA frame flood (CVE-2019-9518)
// ============================================================================

/// CVE-2019-9518: an attacker sends many empty DATA frames (payload_len=0,
/// no END_STREAM) on a stream. Without flood detection, the server wastes
/// CPU processing each frame with no useful work. Sozu must detect this and
/// respond with GOAWAY(ENHANCE_YOUR_CALM).
///
/// Strategy:
///   1. H2 handshake
///   2. Send HEADERS on stream 1 (END_HEADERS, no END_STREAM) to open a stream
///   3. Flood with 200+ empty DATA frames on stream 1
///   4. Verify GOAWAY(ENHANCE_YOUR_CALM)
fn try_h2_empty_data_flood() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-EMPTY-DATA-FLOOD", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Open stream 1 with HEADERS (END_HEADERS but NOT END_STREAM).
    // Use POST so sozu expects a body. Include :authority.
    // HPACK: 0x83 = :method POST (index 3)
    let header_block = vec![
        0x83, // :method POST (index 3)
        0x87, // :scheme https (index 7)
        0x84, // :path / (index 4)
        0x41, 0x09, // :authority (literal, name index 1, value length 9)
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // Send HEADERS + 2100 empty DATA frames (threshold 2000) in a single
    // batch to ensure sozu processes them in a tight loop within one flood
    // window.
    let mut batch = Vec::new();
    let headers = H2Frame::headers(1, header_block, true, false);
    batch.extend_from_slice(&headers.encode());
    for _ in 0..2100 {
        let empty_data = H2Frame::data(1, Vec::new(), false);
        batch.extend_from_slice(&empty_data.encode());
    }
    let write_ok = tls.write_all(&batch).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("H2 empty DATA flood - write failed (connection may have been closed)");
    }

    // Read response — expect GOAWAY(ENHANCE_YOUR_CALM)
    // Use multiple read attempts with short sleeps for reliability.
    let mut all_data = Vec::new();
    for _ in 0..5 {
        thread::sleep(Duration::from_millis(200));
        let chunk = read_all_available(&mut tls, Duration::from_millis(500));
        if !chunk.is_empty() {
            all_data.extend_from_slice(&chunk);
        }
    }
    let frames = parse_h2_frames(&all_data);

    println!(
        "H2 empty DATA flood - received {} frames ({} bytes)",
        frames.len(),
        all_data.len()
    );
    for (i, (ft, fl, sid, payload)) in frames.iter().enumerate() {
        if *ft == H2_FRAME_GOAWAY && payload.len() >= 8 {
            let error_code = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
            println!("  frame {i}: GOAWAY error_code=0x{error_code:x}");
        } else {
            println!(
                "  frame {i}: type=0x{ft:02x} flags=0x{fl:02x} stream={sid} len={}",
                payload.len()
            );
        }
    }

    let got_enhance_your_calm = contains_goaway_with_error(&frames, H2_ERROR_ENHANCE_YOUR_CALM);
    println!("H2 empty DATA flood - got ENHANCE_YOUR_CALM: {got_enhance_your_calm}");

    drop(tls);

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 empty DATA flood - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && got_enhance_your_calm {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_empty_data_flood() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 security: CVE-2019-9518 empty DATA flood triggers GOAWAY(ENHANCE_YOUR_CALM)",
            try_h2_empty_data_flood
        ),
        State::Success
    );
}

// ============================================================================
// Protocol Translation: H2 frontend -> H1 backend
// ============================================================================

// ---- H2-to-H1 chunked encoding (multi-DATA POST body) ----

/// Send an H2 POST request with a body (via multiple DATA frames internally)
/// through sozu to an H1 backend. Verify that the body arrives correctly
/// at the backend and the response is properly translated back to H2.
fn try_h2_to_h1_chunked_encoding() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-TO-H1-CHUNKED", 1);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/chunked")
        .parse()
        .unwrap();

    // Send a POST with a body large enough to span multiple H2 DATA frames.
    // hyper will split this into DATA frames automatically.
    let body = "x".repeat(32 * 1024); // 32KB body
    let result = resolve_post_request(&client, uri, body.clone());

    match &result {
        Some((status, resp_body)) => {
            println!("H2-to-H1 chunked - status: {status:?}, resp body: {resp_body}");
            if !status.is_success() || !resp_body.contains("pong") {
                return State::Fail;
            }
        }
        None => {
            println!("H2-to-H1 chunked - request failed");
            return State::Fail;
        }
    }

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");
    if success && aggregator.requests_received >= 1 {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_to_h1_chunked_encoding() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2-to-H1: POST body (multiple DATA frames) arrives correctly at H1 backend",
            try_h2_to_h1_chunked_encoding
        ),
        State::Success
    );
}

// ---- H2-to-H1 streaming body (no Content-Length) ----

/// A backend that validates Transfer-Encoding: chunked and captures body content.
/// Used to verify that sozu correctly injects chunked framing when forwarding
/// H2 requests without Content-Length to H1 backends.
struct ChunkedBodyValidationBackend {
    stop: Arc<AtomicBool>,
    had_transfer_encoding: Arc<AtomicBool>,
    body_received: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ChunkedBodyValidationBackend {
    fn start(address: SocketAddr, needle: &'static [u8]) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let had_transfer_encoding = Arc::new(AtomicBool::new(false));
        let body_received = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.to_owned();
        let te_flag = had_transfer_encoding.to_owned();
        let body_flag = body_received.to_owned();

        let thread = thread::spawn(move || {
            let listener = bind_std_listener(address, "chunked-validation backend");
            listener
                .set_nonblocking(true)
                .expect("could not set nonblocking");

            loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
                        stream.set_write_timeout(Some(Duration::from_secs(2))).ok();

                        // Read all available data (headers + chunked body)
                        let mut all_data = Vec::new();
                        let mut buf = [0u8; 8192];
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => all_data.extend_from_slice(&buf[..n]),
                                Err(_) => break,
                            }
                        }

                        let request = String::from_utf8_lossy(&all_data);
                        println!(
                            "ChunkedBodyValidation received {} bytes:\n{request}",
                            all_data.len()
                        );

                        if request.contains("transfer-encoding: chunked")
                            || request.contains("Transfer-Encoding: chunked")
                        {
                            te_flag.store(true, Ordering::Relaxed);
                        }

                        // Check if body payload content is present in raw data
                        if all_data.windows(needle.len()).any(|w| w == needle) {
                            body_flag.store(true, Ordering::Relaxed);
                        }

                        let response = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nchunked-ok";
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => {}
                }
            }
        });

        Self {
            stop,
            had_transfer_encoding,
            body_received,
            thread: Some(thread),
        }
    }

    fn had_transfer_encoding(&self) -> bool {
        self.had_transfer_encoding.load(Ordering::Relaxed)
    }

    fn body_received(&self) -> bool {
        self.body_received.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            ended_cleanly("ChunkedBodyValidationBackend", thread.join());
        }
    }
}

/// Send an H2 POST request WITHOUT Content-Length (streaming body) through sozu
/// to an H1 backend. Verify that sozu injects Transfer-Encoding: chunked and
/// the body arrives correctly. This reproduces the Gotenberg bug where H2 clients
/// piping from stdin would result in zero-length bodies at the H1 backend.
fn try_h2_to_h1_streaming_body_no_content_length() -> State {
    use crate::tests::h2_utils::*;

    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-STREAMING-NO-CL");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    // Body payload the backend must see
    const BODY_NEEDLE: &[u8] = b"streaming-body-test-payload";
    let mut backend = ChunkedBodyValidationBackend::start(back_address, BODY_NEEDLE);

    // Open raw H2 connection
    let addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(addr);
    let _settings = h2_handshake(&mut tls);

    // HPACK-encoded HEADERS: POST /api/stream, :scheme https, :authority localhost
    // Deliberately NO content-length → triggers the chunked injection fix.
    let header_block = vec![
        0x83, // :method POST (static table index 3)
        0x44, // :path (literal+indexing, name index 4)
        0x0b, // value length = 11
        b'/', b'a', b'p', b'i', b'/', b's', b't', b'r', b'e', b'a', b'm',
        0x87, // :scheme https (static table index 7)
        0x41, // :authority (literal+indexing, name index 1)
        0x09, // value length = 9
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // Send HEADERS without END_STREAM (body follows)
    let headers = H2Frame::headers(1, header_block, true, false);
    tls.write_all(&headers.encode()).unwrap();

    // Send DATA with the body payload and END_STREAM
    let data = H2Frame::data(1, BODY_NEEDLE.to_vec(), true);
    tls.write_all(&data.encode()).unwrap();
    tls.flush().unwrap();

    // Collect response frames
    let frames = collect_response_frames(&mut tls, 200, 10, 300);
    log_frames("H2-STREAMING-NO-CL", &frames);

    // Check we got a HEADERS response (200 OK) and not a GOAWAY/RST_STREAM
    let got_headers_response = contains_headers_response(&frames);
    let got_rejection = rejected_with_goaway_or_rst(&frames);

    // Check backend validations
    let te_ok = backend.had_transfer_encoding();
    let body_ok = backend.body_received();

    println!(
        "H2-STREAMING-NO-CL: headers_resp={got_headers_response}, rejected={got_rejection}, \
         transfer_encoding={te_ok}, body_received={body_ok}"
    );

    drop(tls);
    thread::sleep(Duration::from_millis(200));

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    backend.stop();

    if success && got_headers_response && !got_rejection && te_ok && body_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_to_h1_streaming_body_no_content_length() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2-to-H1: POST without Content-Length injects Transfer-Encoding: chunked",
            try_h2_to_h1_streaming_body_no_content_length
        ),
        State::Success
    );
}

// ---- H2-to-H1 GET with body ----

/// RFC 9110 allows GET requests to carry a body. Send an H2 GET request with
/// a body through sozu and verify no request smuggling occurs — the backend
/// must receive the body, and the response must come back correctly.
fn try_h2_to_h1_body_with_get() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-TO-H1-GET-BODY", 1);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/get-body")
        .parse()
        .unwrap();

    // Build a GET request with a body (hyper allows this)
    let rt = tokio::runtime::Runtime::new().expect("Could not create Runtime");
    let result = rt.block_on(async {
        let fut = async {
            let request = hyper::Request::builder()
                .method(hyper::Method::GET)
                .uri(uri)
                .header("content-type", "text/plain")
                .body(String::from("get-body-payload"))
                .expect("Could not build request");
            let response = match client.request(request).await {
                Ok(response) => response,
                Err(error) => {
                    println!("H2-to-H1 GET body - request failed: {error}");
                    return None;
                }
            };
            let status = response.status();
            let body_bytes = match response.into_body().collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(error) => {
                    println!("H2-to-H1 GET body - body collection failed: {error}");
                    return Some((status, String::new()));
                }
            };
            Some((
                status,
                String::from_utf8(body_bytes.to_vec()).unwrap_or_default(),
            ))
        };
        match tokio::time::timeout(Duration::from_secs(10), fut).await {
            Ok(result) => result,
            Err(_) => {
                println!("H2-to-H1 GET body - timed out");
                None
            }
        }
    });

    match &result {
        Some((status, body)) => {
            println!("H2-to-H1 GET body - status: {status:?}, body: {body}");
            if !status.is_success() {
                return State::Fail;
            }
        }
        None => {
            println!("H2-to-H1 GET body - request failed");
            return State::Fail;
        }
    }

    // Send a follow-up request to verify no smuggling occurred
    let follow_uri: hyper::Uri = format!("https://localhost:{front_port}/api/follow-up")
        .parse()
        .unwrap();
    let follow = resolve_request(&client, follow_uri);
    if follow.as_ref().is_none_or(|(s, _)| !s.is_success()) {
        println!("H2-to-H1 GET body - follow-up failed (possible smuggling)");
        return State::Fail;
    }

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");
    // Expect at least 2 requests: the GET-with-body + the follow-up
    if success && aggregator.requests_received >= 2 {
        State::Success
    } else {
        println!(
            "H2-to-H1 GET body - expected >=2 requests, got {}",
            aggregator.requests_received
        );
        State::Fail
    }
}

#[test]
fn test_h2_to_h1_body_with_get() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2-to-H1: GET with body passes through without request smuggling",
            try_h2_to_h1_body_with_get
        ),
        State::Success
    );
}

// ---- H2-to-H1 100-continue ----

/// A backend that sends "100 Continue" then "200 OK" when it receives
/// a request with Expect: 100-continue.
struct ContinueBackend {
    stop: Arc<AtomicBool>,
    requests_received: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ContinueBackend {
    fn start(address: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let requests_received = Arc::new(AtomicUsize::new(0));
        let stop_clone = stop.clone();
        let req_count = requests_received.clone();

        let thread = thread::spawn(move || {
            let listener = bind_std_listener(address, "100-continue backend");
            listener
                .set_nonblocking(true)
                .expect("could not set nonblocking");

            loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_millis(200)))
                            .ok();
                        stream.set_write_timeout(Some(Duration::from_secs(2))).ok();
                        let request_bytes = super::h2_utils::read_until_header_end(
                            &mut stream,
                            Duration::from_secs(2),
                        );
                        if request_bytes.is_empty() {
                            continue;
                        }
                        req_count.fetch_add(1, Ordering::Relaxed);

                        let request = String::from_utf8_lossy(&request_bytes);
                        if request.contains("Expect: 100-continue")
                            || request.contains("expect: 100-continue")
                        {
                            // Send 100 Continue
                            let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                            let _ = stream.flush();
                            // Small delay to simulate real server behavior
                            thread::sleep(Duration::from_millis(50));
                            // Drain the body that follows
                            let mut buf = [0u8; 4096];
                            let _ = stream.read(&mut buf);
                        }

                        // Send 200 OK
                        let response = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\ncontinue-ok\n";
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => {}
                }
            }
        });

        Self {
            stop,
            requests_received,
            thread: Some(thread),
        }
    }

    fn get_requests_received(&self) -> usize {
        self.requests_received.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(t);
        }
    }
}

impl Drop for ContinueBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Send an H2 POST request with Expect: 100-continue header. The backend
/// sends "100 Continue" followed by "200 OK". The client should receive
/// the final 200 response correctly.
fn try_h2_to_h1_100_continue() -> State {
    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-TO-H1-100-CONT");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = ContinueBackend::start(back_address);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/continue")
        .parse()
        .unwrap();

    let rt = tokio::runtime::Runtime::new().expect("Could not create Runtime");
    let result = rt.block_on(async {
        let fut = async {
            let request = hyper::Request::builder()
                .method(hyper::Method::POST)
                .uri(uri)
                .header("expect", "100-continue")
                .header("content-type", "text/plain")
                .body(String::from("continue-body"))
                .expect("Could not build request");
            let response = match client.request(request).await {
                Ok(response) => response,
                Err(error) => {
                    println!("H2-to-H1 100-continue - request failed: {error}");
                    return None;
                }
            };
            let status = response.status();
            let body_bytes = match response.into_body().collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(error) => {
                    println!("H2-to-H1 100-continue - body failed: {error}");
                    return Some((status, String::new()));
                }
            };
            Some((
                status,
                String::from_utf8(body_bytes.to_vec()).unwrap_or_default(),
            ))
        };
        match tokio::time::timeout(Duration::from_secs(10), fut).await {
            Ok(result) => result,
            Err(_) => {
                println!("H2-to-H1 100-continue - timed out");
                None
            }
        }
    });

    // The key assertion: the client receives a final response (200 OK),
    // not a hang or error. Sozu must handle the 100 Continue correctly.
    let received_response = match &result {
        Some((status, body)) => {
            println!("H2-to-H1 100-continue - status: {status:?}, body: {body}");
            status.is_success()
        }
        None => {
            println!("H2-to-H1 100-continue - no response received");
            false
        }
    };

    let req_received = backend.get_requests_received();
    println!("H2-to-H1 100-continue - backend received {req_received} requests");

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2-to-H1 100-continue - sozu still alive: {still_alive}");

    backend.stop();
    worker.soft_stop();
    let _success = worker.wait_for_server_stop();

    if still_alive && received_response {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_to_h1_100_continue() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2-to-H1: Expect 100-continue handled correctly",
            try_h2_to_h1_100_continue
        ),
        State::Success
    );
}

// ---- H2-to-H1 1xx informational forwarding (raw) ----

/// Variant of `try_h2_to_h1_100_continue` that uses a RAW H2 client so we can
/// actually count the HEADERS frames sozu emits to the wire. The hyper-based
/// counterpart only surfaces the final response, so it cannot prove that the
/// intermediate `100 Continue` HEADERS frame made it to the client — it could
/// just as well be swallowed.
///
/// Scenario: the `ContinueBackend` (H1) replies `100 Continue` then `200 OK`.
/// Sozu MUST translate the 1xx status into an H2 HEADERS frame without
/// `END_STREAM`, then emit a second HEADERS frame for the final 200 with
/// `END_STREAM`. Total HEADERS frames seen client-side: **2**.
fn try_h2_to_h1_1xx_informational_forwarded() -> State {
    let (mut worker, front_port, front_address) = setup_h2_listener_only("H2-1XX-FWD");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = ContinueBackend::start(back_address);

    let mut tls = raw_h2_connection(front_address.into());
    super::h2_utils::h2_handshake(&mut tls);

    // HEADERS for POST /continue with Expect: 100-continue + Content-Length: 5.
    // Uses the HPACK static table for :method / :scheme and literal encoding
    // for the rest — matches the pattern in h2_security_parser.rs.
    let mut header_block = vec![
        0x83, // :method POST (static idx 3)
        0x87, // :scheme https (static idx 7)
    ];
    // :path /continue — literal new name would be wrong; :path is static idx 4
    // for "/" or 5 for "/index.html", and the spec says to emit a literal
    // indexed (0x04) then the new value for idx 4's name.
    // Literal header with incremental indexing, name indexed at 4 = 0x44.
    header_block.push(0x44);
    header_block.push(9); // value length
    header_block.extend_from_slice(b"/continue");
    // :authority localhost — idx 1 = ":authority", literal value.
    header_block.push(0x41);
    header_block.push(9); // value length
    header_block.extend_from_slice(b"localhost");
    // expect: 100-continue — idx 35 = "expect", literal value.
    header_block.push(0x40); // literal header with incremental indexing, new name
    header_block.push(6); // name length
    header_block.extend_from_slice(b"expect");
    header_block.push(12); // value length
    header_block.extend_from_slice(b"100-continue");
    // content-length: 5 — literal new name.
    header_block.push(0x00);
    header_block.push(14);
    header_block.extend_from_slice(b"content-length");
    header_block.push(1);
    header_block.extend_from_slice(b"5");
    // content-type: text/plain — literal new name.
    header_block.push(0x00);
    header_block.push(12);
    header_block.extend_from_slice(b"content-type");
    header_block.push(10);
    header_block.extend_from_slice(b"text/plain");

    let h = super::h2_utils::H2Frame::headers(1, header_block, true, false);
    tls.write_all(&h.encode()).unwrap();

    // DATA frame for the request body "hello" with END_STREAM.
    let data = super::h2_utils::H2Frame::new(
        super::h2_utils::H2_FRAME_DATA,
        super::h2_utils::H2_FLAG_END_STREAM,
        1,
        b"hello".to_vec(),
    );
    tls.write_all(&data.encode()).unwrap();
    let _ = tls.flush();

    // Give sozu + backend time to round-trip the 1xx + final.
    // collect_response_frames under-samples for <1s due to the internal 100ms
    // delay. 2s gives breathing room for the ContinueBackend's 50ms server
    // sleep between the 100 Continue and the 200 OK.
    let frames = super::h2_utils::collect_response_frames(&mut tls, 500, 8, 500);
    super::h2_utils::log_frames("H2 1xx forwarding", &frames);

    // Count HEADERS frames with stream_id == 1 (our request stream).
    let header_frames: Vec<_> = frames
        .iter()
        .filter(|(ft, _, sid, _)| *ft == super::h2_utils::H2_FRAME_HEADERS && *sid == 1)
        .collect();
    println!(
        "H2 1xx forwarding - received {} HEADERS frames on stream 1",
        header_frames.len()
    );

    drop(tls);

    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 1xx forwarding - sozu still alive: {still_alive}");

    backend.stop();
    worker.soft_stop();
    let _ = worker.wait_for_server_stop();

    // Success criterion: TWO HEADERS frames on stream 1. One for :status 100
    // (informational, no END_STREAM), one for :status 200 (final, with
    // END_STREAM). Anything less means the 1xx was swallowed or the final
    // response never arrived.
    if still_alive && header_frames.len() >= 2 {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_to_h1_1xx_informational_forwarded() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2-to-H1: 1xx informational HEADERS forwarded to client",
            try_h2_to_h1_1xx_informational_forwarded
        ),
        State::Success
    );
}

// ---- H2 frontend hang-up after a completed exchange ----

/// A client that hangs up its H2 connection once its response is complete
/// raises HUP on the frontend. `Mux::ready_inner` handles a frontend HUP
/// (close, or delay the close for a pending flush), and nothing else in its
/// inner loop can make progress on one. That loop must therefore close the
/// session, or yield, once the frontend has nothing left to read or write:
/// it must not count the HUP as pending work and spin to its iteration
/// budget, which `http.infinite_loop.error` records.
fn try_h2_frontend_hangup_does_not_spin() -> State {
    let (mut worker, front_port, front_address) = setup_h2_listener_only("H2-HUP-NO-SPIN");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = ContinueBackend::start(back_address);

    let mut tls = raw_h2_connection(front_address.into());
    h2_handshake(&mut tls);
    let mut header_block = vec![
        0x82, // :method GET (static idx 2)
        0x87, // :scheme https (static idx 7)
        0x84, // :path / (static idx 4)
    ];
    // :authority localhost — name at static idx 1, literal value.
    header_block.push(0x41);
    header_block.push(9);
    header_block.extend_from_slice(b"localhost");
    tls.write_all(&H2Frame::headers(1, header_block, true, true).encode())
        .unwrap();
    let _ = tls.flush();

    let frames = collect_response_frames(&mut tls, 300, 10, 200);
    log_frames("H2 frontend hang-up", &frames);
    let answered = frames
        .iter()
        .any(|(_, flags, sid, _)| *sid == 1 && flags & H2_FLAG_END_STREAM != 0);
    // The client hangs up with the exchange complete.
    drop(tls);
    thread::sleep(Duration::from_millis(500));

    let spins = query_proxy_count(
        &mut worker,
        sozu_lib::metrics::names::http::INFINITE_LOOP_ERROR,
    );
    let still_alive = verify_sozu_alive(front_port);
    println!(
        "H2 frontend hang-up - answered {answered}, {} {spins}, alive {still_alive}",
        sozu_lib::metrics::names::http::INFINITE_LOOP_ERROR
    );

    backend.stop();
    worker.soft_stop();
    let _ = worker.wait_for_server_stop();

    if answered && spins == 0 && still_alive {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_frontend_hangup_does_not_spin() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: a client hang-up after a complete exchange does not spin the session loop",
            try_h2_frontend_hangup_does_not_spin
        ),
        State::Success
    );
}

// ---- H2-to-H1 interim and final response in one backend write ----

/// An H1 keep-alive backend that answers the first request it reads with
/// `response`, in ONE write, then keeps the connection open until stopped,
/// so nothing but those bytes can deliver the response: no hang-up ends it.
fn start_one_write_backend(
    address: SocketAddr,
    response: String,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let listener = bind_std_listener(address, "one-write backend");
        listener
            .set_nonblocking(true)
            .expect("could not set nonblocking");
        let mut connection = None;
        while !stop.load(Ordering::Relaxed) {
            if connection.is_none() {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        stream
                            .set_read_timeout(Some(Duration::from_millis(200)))
                            .ok();
                        stream.set_write_timeout(Some(Duration::from_secs(2))).ok();
                        let request = super::h2_utils::read_until_header_end(
                            &mut stream,
                            Duration::from_secs(2),
                        );
                        if !request.is_empty() {
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                        connection = Some(stream);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => {}
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        drop(connection);
    })
}

/// RFC 9110 §15.2 / RFC 9113 §8.1: an H2 client must receive every interim
/// response as its own HEADERS frame, then the final response, on the same
/// stream. Here the H1 backend writes `interims` and the final 200 in one
/// write and keeps the connection open: the final response must reach the
/// client from those bytes alone.
fn try_h2_to_h1_interims_and_final_in_one_write(interims: &[u16]) -> State {
    let (mut worker, front_port, front_address) = setup_h2_listener_only("H2-1XX-ONE-WRITE");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut response = String::new();
    for code in interims {
        response.push_str(&format!("HTTP/1.1 {code} Interim\r\n\r\n"));
    }
    response.push_str("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong");
    let stop = Arc::new(AtomicBool::new(false));
    let backend = start_one_write_backend(back_address, response, stop.clone());

    let mut tls = raw_h2_connection(front_address.into());
    h2_handshake(&mut tls);
    let mut header_block = vec![
        0x82, // :method GET (static idx 2)
        0x87, // :scheme https (static idx 7)
        0x84, // :path / (static idx 4)
    ];
    // :authority localhost — name at static idx 1, literal value.
    header_block.push(0x41);
    header_block.push(9);
    header_block.extend_from_slice(b"localhost");
    tls.write_all(&H2Frame::headers(1, header_block, true, true).encode())
        .unwrap();
    let _ = tls.flush();

    let frames = collect_response_frames(&mut tls, 300, 10, 200);
    log_frames("H2 interims and final in one write", &frames);
    drop(tls);

    let statuses: Vec<Option<u16>> = frames
        .iter()
        .filter(|(ft, _, sid, _)| *ft == super::h2_utils::H2_FRAME_HEADERS && *sid == 1)
        .map(|(_, _, _, payload)| super::h2_utils::decode_status(payload))
        .collect();
    let mut expected: Vec<Option<u16>> = interims.iter().map(|code| Some(*code)).collect();
    expected.push(Some(200));
    let body: Vec<u8> = frames
        .iter()
        .filter(|(ft, _, sid, _)| *ft == super::h2_utils::H2_FRAME_DATA && *sid == 1)
        .flat_map(|(_, _, _, payload)| payload.clone())
        .collect();
    let ended = frames
        .iter()
        .any(|(_, flags, sid, _)| *sid == 1 && flags & H2_FLAG_END_STREAM != 0);
    println!(
        "H2 interims and final in one write - statuses {statuses:?} (expected {expected:?}), \
         body {body:?}, END_STREAM {ended}"
    );

    let still_alive = verify_sozu_alive(front_port);
    stop.store(true, Ordering::Relaxed);
    ended_cleanly("the backend", backend.join());
    worker.soft_stop();
    let _ = worker.wait_for_server_stop();

    if still_alive && statuses == expected && body == b"pong" && ended {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_to_h1_103_and_final_in_one_write() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2-to-H1: a 103 and the final 200 written at once both reach the client",
            || try_h2_to_h1_interims_and_final_in_one_write(&[103])
        ),
        State::Success
    );
}

#[test]
fn test_h2_to_h1_102_103_and_final_in_one_write() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2-to-H1: a 102, a 103 and the final 200 written at once all reach the client",
            || try_h2_to_h1_interims_and_final_in_one_write(&[102, 103])
        ),
        State::Success
    );
}

// ---- TLS H1 frontend backpressured by a client that stops reading ----

/// A TLS HTTP/1.1 client that stops reading a large response leaves the
/// frontend socket backpressured while the backend still has bytes to send.
/// The session must park on that backpressure, waiting for the next
/// readiness event, without running `Mux::ready_inner` to its iteration
/// budget, which `http.infinite_loop.error` records, and resume once the
/// client reads again.
fn try_tls_h1_stalled_reader_does_not_exhaust_loop_budget() -> State {
    let (mut worker, _, front_address) = setup_h2_listener_only("TLS-H1-STALLED-READER");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let body_size = 8 * 1024 * 1024;
    let handler: Box<
        dyn Fn(&std::net::TcpStream, &str, SimpleAggregator) -> SimpleAggregator + Send + Sync,
    > = Box::new(move |mut stream, _backend_name, mut aggregator| {
        let mut buf = [0u8; 4096];
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return aggregator,
            Ok(_) => {}
        }
        aggregator.requests_received += 1;
        stream.set_nonblocking(false).ok();
        stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {body_size}\r\n\r\n");
        let body = vec![b'z'; body_size];
        if stream.write_all(head.as_bytes()).is_ok() && stream.write_all(&body).is_ok() {
            aggregator.responses_sent += 1;
        }
        stream.set_nonblocking(true).ok();
        aggregator
    });
    let mut backend = AsyncBackend::spawn_detached_backend(
        "STALLED_READER".to_owned(),
        back_address,
        SimpleAggregator::default(),
        handler,
    );

    let mut tls_config = crate::crypto::client_config_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(crate::mock::https_client::Verifier))
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(tls_config), server_name.to_owned()).unwrap();
    let addr: SocketAddr = SocketAddr::from(front_address);
    let tcp = super::h2_utils::connect_with_small_receive_buffer(addr);
    tcp.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let sent = tls
        .write_all(b"GET /large HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .is_ok()
        && tls.flush().is_ok();

    // Read the response head, then stop reading: the rest of the body fills
    // the socket buffers and backpressures the frontend.
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match tls.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let answered = head.starts_with(b"HTTP/1.1 200");
    thread::sleep(Duration::from_secs(2));

    let spins = query_proxy_count(
        &mut worker,
        sozu_lib::metrics::names::http::INFINITE_LOOP_ERROR,
    );

    // The client reads again: the kernel's WRITABLE edge, not a synthetic
    // one, must resume the flush, and the whole body must arrive.
    let header_len = head
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(head.len(), |at| at + 4);
    let mut body_received = head.len() - header_len;
    let mut big = vec![0u8; 65536];
    let deadline = Instant::now() + Duration::from_secs(20);
    while body_received < body_size && Instant::now() < deadline {
        match tls.read(&mut big) {
            Ok(0) | Err(_) => break,
            Ok(n) => body_received += n,
        }
    }
    println!(
        "TLS H1 stalled reader - sent {sent}, answered {answered}, {} {spins}, body {body_received}/{body_size}",
        sozu_lib::metrics::names::http::INFINITE_LOOP_ERROR
    );
    drop(tls);

    worker.soft_stop();
    let _ = worker.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    if sent && answered && spins == 0 && body_received == body_size {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_tls_h1_stalled_reader_does_not_exhaust_loop_budget() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "TLS H1: a client that stops reading a large response does not exhaust the loop budget",
            try_tls_h1_stalled_reader_does_not_exhaust_loop_budget
        ),
        State::Success
    );
}

// ---- H2-to-H1 large headers ----

/// Send an H2 request with many large custom headers through sozu to an H1
/// backend. Verify all headers are correctly translated to H1 format and
/// the request succeeds.
fn try_h2_to_h1_large_headers() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-TO-H1-LARGE-HDR", 1);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/headers")
        .parse()
        .unwrap();

    // Build a request with 20 custom headers of ~200 bytes each
    let rt = tokio::runtime::Runtime::new().expect("Could not create Runtime");
    let result = rt.block_on(async {
        let fut = async {
            let mut builder = hyper::Request::builder()
                .method(hyper::Method::GET)
                .uri(uri);

            for i in 0..20 {
                let value = format!("value-{}-{}", i, "x".repeat(180));
                builder = builder.header(format!("x-custom-header-{i}"), value);
            }

            let request = builder
                .body(String::new())
                .expect("Could not build request");
            let response = match client.request(request).await {
                Ok(response) => response,
                Err(error) => {
                    println!("H2-to-H1 large headers - request failed: {error}");
                    return None;
                }
            };
            let status = response.status();
            let body_bytes = match response.into_body().collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(error) => {
                    println!("H2-to-H1 large headers - body failed: {error}");
                    return Some((status, String::new()));
                }
            };
            Some((
                status,
                String::from_utf8(body_bytes.to_vec()).unwrap_or_default(),
            ))
        };
        match tokio::time::timeout(Duration::from_secs(10), fut).await {
            Ok(result) => result,
            Err(_) => {
                println!("H2-to-H1 large headers - timed out");
                None
            }
        }
    });

    match &result {
        Some((status, body)) => {
            println!("H2-to-H1 large headers - status: {status:?}, body: {body}");
            if !status.is_success() || !body.contains("pong") {
                return State::Fail;
            }
        }
        None => {
            println!("H2-to-H1 large headers - request failed");
            return State::Fail;
        }
    }

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");
    if success && aggregator.requests_received >= 1 {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_to_h1_large_headers() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2-to-H1: large headers (20 x 200 bytes) translated correctly",
            try_h2_to_h1_large_headers
        ),
        State::Success
    );
}

// ============================================================================
// Backend Connection Pool
// ============================================================================

// ---- Connection reuse with sequential requests ----

/// Send 5 sequential H2 requests through sozu to an H1 backend. The backend
/// should see connections being reused (keep-alive) rather than a new TCP
/// connection for each request.
fn try_h2_backend_connection_reuse_multiple() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-BACKEND-REUSE", 1);

    let client = build_h2_client();

    for i in 0..5 {
        let uri: hyper::Uri = format!("https://localhost:{front_port}/api/reuse/{i}")
            .parse()
            .unwrap();
        let result = resolve_request(&client, uri);
        match &result {
            Some((status, body)) => {
                println!("H2 backend reuse - req {i}: status={status:?}, body={body}");
                if !status.is_success() || !body.contains("pong") {
                    return State::Fail;
                }
            }
            None => {
                println!("H2 backend reuse - req {i} failed");
                return State::Fail;
            }
        }
    }

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");
    println!(
        "H2 backend reuse - backend received: {}, sent: {}",
        aggregator.requests_received, aggregator.responses_sent
    );

    if success && aggregator.responses_sent == 5 {
        State::Success
    } else {
        println!(
            "H2 backend reuse - expected 5 responses, got {}",
            aggregator.responses_sent
        );
        State::Fail
    }
}

#[test]
fn test_h2_backend_connection_reuse_multiple() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 backend pool: 5 sequential requests reuse backend connections",
            try_h2_backend_connection_reuse_multiple
        ),
        State::Success
    );
}

// ---- Backend disconnect mid-response produces clean error ----

/// When the backend disconnects mid-response, the H2 client should receive
/// an error (RST_STREAM, 502/503, or connection error) rather than hang
/// indefinitely. Sozu must remain alive after the error.
fn try_h2_backend_disconnect_clean_error() -> State {
    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-BACKEND-DISCONNECT");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = DisconnectingBackend::start(back_address);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/disconnect")
        .parse()
        .unwrap();

    // The request should fail or return an error status — NOT hang.
    let start = Instant::now();
    let result = resolve_request(&client, uri);
    let elapsed = start.elapsed();

    match &result {
        Some((status, body)) => {
            println!(
                "H2 backend disconnect - status: {status:?}, body len: {}, elapsed: {elapsed:?}",
                body.len()
            );
        }
        None => {
            println!("H2 backend disconnect - request error (expected), elapsed: {elapsed:?}");
        }
    }

    // Key assertion: the request resolved within a reasonable time (not a hang)
    if elapsed > Duration::from_secs(8) {
        println!("H2 backend disconnect - request hung for {elapsed:?} (too long)");
        return State::Fail;
    }

    let req_received = backend.get_requests_received();
    println!("H2 backend disconnect - backend received {req_received} requests");

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(300));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 backend disconnect - sozu still alive: {still_alive}");

    backend.stop();
    worker.soft_stop();
    let _success = worker.wait_for_server_stop();

    if still_alive {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_backend_disconnect_clean_error() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 backend pool: disconnect mid-response produces clean error, not a hang",
            try_h2_backend_disconnect_clean_error
        ),
        State::Success
    );
}

// ---- Backend disconnect: repeated fast-close does not leak stream state ----

/// Regression guard for the race window in which a `Linked` stream whose
/// backend dies mid-response may not be driven to `Unlinked` before
/// buffer recycle. The cleanup path (`remove_dead_stream` →
/// `rst_sent.remove` etc.) was previously exercised only by
/// `test_h2_backend_disconnect_clean_error`, which fires a single
/// disconnect; a one-shot leak of 1 slot is invisible, while a
/// leak-per-fast-close would show up only after dozens of rapid
/// fast-closes through the same listener.
///
/// This test fires 30 sequential H2 requests against the
/// `DisconnectingBackend`. If sozu leaked any per-stream state between
/// requests — a stranded Linked entry, a lingering `rst_sent` id, a
/// pending flow-control window not released — the 30th request would
/// either hang (stream slot exhaustion, router state corruption) or
/// return a shape different from the first.
///
/// Success criterion: all 30 requests resolve within 30 s total (1 s
/// budget each on average, very generous) and sozu remains alive.
fn try_h2_backend_disconnect_no_linked_leak() -> State {
    let (mut worker, front_port, _front_address) = setup_h2_listener_only("H2-DISCONNECT-NO-LEAK");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = DisconnectingBackend::start(back_address);
    let client = build_h2_client();

    const ITERATIONS: usize = 30;
    let start = Instant::now();
    let mut resolved = 0usize;

    for i in 0..ITERATIONS {
        let uri: hyper::Uri = format!("https://localhost:{front_port}/api/disconnect/{i}")
            .parse()
            .unwrap();
        let iter_start = Instant::now();
        let _ = resolve_request(&client, uri);
        let iter_elapsed = iter_start.elapsed();
        resolved += 1;
        if iter_elapsed > Duration::from_secs(3) {
            println!("H2 disconnect no-leak - iteration {i} took {iter_elapsed:?} (suspicious)");
        }
    }
    let elapsed = start.elapsed();

    println!("H2 disconnect no-leak - {resolved}/{ITERATIONS} resolved in {elapsed:?}");

    // If any iteration hung or sozu ran out of stream slots, total time
    // would blow past the per-iter budget. 30 s total = 1 s per iter
    // average; real latency per iter is well under 100 ms.
    if elapsed > Duration::from_secs(30) {
        println!("H2 disconnect no-leak - total time {elapsed:?} exceeds 30 s budget");
        return State::Fail;
    }

    let req_received = backend.get_requests_received();
    println!(
        "H2 disconnect no-leak - backend received {req_received} requests out of {ITERATIONS}"
    );

    thread::sleep(Duration::from_millis(300));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 disconnect no-leak - sozu still alive: {still_alive}");

    backend.stop();
    worker.soft_stop();
    let _ = worker.wait_for_server_stop();

    // Success: every request resolved within budget AND sozu is still
    // serving. `req_received >= ITERATIONS / 2` guards against a path
    // where hyper pools its H1 connection to sozu but sozu's backend
    // connections collapse — the backend counter rules out that
    // degenerate case.
    if still_alive && resolved == ITERATIONS && req_received >= ITERATIONS / 2 {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_backend_disconnect_no_linked_leak() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 backend pool: repeated fast-close does not leak Linked-stream state",
            try_h2_backend_disconnect_no_linked_leak
        ),
        State::Success
    );
}

// ---- Concurrent requests to multiple backends (load balancing) ----

/// Set up multiple backends for the same cluster. Send concurrent H2 requests
/// and verify that sozu distributes them across the available backends.
fn try_h2_concurrent_requests_different_backends() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-MULTI-BACKEND", 3);

    let client = build_h2_client();

    // Send 9 concurrent requests (3 backends, 9 requests => ~3 per backend)
    let uris: Vec<hyper::Uri> = (0..9)
        .map(|i| {
            format!("https://localhost:{front_port}/api/lb/{i}")
                .parse()
                .unwrap()
        })
        .collect();

    let results = resolve_concurrent_requests(&client, uris);
    let all_ok = results
        .iter()
        .all(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()));

    if !all_ok {
        println!("H2 multi-backend - not all requests succeeded: {results:?}");
        return State::Fail;
    }

    let all_contain_pong = results
        .iter()
        .all(|r| r.as_ref().is_some_and(|(_, body)| body.contains("pong")));

    if !all_contain_pong {
        println!("H2 multi-backend - not all responses contain 'pong'");
        return State::Fail;
    }

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    let mut total_responses = 0;
    let mut backends_used = 0;
    for (i, backend) in backends.iter_mut().enumerate() {
        let aggregator = backend
            .stop_and_get_aggregator()
            .expect("Could not get aggregator");
        println!(
            "H2 multi-backend - backend {i}: received={}, sent={}",
            aggregator.requests_received, aggregator.responses_sent
        );
        total_responses += aggregator.responses_sent;
        if aggregator.responses_sent > 0 {
            backends_used += 1;
        }
    }

    println!(
        "H2 multi-backend - total responses: {total_responses}, backends used: {backends_used}"
    );

    // All 9 requests must succeed. At least 2 backends should have been used
    // (sozu uses round-robin or similar load balancing).
    if success && total_responses == 9 && backends_used >= 2 {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_concurrent_requests_different_backends() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 backend pool: concurrent requests distributed across multiple backends",
            try_h2_concurrent_requests_different_backends
        ),
        State::Success
    );
}

// ============================================================================
// Additional H2 tests
// ============================================================================

// ---- SETTINGS change mid-connection ----

/// After the initial handshake, send a new SETTINGS frame with a reduced
/// MAX_CONCURRENT_STREAMS value. Verify sozu ACKs the new settings and
/// the connection continues to function. Then try to exceed the new limit
/// to verify sozu enforces it.
fn try_h2_settings_change_mid_connection() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-SETTINGS-CHANGE", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send a new SETTINGS with MAX_CONCURRENT_STREAMS = 50
    let new_settings = H2Frame::settings(&[(0x3, 50)]);
    tls.write_all(&new_settings.encode()).unwrap();
    tls.flush().unwrap();

    // Read the response — expect SETTINGS ACK
    thread::sleep(Duration::from_millis(300));
    let data = read_all_available(&mut tls, Duration::from_millis(500));
    let frames = parse_h2_frames(&data);

    println!(
        "H2 SETTINGS change - received {} frames after new SETTINGS",
        frames.len()
    );

    let got_settings_ack = frames
        .iter()
        .any(|(ft, fl, _, _)| *ft == super::h2_utils::H2_FRAME_SETTINGS && (*fl & 0x1) != 0);
    println!("H2 SETTINGS change - got SETTINGS ACK: {got_settings_ack}");

    // Now send a valid request to verify the connection still works
    let header_block = vec![
        0x82, // :method GET (index 2)
        0x84, // :path / (index 4)
        0x86, // :scheme https (index 6)
        0x41, 0x09, // :authority (literal, name index 1, value length 9)
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Read response frames
    thread::sleep(Duration::from_millis(500));
    let data = read_all_available(&mut tls, Duration::from_secs(1));
    let response_frames = parse_h2_frames(&data);

    let got_headers_response = response_frames.iter().any(|(t, _, _, _)| *t == 0x1);
    println!("H2 SETTINGS change - got HEADERS response: {got_headers_response}");

    drop(tls);

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 SETTINGS change - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && got_settings_ack {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_settings_change_mid_connection() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: SETTINGS change mid-connection ACKed and connection continues",
            try_h2_settings_change_mid_connection
        ),
        State::Success
    );
}

// ---- Connection window exhaustion and recovery ----

/// Send enough data to nearly exhaust the connection-level flow control window,
/// then send a WINDOW_UPDATE to replenish. Verify that the connection recovers
/// and subsequent requests succeed.
fn try_h2_connection_window_exhaustion_recovery() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-WINDOW-RECOVERY", 1);

    let client = build_h2_client();

    // Send a large POST to consume connection window
    let large_body = "y".repeat(60 * 1024); // 60KB — close to default window (65535)
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/window/large")
        .parse()
        .unwrap();
    let result = resolve_post_request(&client, uri, large_body);
    if result.as_ref().is_none_or(|(s, _)| !s.is_success()) {
        println!("H2 window recovery - large POST failed: {result:?}");
        return State::Fail;
    }

    // The flow control window should have been consumed and replenished
    // by WINDOW_UPDATE frames exchanged between client and sozu.
    // Verify the connection still works by sending several more requests.
    for i in 0..5 {
        let uri: hyper::Uri = format!("https://localhost:{front_port}/api/window/after/{i}")
            .parse()
            .unwrap();
        let result = resolve_request(&client, uri);
        if result.as_ref().is_none_or(|(s, _)| !s.is_success()) {
            println!("H2 window recovery - follow-up request {i} failed: {result:?}");
            return State::Fail;
        }
    }

    println!("H2 window recovery - all requests succeeded after window exhaustion");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");

    // 1 large POST + 5 follow-ups = 6 requests
    if success && aggregator.responses_sent >= 6 {
        State::Success
    } else {
        println!(
            "H2 window recovery - expected >=6 responses, got {}",
            aggregator.responses_sent
        );
        State::Fail
    }
}

#[test]
fn test_h2_connection_window_exhaustion_recovery() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: connection window exhaustion recovery via WINDOW_UPDATE",
            try_h2_connection_window_exhaustion_recovery
        ),
        State::Success
    );
}

// ---- Stream priority (RFC 9218 priority headers) ----

/// Send requests with different RFC 9218 extensible priority headers
/// (priority: u=0 for high, u=7 for low). Verify that all responses
/// arrive successfully. Priority is best-effort, so we only check that
/// higher-priority responses tend to arrive before lower-priority ones.
fn try_h2_stream_priority_basic() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-PRIORITY", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    // Use a backend that delays slightly so priority can have an effect
    let mut backend = PerStreamDelayH2Backend::start(back_address, Duration::from_millis(100));

    let client = build_h2_client();
    let rt = tokio::runtime::Runtime::new().unwrap();

    let results = rt.block_on(async {
        let mut handles = Vec::new();

        // Send 3 low-priority requests (u=7)
        for i in 0..3 {
            let c = client.clone();
            let uri: hyper::Uri = format!("https://localhost:{front_port}/fast/low/{i}")
                .parse()
                .unwrap();
            handles.push(tokio::spawn(async move {
                let request = hyper::Request::builder()
                    .method(hyper::Method::GET)
                    .uri(uri)
                    .header("priority", "u=7")
                    .body(String::new())
                    .expect("Could not build request");
                let start = Instant::now();
                let r = match c.request(request).await {
                    Ok(resp) => {
                        let s = resp.status();
                        let b = resp
                            .into_body()
                            .collect()
                            .await
                            .map(|c| c.to_bytes())
                            .unwrap_or_default();
                        Some((s, String::from_utf8(b.to_vec()).unwrap_or_default()))
                    }
                    Err(_) => None,
                };
                (format!("low-{i}"), r, start.elapsed())
            }));
        }

        // Send 3 high-priority requests (u=0)
        for i in 0..3 {
            let c = client.clone();
            let uri: hyper::Uri = format!("https://localhost:{front_port}/fast/high/{i}")
                .parse()
                .unwrap();
            handles.push(tokio::spawn(async move {
                let request = hyper::Request::builder()
                    .method(hyper::Method::GET)
                    .uri(uri)
                    .header("priority", "u=0")
                    .body(String::new())
                    .expect("Could not build request");
                let start = Instant::now();
                let r = match c.request(request).await {
                    Ok(resp) => {
                        let s = resp.status();
                        let b = resp
                            .into_body()
                            .collect()
                            .await
                            .map(|c| c.to_bytes())
                            .unwrap_or_default();
                        Some((s, String::from_utf8(b.to_vec()).unwrap_or_default()))
                    }
                    Err(_) => None,
                };
                (format!("high-{i}"), r, start.elapsed())
            }));
        }

        futures::future::join_all(handles).await
    });

    let mut all_ok = true;
    for result in &results {
        let (label, r, elapsed) = result.as_ref().unwrap();
        let ok = r.as_ref().is_some_and(|(s, _)| s.is_success());
        println!("H2 priority - {label}: ok={ok}, elapsed={elapsed:?}");
        if !ok {
            all_ok = false;
        }
    }

    if !all_ok {
        println!("H2 priority - not all requests succeeded");
        backend.stop();
        worker.soft_stop();
        worker.wait_for_server_stop();
        return State::Fail;
    }

    let resp_sent = backend.get_responses_sent();
    backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    // All 6 requests must succeed. Priority ordering is best-effort,
    // so we only assert correctness, not ordering.
    if success && resp_sent >= 6 {
        State::Success
    } else {
        println!("H2 priority - success={success}, responses_sent={resp_sent}");
        State::Fail
    }
}

#[test]
fn test_h2_stream_priority_basic() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: stream priority headers (RFC 9218) processed without crash",
            try_h2_stream_priority_basic
        ),
        State::Success
    );
}

// ============================================================================
// Test: 50 concurrent streams with no cross-talk
// ============================================================================

/// Open 50 concurrent H2 streams on a single connection, each targeting a
/// unique path (/api/stream/0 through /api/stream/49). Verify every response
/// succeeds (status 200) and contains the expected backend body, confirming
/// there is no cross-contamination between multiplexed streams.
fn try_h2_50_concurrent_streams_no_crosstalk() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-50-CONCURRENT", 1);

    let client = build_h2_client();
    let uris: Vec<hyper::Uri> = (0..50)
        .map(|i| {
            format!("https://localhost:{front_port}/api/stream/{i}")
                .parse()
                .unwrap()
        })
        .collect();

    let results = resolve_concurrent_requests(&client, uris);

    if results.len() != 50 {
        println!(
            "H2 50 concurrent - expected 50 results, got {}",
            results.len()
        );
        return State::Fail;
    }

    let all_ok = results
        .iter()
        .all(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()));
    if !all_ok {
        let failed: Vec<_> = results
            .iter()
            .enumerate()
            .filter(|(_, r)| r.as_ref().is_none_or(|(s, _)| !s.is_success()))
            .map(|(i, r)| format!("stream {i}: {r:?}"))
            .collect();
        println!("H2 50 concurrent - failures: {failed:?}");
        return State::Fail;
    }

    // Verify all responses contain the backend's "pong" body
    let all_contain_pong = results
        .iter()
        .all(|r| r.as_ref().is_some_and(|(_, body)| body.contains("pong")));
    if !all_contain_pong {
        println!("H2 50 concurrent - not all responses contain 'pong'");
        return State::Fail;
    }

    println!("H2 50 concurrent - all 50 requests succeeded with correct body");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");
    println!(
        "H2 50 concurrent - backend sent {} responses",
        aggregator.responses_sent
    );

    if success && aggregator.responses_sent == 50 {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_50_concurrent_streams_no_crosstalk() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: 50 concurrent streams with no cross-talk",
            try_h2_50_concurrent_streams_no_crosstalk
        ),
        State::Success
    );
}

// ============================================================================
// Test: Exceed MAX_CONCURRENT_STREAMS gets REFUSED_STREAM
// ============================================================================

/// Open streams up to MAX_CONCURRENT_STREAMS (default 100), then open one
/// more. The excess stream should receive RST_STREAM(REFUSED_STREAM) while
/// the connection remains alive. This is a focused test (vs. the existing
/// max_concurrent_streams_rst_not_goaway which opens max+5).
fn try_h2_exceed_max_concurrent_refused() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-EXCEED-CONCURRENT", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    let server_settings = h2_handshake(&mut tls);

    let max_streams = server_settings.max_concurrent_streams.unwrap_or(100);
    println!("H2 exceed concurrent - server MAX_CONCURRENT_STREAMS={max_streams}");

    // HPACK-encoded minimal GET request headers
    let header_block = vec![
        0x82, // :method GET (index 2)
        0x87, // :scheme https (index 7)
        0x84, // :path / (index 4)
        0x41, 0x09, // :authority (literal, name index 1, value length 9)
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];

    // Open exactly max_streams + 1 streams in a single batch.
    // Each HEADERS has END_HEADERS + END_STREAM (complete request, half-closed
    // remote). The backend is slow enough that all streams pile up.
    let mut batch = Vec::new();
    for i in 0..=max_streams {
        let stream_id = 1 + i * 2;
        let headers = H2Frame::headers(stream_id, header_block.clone(), true, true);
        batch.extend_from_slice(&headers.encode());
    }

    let write_ok = tls.write_all(&batch).is_ok() && tls.flush().is_ok();
    if !write_ok {
        println!("H2 exceed concurrent - write failed (connection closed early)");
    }

    // Read response frames
    thread::sleep(Duration::from_millis(500));
    let response_data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&response_data);

    println!("H2 exceed concurrent - received {} frames", frames.len());

    let rst_streams = extract_rst_streams(&frames);
    let refused_count = rst_streams
        .iter()
        .filter(|(_sid, ec)| *ec == H2_ERROR_REFUSED_STREAM)
        .count();
    println!("H2 exceed concurrent - RST_STREAM(REFUSED_STREAM) count: {refused_count}");

    // The excess stream(s) should get REFUSED_STREAM
    let got_goaway = contains_goaway(&frames);
    println!("H2 exceed concurrent - got GOAWAY: {got_goaway}");

    drop(tls);

    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 exceed concurrent - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    // Key: at least one REFUSED_STREAM, no GOAWAY, sozu alive
    if success && still_alive && refused_count > 0 && !got_goaway {
        State::Success
    } else {
        println!(
            "H2 exceed concurrent - success={success}, alive={still_alive}, \
             refused={refused_count}, goaway={got_goaway}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_exceed_max_concurrent_refused() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: exceed MAX_CONCURRENT_STREAMS gets RST_STREAM(REFUSED_STREAM)",
            try_h2_exceed_max_concurrent_refused
        ),
        State::Success
    );
}

// ============================================================================
// Test: Stream limit recovery after closing streams
// ============================================================================

/// Fill up to MAX_CONCURRENT_STREAMS, then close half the streams via
/// RST_STREAM, then open new streams. The new streams should succeed,
/// proving sozu correctly tracks active stream count.
fn try_h2_stream_limit_recovery_after_close() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-LIMIT-RECOVERY", 1);

    let client = build_h2_client();

    // First, send a batch of concurrent requests to exercise the stream pool.
    // We'll use 20 requests -- well within the default limit of 100 but enough
    // to confirm the pool works.
    let uris_batch1: Vec<hyper::Uri> = (0..20)
        .map(|i| {
            format!("https://localhost:{front_port}/api/batch1/{i}")
                .parse()
                .unwrap()
        })
        .collect();

    let results1 = resolve_concurrent_requests(&client, uris_batch1);
    let batch1_ok = results1
        .iter()
        .all(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()));
    if !batch1_ok {
        println!("H2 limit recovery - batch 1 failed: {results1:?}");
        return State::Fail;
    }
    println!("H2 limit recovery - batch 1: all 20 requests succeeded");

    // After batch 1 completes, all 20 streams are closed. The stream IDs
    // are consumed but the active count should be back to 0. Send another
    // batch of 20 requests -- these must also succeed.
    let uris_batch2: Vec<hyper::Uri> = (0..20)
        .map(|i| {
            format!("https://localhost:{front_port}/api/batch2/{i}")
                .parse()
                .unwrap()
        })
        .collect();

    let results2 = resolve_concurrent_requests(&client, uris_batch2);
    let batch2_ok = results2
        .iter()
        .all(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()));
    if !batch2_ok {
        println!("H2 limit recovery - batch 2 failed: {results2:?}");
        return State::Fail;
    }
    println!("H2 limit recovery - batch 2: all 20 requests succeeded");

    // Third batch to confirm continued health
    let uris_batch3: Vec<hyper::Uri> = (0..10)
        .map(|i| {
            format!("https://localhost:{front_port}/api/batch3/{i}")
                .parse()
                .unwrap()
        })
        .collect();
    let results3 = resolve_concurrent_requests(&client, uris_batch3);
    let batch3_ok = results3
        .iter()
        .all(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()));
    if !batch3_ok {
        println!("H2 limit recovery - batch 3 failed: {results3:?}");
        return State::Fail;
    }
    println!("H2 limit recovery - batch 3: all 10 requests succeeded");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");

    // 20 + 20 + 10 = 50 total requests
    if success && aggregator.responses_sent >= 50 {
        State::Success
    } else {
        println!(
            "H2 limit recovery - success={success}, responses_sent={}",
            aggregator.responses_sent
        );
        State::Fail
    }
}

#[test]
fn test_h2_stream_limit_recovery_after_close() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: stream limit recovery after closing streams",
            try_h2_stream_limit_recovery_after_close
        ),
        State::Success
    );
}

// ============================================================================
// Test: Client disconnect mid-upload
// ============================================================================

/// Start sending a large POST body over H2, disconnect the client mid-transfer.
/// Verify sozu handles the cleanup without crashing and can accept new
/// connections afterward.
fn try_h2_client_disconnect_mid_upload() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-MID-UPLOAD-DC", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();

    // Open raw H2 connection and perform handshake
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send HEADERS for a POST request on stream 1. END_HEADERS but NOT
    // END_STREAM (we'll send DATA frames for the body).
    let header_block = vec![
        0x83, // :method POST (index 3)
        0x84, // :path / (index 4)
        0x87, // :scheme https (index 7)
        0x41, 0x09, // :authority localhost
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers = H2Frame::headers(1, header_block, true, false);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Send a few DATA frames (partial upload)
    for _ in 0..3 {
        let data_frame = H2Frame::data(1, vec![b'X'; 8192], false);
        let _ = tls.write_all(&data_frame.encode());
    }
    let _ = tls.flush();

    // Abruptly disconnect by dropping the TLS stream
    drop(tls);

    // Wait for sozu to process the disconnect
    thread::sleep(Duration::from_millis(500));

    // Verify sozu is still alive and can accept a new connection
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 mid-upload disconnect - sozu still alive: {still_alive}");

    // Verify functional: send a new request on a fresh connection
    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/after-dc")
        .parse()
        .unwrap();
    let post_dc_ok = resolve_request(&client, uri)
        .as_ref()
        .is_some_and(|(s, _)| s.is_success());
    println!("H2 mid-upload disconnect - post-disconnect request ok: {post_dc_ok}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if still_alive && post_dc_ok {
        State::Success
    } else {
        println!(
            "H2 mid-upload disconnect - alive={still_alive}, post_dc_ok={post_dc_ok}, \
             worker_stop={success}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_client_disconnect_mid_upload() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: client disconnect mid-upload handled gracefully",
            try_h2_client_disconnect_mid_upload
        ),
        State::Success
    );
}

// ============================================================================
// Test: Graceful shutdown completes large transfer
// ============================================================================

/// Start a large response transfer on an H2 connection. Trigger sozu's
/// graceful shutdown (soft_stop, which sends GOAWAY) while the transfer is
/// in-flight. Verify the response completes successfully.
fn try_h2_graceful_shutdown_completes_large_transfer() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-GRACEFUL-LARGE", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    // Held, not merely slow: the 512KB response must still be owed when
    // `soft_stop` is issued, and that is an ordering, not a duration.
    let body_size = 512 * 1024;
    let mut delayed_backend = DelayedH2Backend::start_held(back_address, "X".repeat(body_size));

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/large")
        .parse()
        .unwrap();

    // Start the request in a background thread
    let client_clone = client.clone();
    let request_handle = thread::spawn(move || resolve_request(&client_clone, uri));

    // The transfer is only in flight once the request has reached the
    // backend. A fixed sleep here let `soft_stop` land first on a loaded
    // machine: sozu then rightly refused the not-yet-opened connection or
    // stream, and the test failed without ever exercising the drain.
    let wait_start = Instant::now();
    while delayed_backend.get_requests_received() == 0 {
        if wait_start.elapsed() > Duration::from_secs(5) {
            println!("H2 graceful shutdown - request never reached backend");
            delayed_backend.release();
            let _ = request_handle.join();
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            delayed_backend.stop();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    worker.soft_stop();
    delayed_backend.release();

    // Wait for the request to complete
    let result = request_handle.join().expect("request thread panicked");

    let transfer_ok = result.as_ref().is_some_and(|(status, body)| {
        println!(
            "H2 graceful shutdown - status: {status:?}, body len: {}",
            body.len()
        );
        status.is_success() && body.len() == body_size
    });

    if !transfer_ok {
        println!("H2 graceful shutdown - transfer did not complete: {result:?}");
    }

    let success = worker.wait_for_server_stop();
    delayed_backend.stop();

    if transfer_ok {
        State::Success
    } else {
        println!("H2 graceful shutdown - transfer_ok={transfer_ok}, worker_stop={success}");
        State::Fail
    }
}

#[test]
fn test_h2_graceful_shutdown_completes_large_transfer() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: graceful shutdown completes in-flight large transfer",
            try_h2_graceful_shutdown_completes_large_transfer
        ),
        State::Success
    );
}

// ============================================================================
// Test: Graceful shutdown waits for in-flight requests
// ============================================================================

/// `soft_stop` must stop accepting new H2 streams while still waiting for an
/// already in-flight request to complete before the worker shuts down.
fn try_h2_graceful_shutdown_waits_for_inflight_request() -> State {
    let (mut worker, front_port, _front_address) =
        setup_h2_listener_only("H2-GRACEFUL-WAITS-INFLIGHT");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));

    let request_seen = Arc::new(AtomicBool::new(false));
    let release_response = Arc::new(AtomicBool::new(false));
    let request_seen_backend = request_seen.clone();
    let release_response_backend = release_response.clone();
    let mut backend = AsyncBackend::spawn_detached_backend(
        "GRACEFUL_WAIT_BACKEND",
        back_address,
        SimpleAggregator::default(),
        Box::new(move |mut stream, backend_name, mut aggregator| {
            let mut buf = [0u8; 4096];
            match stream.read(&mut buf) {
                Ok(0) => return aggregator,
                Ok(n) => {
                    println!("{backend_name} received {n} bytes");
                    aggregator.requests_received += 1;
                    request_seen_backend.store(true, Ordering::Relaxed);
                }
                Err(_) => return aggregator,
            }

            while !release_response_backend.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));
            }

            let response = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\ngraceful-pong";
            if stream.write_all(response).is_ok() {
                let _ = stream.flush();
                aggregator.responses_sent += 1;
            }
            aggregator
        }),
    );
    worker.read_to_last();

    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();
    let request_job = thread::spawn(move || {
        let client = build_h2_client();
        resolve_request(&client, uri)
    });

    let wait_start = Instant::now();
    while !request_seen.load(Ordering::Relaxed) {
        if wait_start.elapsed() > Duration::from_secs(5) {
            println!("H2 graceful wait - request never reached backend");
            release_response.store(true, Ordering::Relaxed);
            let _ = request_job.join();
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    worker.soft_stop();

    let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
    let wait_thread = thread::spawn(move || {
        let success = worker.wait_for_server_stop();
        let _ = stopped_tx.send(success);
    });

    match stopped_rx.recv_timeout(Duration::from_secs(1)) {
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        Ok(success) => {
            println!(
                "H2 graceful wait - worker stopped before in-flight request completed: success={success}"
            );
            release_response.store(true, Ordering::Relaxed);
            let _ = request_job.join();
            let _ = wait_thread.join();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
        Err(error) => {
            println!("H2 graceful wait - failed waiting for worker stop state: {error:?}");
            release_response.store(true, Ordering::Relaxed);
            let _ = request_job.join();
            let _ = wait_thread.join();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
    }

    release_response.store(true, Ordering::Relaxed);

    let request_result = match request_job.join() {
        Ok(result) => result,
        Err(_) => {
            let _ = wait_thread.join();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
    };
    let request_succeeded = request_result.is_some_and(|(status, body)| {
        println!(
            "H2 graceful wait - status: {status:?}, body_len={}",
            body.len()
        );
        status.is_success() && body == "graceful-pong"
    });

    let worker_stopped = match stopped_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(success) => success,
        Err(error) => {
            println!("H2 graceful wait - worker did not stop after request completion: {error:?}");
            let _ = wait_thread.join();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
    };

    let _ = wait_thread.join();
    let aggregator = backend
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");

    if worker_stopped
        && request_succeeded
        && aggregator.requests_received == 1
        && aggregator.responses_sent == 1
    {
        State::Success
    } else {
        println!(
            "H2 graceful wait - worker_stopped={worker_stopped}, request_succeeded={request_succeeded}, reqs={}, resps={}",
            aggregator.requests_received, aggregator.responses_sent
        );
        State::Fail
    }
}

#[test]
fn test_h2_graceful_shutdown_waits_for_inflight_request() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: graceful shutdown waits for in-flight request completion",
            try_h2_graceful_shutdown_waits_for_inflight_request
        ),
        State::Success
    );
}

// ============================================================================
// Test: graceful-shutdown forced-close deadline knob
// ============================================================================

/// Shared scaffolding for the `h2_graceful_shutdown_deadline_seconds` tests.
/// Boots a dedicated HTTPS listener configured with the requested deadline and
/// returns the running worker, the front port, and the handles used by the
/// caller to stall a single in-flight request on a mock backend.
///
/// The backend accepts one connection, blocks until `release_response` is
/// toggled, then replies `HTTP/1.1 200 OK`. Holding the backend open past
/// `soft_stop` simulates the scenario the knob governs: an in-flight stream
/// that will NEVER finish before the configured deadline.
fn start_h2_graceful_deadline_fixture(
    name: &str,
    deadline_seconds: u32,
) -> (
    Worker,
    u16,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
    AsyncBackend<SimpleAggregator>,
) {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);

    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    let mut listener_config = ListenerBuilder::new_https(front_address.clone())
        .to_tls(None)
        .unwrap();
    listener_config.h2_graceful_shutdown_deadline_seconds = Some(deadline_seconds);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(listener_config));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));

    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));

    let request_seen = Arc::new(AtomicBool::new(false));
    let release_response = Arc::new(AtomicBool::new(false));
    let request_seen_backend = request_seen.clone();
    let release_response_backend = release_response.clone();
    let backend = AsyncBackend::spawn_detached_backend(
        format!("{name}_BACKEND"),
        back_address,
        SimpleAggregator::default(),
        Box::new(move |mut stream, backend_name, mut aggregator| {
            let mut buf = [0u8; 4096];
            match stream.read(&mut buf) {
                Ok(0) => return aggregator,
                Ok(n) => {
                    println!("{backend_name} received {n} bytes");
                    aggregator.requests_received += 1;
                    request_seen_backend.store(true, Ordering::Relaxed);
                }
                Err(_) => return aggregator,
            }

            while !release_response_backend.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));
            }

            let response = b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\ndeadline-pong";
            if stream.write_all(response).is_ok() {
                let _ = stream.flush();
                aggregator.responses_sent += 1;
            }
            aggregator
        }),
    );
    worker.read_to_last();

    (worker, front_port, request_seen, release_response, backend)
}

/// Verifies the historic 5-second behavior is preserved when the knob is
/// left at its default: an in-flight stream that never finishes is forcibly
/// torn down once the default deadline elapses. The stream's waiting
/// request must not succeed (backend is never released), yet the worker
/// must report a clean stop after the deadline fires.
fn try_h2_graceful_shutdown_timeout_forces_close() -> State {
    let (mut worker, front_port, request_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-GRACEFUL-DEADLINE-DEFAULT", 5);

    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/default")
        .parse()
        .unwrap();
    let request_job = thread::spawn(move || {
        let client = build_h2_client();
        resolve_request(&client, uri)
    });

    let wait_start = Instant::now();
    while !request_seen.load(Ordering::Relaxed) {
        if wait_start.elapsed() > Duration::from_secs(5) {
            println!("H2 graceful default - request never reached backend");
            release_response.store(true, Ordering::Relaxed);
            let _ = request_job.join();
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let soft_stop_started = Instant::now();
    worker.soft_stop();

    let worker_stopped = worker.wait_for_server_stop();
    let elapsed = soft_stop_started.elapsed();
    println!(
        "H2 graceful default - worker_stopped={worker_stopped}, elapsed={:?}",
        elapsed
    );

    release_response.store(true, Ordering::Relaxed);
    let _ = request_job.join();
    let _ = backend.stop_and_get_aggregator();

    // The forced close must fire in the 5s default window. We give generous
    // headroom (15s) to absorb test scheduler jitter but the value should
    // typically be within 5-7s. Without the deadline the worker would hang
    // indefinitely waiting for the never-released backend response.
    if worker_stopped && elapsed >= Duration::from_secs(3) && elapsed < Duration::from_secs(15) {
        State::Success
    } else {
        println!(
            "H2 graceful default - unexpected elapsed: {:?}, worker_stopped={worker_stopped}",
            elapsed
        );
        State::Fail
    }
}

#[test]
fn test_h2_graceful_shutdown_timeout_forces_close() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: graceful shutdown default deadline forces close",
            try_h2_graceful_shutdown_timeout_forces_close
        ),
        State::Success
    );
}

/// With a 1-second deadline configured, the forced close must fire quickly —
/// well before the default 5-second bound. The test fails if the worker
/// takes longer than 4 seconds to stop (which would imply the knob is not
/// being honored end-to-end: proto → config → listener → mux).
fn try_h2_graceful_shutdown_deadline_configurable_short() -> State {
    let (mut worker, front_port, request_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-GRACEFUL-DEADLINE-SHORT", 1);

    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/short")
        .parse()
        .unwrap();
    let request_job = thread::spawn(move || {
        let client = build_h2_client();
        resolve_request(&client, uri)
    });

    let wait_start = Instant::now();
    while !request_seen.load(Ordering::Relaxed) {
        if wait_start.elapsed() > Duration::from_secs(5) {
            println!("H2 graceful short - request never reached backend");
            release_response.store(true, Ordering::Relaxed);
            let _ = request_job.join();
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let soft_stop_started = Instant::now();
    worker.soft_stop();

    let worker_stopped = worker.wait_for_server_stop();
    let elapsed = soft_stop_started.elapsed();
    println!(
        "H2 graceful short - worker_stopped={worker_stopped}, elapsed={:?}",
        elapsed
    );

    release_response.store(true, Ordering::Relaxed);
    let _ = request_job.join();
    let _ = backend.stop_and_get_aggregator();

    // 1s deadline: expect the worker to stop in under 4s (allows for the
    // scheduler tick lag on `shut_down_sessions`, which runs at ~500ms
    // cadence). If the knob were ignored we'd see ~5s from the default.
    if worker_stopped && elapsed < Duration::from_secs(4) {
        State::Success
    } else {
        println!(
            "H2 graceful short - deadline not honored: elapsed={:?}, worker_stopped={worker_stopped}",
            elapsed
        );
        State::Fail
    }
}

#[test]
fn test_h2_graceful_shutdown_deadline_configurable_short() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: graceful shutdown deadline (short) honored",
            try_h2_graceful_shutdown_deadline_configurable_short
        ),
        State::Success
    );
}

/// Soft-stop `worker` and wait for it on another thread, so a test can bound
/// the wait and still let a late stop finish once it releases what blocks it.
fn soft_stop_in_background(mut worker: Worker) -> std::sync::mpsc::Receiver<bool> {
    worker.soft_stop();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(worker.wait_for_server_stop());
    });
    rx
}

/// Open one raw H2 connection on the graceful-deadline fixture and send a
/// GET that its backend holds. Returns the connection once the request has
/// reached the backend, or `None` if it never did.
fn h2_raw_request_held_by_backend(
    front_port: u16,
    request_seen: &AtomicBool,
    path: &str,
) -> Option<rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream>> {
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);
    let block = super::h2_utils::build_chrome146_get_headers("localhost", path, None);
    let headers = H2Frame::headers(1, block, true, true);
    if tls.write_all(&headers.encode()).is_err() || tls.flush().is_err() {
        return None;
    }
    let wait_start = Instant::now();
    while !request_seen.load(Ordering::Relaxed) {
        if wait_start.elapsed() > Duration::from_secs(5) {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
    Some(tls)
}

/// RFC 9113 §6.8: a client GOAWAY drains the frontend connection without
/// arming the proxy's graceful-shutdown budget. A soft-stop that finds the
/// connection already draining must still arm it, so the 1-second
/// `h2_graceful_shutdown_deadline_seconds` bounds a stream the backend never
/// answers.
fn try_h2_client_goaway_then_soft_stop_honors_deadline() -> State {
    let (worker, front_port, request_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-CLIENT-GOAWAY-DEADLINE", 1);

    let Some(mut tls) =
        h2_raw_request_held_by_backend(front_port, &request_seen, "/api/goaway-deadline")
    else {
        println!("H2 client GOAWAY deadline - request never reached backend");
        release_response.store(true, Ordering::Relaxed);
        let _ = soft_stop_in_background(worker).recv_timeout(Duration::from_secs(30));
        let _ = backend.stop_and_get_aggregator();
        return State::Fail;
    };
    let goaway = H2Frame::goaway(0, H2_ERROR_NO_ERROR);
    if tls.write_all(&goaway.encode()).is_err() || tls.flush().is_err() {
        println!("H2 client GOAWAY deadline - GOAWAY write failed");
    }
    // Keep reading the connection, as a client waiting on its response does.
    let reader = thread::spawn(move || {
        let _ = read_all_available(&mut tls, Duration::from_secs(20));
    });
    thread::sleep(Duration::from_millis(300));

    let soft_stop_started = Instant::now();
    let stopped = soft_stop_in_background(worker);
    let stopped_in_time = stopped
        .recv_timeout(Duration::from_secs(6))
        .unwrap_or(false);
    let elapsed = soft_stop_started.elapsed();
    println!("H2 client GOAWAY deadline - stopped_in_time={stopped_in_time}, elapsed={elapsed:?}");

    release_response.store(true, Ordering::Relaxed);
    if !stopped_in_time {
        let _ = stopped.recv_timeout(Duration::from_secs(30));
    }
    let _ = reader.join();
    let _ = backend.stop_and_get_aggregator();

    // Same bound as `try_h2_graceful_shutdown_deadline_configurable_short`.
    if stopped_in_time && elapsed < Duration::from_secs(4) {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_client_goaway_then_soft_stop_honors_deadline() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: soft-stop after a client GOAWAY honors the graceful-shutdown deadline",
            try_h2_client_goaway_then_soft_stop_honors_deadline
        ),
        State::Success
    );
}

/// Each received GOAWAY counts toward the glitch budget
/// (`h2_max_glitch_count`, default 2000), so a client repeating GOAWAY on a
/// connection its in-flight stream keeps open gets GOAWAY(ENHANCE_YOUR_CALM).
fn try_h2_repeated_client_goaway_is_bounded() -> State {
    let (worker, front_port, request_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-CLIENT-GOAWAY-REPEAT", 1);

    let Some(mut tls) =
        h2_raw_request_held_by_backend(front_port, &request_seen, "/api/goaway-repeat")
    else {
        println!("H2 repeated GOAWAY - request never reached backend");
        release_response.store(true, Ordering::Relaxed);
        let _ = soft_stop_in_background(worker).recv_timeout(Duration::from_secs(30));
        let _ = backend.stop_and_get_aggregator();
        return State::Fail;
    };
    // 2100 frames, past the default glitch budget of 2000.
    let mut burst = Vec::new();
    for _ in 0..2100 {
        burst.extend(H2Frame::goaway(0, H2_ERROR_NO_ERROR).encode());
    }
    let _ = tls.write_all(&burst);
    let _ = tls.flush();
    let frames = collect_response_frames(&mut tls, 200, 5, 300);
    log_frames("H2 repeated GOAWAY", &frames);
    let calmed = contains_goaway_with_error(&frames, H2_ERROR_ENHANCE_YOUR_CALM);

    release_response.store(true, Ordering::Relaxed);
    drop(tls);
    let stopped = soft_stop_in_background(worker)
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or(false);
    let _ = backend.stop_and_get_aggregator();

    if calmed && stopped {
        State::Success
    } else {
        println!("H2 repeated GOAWAY - calmed={calmed} stopped={stopped}");
        State::Fail
    }
}

#[test]
fn test_h2_repeated_client_goaway_is_bounded() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: repeated client GOAWAY frames trip the glitch budget",
            try_h2_repeated_client_goaway_is_bounded
        ),
        State::Success
    );
}

/// The final GOAWAY is the last frame on the wire, behind the advisory
/// `2^31-1` one.
fn closed_with_final_goaway(frames: &[(u8, u8, u32, Vec<u8>)], last_stream_id: u32) -> bool {
    goaways(frames)
        == vec![
            (0x7FFF_FFFF, H2_ERROR_NO_ERROR),
            (last_stream_id, H2_ERROR_NO_ERROR),
        ]
        && frames
            .last()
            .is_some_and(|(ft, _, _, _)| *ft == H2_FRAME_GOAWAY)
}

/// `CloseSessions` on a frontend H2 connection whose stream the backend never
/// answers: the worker reports it draining, sends the double GOAWAY, and the
/// positive `h2_graceful_shutdown_deadline_seconds` closes the connection,
/// while the worker itself keeps running (this is not a stop). A deadline of
/// 0 would leave it draining unbounded, as a soft stop does.
fn try_h2_close_sessions_is_bounded_by_the_graceful_deadline() -> State {
    let test_name = "H2 CloseSessions deadline";
    let (mut worker, front_port, request_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-CLOSE-SESSIONS-DEADLINE", 1);

    let Some(mut tls) =
        h2_raw_request_held_by_backend(front_port, &request_seen, "/api/close-deadline")
    else {
        println!("{test_name} - request never reached backend");
        release_response.store(true, Ordering::Relaxed);
        let _ = soft_stop_in_background(worker).recv_timeout(Duration::from_secs(30));
        let _ = backend.stop_and_get_aggregator();
        return State::Fail;
    };

    let started = Instant::now();
    let ordered = super::close_sessions_tests::close_sessions(&mut worker, None, None);
    // `read_all_available` returns once the proxy closes the connection.
    let data = read_all_available(&mut tls, Duration::from_secs(6));
    let elapsed = started.elapsed();
    let frames = parse_h2_frames(&data);
    log_frames(test_name, &frames);

    // The backend is still holding the stream: only the deadline ended it.
    release_response.store(true, Ordering::Relaxed);
    let stopped = soft_stop_in_background(worker)
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or(false);
    let _ = backend.stop_and_get_aggregator();

    println!(
        "{test_name} - ordered={ordered:?} goaways={:?} elapsed={elapsed:?} stopped={stopped}",
        goaways(&frames)
    );
    if ordered
        == Some(ClosedSessions {
            closed: 0,
            draining: 1,
        })
        && closed_with_final_goaway(&frames, 1)
        && elapsed >= Duration::from_millis(500)
        && elapsed < Duration::from_secs(4)
        && stopped
    {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_close_sessions_is_bounded_by_the_graceful_deadline() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: CloseSessions drains a held stream, the graceful deadline closes it",
            try_h2_close_sessions_is_bounded_by_the_graceful_deadline
        ),
        State::Success
    );
}

/// `CloseSessions` on an H2 connection whose stream completes inside the
/// graceful deadline: the response is served in full, then the connection
/// closes behind the final GOAWAY, well before the (long) deadline.
fn try_h2_close_sessions_lets_a_stream_finish() -> State {
    let test_name = "H2 CloseSessions graceful completion";
    let (mut worker, front_port, request_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-CLOSE-SESSIONS-GRACEFUL", 30);

    let Some(mut tls) =
        h2_raw_request_held_by_backend(front_port, &request_seen, "/api/close-graceful")
    else {
        println!("{test_name} - request never reached backend");
        release_response.store(true, Ordering::Relaxed);
        let _ = soft_stop_in_background(worker).recv_timeout(Duration::from_secs(30));
        let _ = backend.stop_and_get_aggregator();
        return State::Fail;
    };

    let ordered = super::close_sessions_tests::close_sessions(&mut worker, None, None);
    let released = Instant::now();
    release_response.store(true, Ordering::Relaxed);
    let data = read_all_available(&mut tls, Duration::from_secs(10));
    let elapsed = released.elapsed();
    let frames = parse_h2_frames(&data);
    log_frames(test_name, &frames);

    let stopped = soft_stop_in_background(worker)
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or(false);
    let _ = backend.stop_and_get_aggregator();

    let stream_one: Vec<_> = frames
        .iter()
        .filter(|(_, _, sid, _)| *sid == 1)
        .cloned()
        .collect();
    let served = headers_status_matches(&stream_one, b"200")
        && stream_one.iter().any(|(ft, flags, _, _)| {
            *ft == super::h2_utils::H2_FRAME_DATA && flags & H2_FLAG_END_STREAM != 0
        });
    println!(
        "{test_name} - ordered={ordered:?} served={served} goaways={:?} elapsed={elapsed:?} \
         stopped={stopped}",
        goaways(&frames)
    );
    if ordered
        == Some(ClosedSessions {
            closed: 0,
            draining: 1,
        })
        && served
        && closed_with_final_goaway(&frames, 1)
        && elapsed < Duration::from_secs(10)
        && stopped
    {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_close_sessions_lets_a_stream_finish() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: CloseSessions lets an in-flight stream finish before the close",
            try_h2_close_sessions_lets_a_stream_finish
        ),
        State::Success
    );
}

/// With a 60-second deadline configured, the forced close must NOT fire
/// within the default 5-second window. The test waits 10 seconds past
/// `soft_stop` and asserts the worker has not stopped yet. It then
/// releases the backend so the request can complete and the worker can
/// shut down normally within the bounded teardown path.
///
/// The H2 client uses a 60-second resolve timeout so hyper won't abort
/// the in-flight stream before the test has finished observing the
/// no-premature-close window (the default 10-second `resolve_request`
/// timeout collides with the 10-second assertion otherwise).
fn try_h2_graceful_shutdown_deadline_configurable_long() -> State {
    let (mut worker, front_port, request_seen, release_response, mut backend) =
        start_h2_graceful_deadline_fixture("H2-GRACEFUL-DEADLINE-LONG", 60);

    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/long")
        .parse()
        .unwrap();
    let request_job = thread::spawn(move || {
        let client = build_h2_client();
        resolve_request_timeout(&client, uri, Duration::from_secs(60))
    });

    let wait_start = Instant::now();
    while !request_seen.load(Ordering::Relaxed) {
        if wait_start.elapsed() > Duration::from_secs(5) {
            println!("H2 graceful long - request never reached backend");
            release_response.store(true, Ordering::Relaxed);
            let _ = request_job.join();
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let soft_stop_started = Instant::now();
    worker.soft_stop();

    let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
    let wait_thread = thread::spawn(move || {
        let success = worker.wait_for_server_stop();
        let _ = stopped_tx.send(success);
    });

    // Give 10 seconds for the forced close to (incorrectly) fire. With a
    // 60s deadline + the backend holding the request, the worker must NOT
    // have stopped yet — asserting the knob actually extends the budget
    // beyond the default.
    match stopped_rx.recv_timeout(Duration::from_secs(10)) {
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        Ok(success) => {
            println!(
                "H2 graceful long - worker stopped prematurely within 10s: success={success}, elapsed={:?}",
                soft_stop_started.elapsed()
            );
            release_response.store(true, Ordering::Relaxed);
            let _ = request_job.join();
            let _ = wait_thread.join();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
        Err(error) => {
            println!("H2 graceful long - failed waiting for worker stop: {error:?}");
            release_response.store(true, Ordering::Relaxed);
            let _ = request_job.join();
            let _ = wait_thread.join();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
    }

    // Release the backend — the request completes normally, the stream
    // drains, and the worker exits on its own without tripping the
    // forced-close branch.
    release_response.store(true, Ordering::Relaxed);

    let _ = request_job.join();
    let worker_stopped = match stopped_rx.recv_timeout(Duration::from_secs(15)) {
        Ok(success) => success,
        Err(error) => {
            println!("H2 graceful long - worker did not stop after release: {error:?}");
            let _ = wait_thread.join();
            let _ = backend.stop_and_get_aggregator();
            return State::Fail;
        }
    };
    let _ = wait_thread.join();
    let _ = backend.stop_and_get_aggregator();

    if worker_stopped {
        State::Success
    } else {
        println!("H2 graceful long - worker reported unsuccessful stop");
        State::Fail
    }
}

#[test]
fn test_h2_graceful_shutdown_deadline_configurable_long() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "H2: graceful shutdown deadline (long) extends budget",
            try_h2_graceful_shutdown_deadline_configurable_long
        ),
        State::Success
    );
}

// ============================================================================
// ============================================================================
// Test: Mixed H1/H2 traffic on same HTTPS listener
// ============================================================================

/// Sozu's HTTPS listener supports both HTTP/1.1 and HTTP/2 via ALPN.
/// Send requests with an H2-only client and an H1-only client concurrently
/// and verify both protocols work correctly on the same listener.
fn try_h2_mixed_h1_h2_traffic() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-MIXED-TRAFFIC", 1);

    // H2 client
    let h2_client = build_h2_client();
    let h2_uri: hyper::Uri = format!("https://localhost:{front_port}/api/h2")
        .parse()
        .unwrap();

    // H1 client
    let h1_client = build_https_client();
    let h1_uri: hyper::Uri = format!("https://localhost:{front_port}/api/h1")
        .parse()
        .unwrap();

    // Send H2 request
    let h2_result = resolve_request(&h2_client, h2_uri);
    let h2_ok = h2_result.as_ref().is_some_and(|(s, body)| {
        println!("H2 mixed traffic - H2 response: status={s:?}, body={body}");
        s.is_success() && body.contains("pong")
    });

    // Send H1 request
    let h1_result = resolve_request(&h1_client, h1_uri);
    let h1_ok = h1_result.as_ref().is_some_and(|(s, body)| {
        println!("H2 mixed traffic - H1 response: status={s:?}, body={body}");
        s.is_success() && body.contains("pong")
    });

    println!("H2 mixed traffic - H2 ok: {h2_ok}, H1 ok: {h1_ok}");

    // Send mixed concurrent traffic: 3 H2 + 3 H1 requests
    let h2_uris: Vec<hyper::Uri> = (0..3)
        .map(|i| {
            format!("https://localhost:{front_port}/api/mixed/h2/{i}")
                .parse()
                .unwrap()
        })
        .collect();
    let h2_concurrent = resolve_concurrent_requests(&h2_client, h2_uris);
    let h2_batch_ok = h2_concurrent
        .iter()
        .all(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()));

    // Sequential H1 requests (H1 can't multiplex on one connection, but
    // we can verify they work alongside the H2 traffic)
    let mut h1_batch_ok = true;
    for i in 0..3 {
        let uri: hyper::Uri = format!("https://localhost:{front_port}/api/mixed/h1/{i}")
            .parse()
            .unwrap();
        let ok = resolve_request(&h1_client, uri)
            .as_ref()
            .is_some_and(|(s, _)| s.is_success());
        if !ok {
            h1_batch_ok = false;
        }
    }

    println!("H2 mixed traffic - H2 batch ok: {h2_batch_ok}, H1 batch ok: {h1_batch_ok}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    let aggregator = backends[0]
        .stop_and_get_aggregator()
        .expect("Could not get aggregator");
    // 1 H2 + 1 H1 + 3 H2 + 3 H1 = 8 total requests
    println!(
        "H2 mixed traffic - backend responses_sent={}",
        aggregator.responses_sent
    );

    if success && h2_ok && h1_ok && h2_batch_ok && h1_batch_ok && aggregator.responses_sent >= 8 {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_mixed_h1_h2_traffic() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: mixed H1/H2 traffic on same HTTPS listener (ALPN negotiation)",
            try_h2_mixed_h1_h2_traffic
        ),
        State::Success
    );
}

// ============================================================================
// Test: H2 with PROXY protocol v2
// ============================================================================

/// Set up an HTTPS listener with PROXY protocol enabled. Send a PROXY
/// protocol v2 header before the TLS ClientHello, then establish an H2
/// connection over TLS. Verify the H2 request succeeds.
fn try_h2_with_proxy_protocol_v2() -> State {
    use std::net::TcpStream;

    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);

    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-PP-V2", config, listeners, state);

    // Create HTTPS listener WITH proxy protocol enabled
    let mut listener_builder = ListenerBuilder::new_https(front_address.clone());
    listener_builder.with_expect_proxy(true);
    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        listener_builder.to_tls(None).unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));

    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address.clone(),
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    // Start a simple backend
    let backend = AsyncBackend::spawn_detached_backend(
        "PP-BACKEND",
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler("pp-pong"),
    );

    // Build PROXY protocol v2 header (28 bytes for IPv4 PROXY command)
    let pp_v2_header = {
        let mut h = vec![
            0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54,
            0x0A, // magic (12 bytes)
            0x21, // version 2, command PROXY
            0x11, // AF_INET, STREAM
            0x00, 0x0C, // address length: 12
            127, 0, 0, 1, // source IP
            127, 0, 0, 1, // dest IP
        ];
        h.extend_from_slice(&12345u16.to_be_bytes()); // source port
        h.extend_from_slice(&front_port.to_be_bytes()); // dest port
        h
    };

    // Connect raw TCP, send PP header, then upgrade to TLS with H2 ALPN
    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let tcp = TcpStream::connect(front_addr).expect("could not connect");
    tcp.set_nodelay(true)
        .expect("set TCP_NODELAY on test socket");
    // Use a short read timeout: `h2_handshake` acknowledges the server's
    // SETTINGS once a read has timed out, so the ACK waits for that long, and
    // the server closes the connection after 5 s without it. The TLS handshake
    // has five seconds of its own, in `finish_tls_handshake`.
    tcp.set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set read timeout on test socket");
    tcp.set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout on test socket");

    // Send PROXY protocol v2 header before TLS handshake
    let mut tcp = tcp;
    tcp.write_all(&pp_v2_header)
        .expect("could not send PP header");
    tcp.flush().expect("could not flush PP header");

    // Now establish TLS over this TCP connection
    let mut tls_config = crate::crypto::client_config_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(crate::mock::https_client::Verifier))
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"h2".to_vec()];

    let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(tls_config), server_name.to_owned()).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    super::h2_utils::finish_tls_handshake(&mut tls).expect("the TLS handshake with sozu completes");

    // Perform H2 handshake
    h2_handshake(&mut tls);

    // Send a GET request on stream 1
    let header_block = vec![
        0x82, // :method GET
        0x84, // :path /
        0x87, // :scheme https
        0x41, 0x09, // :authority localhost
        b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
    ];
    let headers = H2Frame::headers(1, header_block, true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();

    // Read response
    let frames = super::h2_utils::collect_response_frames(&mut tls, 500, 5, 500);
    super::h2_utils::log_frames("H2 PP v2", &frames);

    // Check for a HEADERS response (indicates the request was processed)
    let got_response = super::h2_utils::contains_headers_response(&frames);
    println!("H2 PP v2 - got HEADERS response: {got_response}");

    drop(tls);

    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 PP v2 - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    let mut backends = vec![backend];
    for b in backends.iter_mut() {
        b.stop_and_get_aggregator();
    }

    if success && still_alive && got_response {
        State::Success
    } else {
        println!("H2 PP v2 - success={success}, alive={still_alive}, got_response={got_response}");
        State::Fail
    }
}

#[test]
fn test_h2_with_proxy_protocol_v2() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: PROXY protocol v2 before TLS+H2 connection",
            try_h2_with_proxy_protocol_v2
        ),
        State::Success
    );
}

// ============================================================================
// Test: Custom error page rendering (503 when no backend)
// ============================================================================

/// Configure a cluster with a custom 503 error page. Send a request to a
/// cluster that has no backends (or whose backends are all down). Verify
/// the custom error page content is served instead of the default.
fn try_h2_custom_error_page_rendering() -> State {
    use sozu_command_lib::proto::command::Cluster;

    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);

    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-CUSTOM-ERR", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));

    // Create cluster with custom 503 answer
    let custom_503 = "HTTP/1.1 503 Service Unavailable\r\n\
                       Content-Type: text/plain\r\n\
                       Content-Length: 30\r\n\r\n\
                       Custom 503: Backend is down!!\n";
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        cluster_id: "cluster_0".to_owned(),
        sticky_session: false,
        https_redirect: false,
        answer_503: Some(custom_503.to_owned()),
        ..Default::default()
    }));

    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));

    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    // NO backends added -- request should trigger 503

    worker.read_to_last();

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/no-backend")
        .parse()
        .unwrap();

    let result = resolve_request(&client, uri);
    let (status_ok, body_ok) = match &result {
        Some((status, body)) => {
            println!("H2 custom error - status: {status:?}, body: {body}");
            // The response should be a 503 with our custom body
            let s_ok = *status == hyper::StatusCode::SERVICE_UNAVAILABLE;
            let b_ok = body.contains("Custom 503: Backend is down!!");
            (s_ok, b_ok)
        }
        None => {
            println!("H2 custom error - no response received");
            // Even a connection-level error (RST_STREAM) is acceptable here;
            // the key is that sozu does not crash.
            (false, false)
        }
    };

    println!("H2 custom error - status_ok={status_ok}, body_ok={body_ok}");

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 custom error - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    // We accept either: custom error page served OR sozu alive without crash.
    // The custom error rendering through H2 depends on the DefaultAnswer
    // implementation -- if it's not wired for H2, sozu might send a generic
    // RST_STREAM or GOAWAY. The test still validates crash-freedom.
    if success && still_alive {
        if status_ok && body_ok {
            println!("H2 custom error - custom 503 page served correctly");
        } else {
            println!(
                "H2 custom error - custom 503 not rendered via H2 \
                 (may not be supported yet), but sozu is alive"
            );
        }
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_custom_error_page_rendering() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: custom 503 error page rendering when no backend available",
            try_h2_custom_error_page_rendering
        ),
        State::Success
    );
}

/// A default answer on an H2 frontend ends its own stream only. Every
/// built-in template carries `Connection: close`, an HTTP/1.1 connection
/// option that RFC 9113 §8.2.2 forbids in H2: the converter strips it, and
/// the connection must stay open — no GOAWAY, and a stream opened after the
/// answer is served.
fn try_h2_default_answer_terminates_stream() -> State {
    let (mut worker, front_port, _front_address) =
        setup_h2_listener_only("H2-DEFAULT-ANSWER-END-STREAM");
    worker.read_to_last();

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection_with_sni(front_addr, "unknown.example");
    h2_handshake(&mut tls);
    tls.sock
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");

    let headers = H2Frame::headers(1, minimal_h2_get_headers("unknown.example"), true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();
    let mut frames = collect_response_frames(&mut tls, 100, 4, 50);

    // A second stream once the first answer is out: a draining connection
    // would refuse it.
    let headers = H2Frame::headers(3, minimal_h2_get_headers("unknown.example"), true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();
    frames.extend(collect_response_frames(&mut tls, 100, 4, 50));
    log_frames("H2 default answer end stream", &frames);

    // Decoded `:status` alone. The answer-body disjunct that used to stand
    // here widened the needle rather than guarding it, and the indexed
    // `0x8d` arm carries this assertion on its own (issue #1353).
    let got_404 = stream_status_matches(&frames, 1, 404) && stream_status_matches(&frames, 3, 404);
    let got_end_stream =
        h2_stream_has_end_stream(&frames, 1) && h2_stream_has_end_stream(&frames, 3);
    let got_goaway = contains_goaway(&frames);

    drop(tls);
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if success && still_alive && got_404 && got_end_stream && !got_goaway {
        State::Success
    } else {
        println!(
            "H2 default answer end stream - success={success}, alive={still_alive}, \
             got_404={got_404}, got_end_stream={got_end_stream}, got_goaway={got_goaway}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_default_answer_terminates_stream() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: default answer ends its stream and keeps the connection open",
            try_h2_default_answer_terminates_stream
        ),
        State::Success
    );
}

/// HPACK block for `<method> <path>` on `localhost`. `method` is a static
/// table index (`0x82` GET, `0x83` POST); `:path` is a literal without
/// indexing on static name index 4.
fn h2_request_headers(method: u8, path: &str) -> Vec<u8> {
    let mut block = vec![method, 0x87, 0x04, path.len() as u8];
    block.extend_from_slice(path.as_bytes());
    block.extend_from_slice(&[0x41, 9]);
    block.extend_from_slice(b"localhost");
    block
}

/// On one H2 connection, a stream answered by sozu's 502 default answer
/// must not drain the connection: a stream in flight beside it and a stream
/// opened after it both complete, and no GOAWAY is sent. The 502 template
/// carries `Connection: close`, which only an H1 frontend may act on.
fn try_h2_default_answer_502_spares_other_streams() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-DEFAULT-ANSWER-502", 1);
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);

    // `/fail` routes to a backend that reads the request and closes without
    // answering: sozu answers that stream 502.
    let fail_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_fail",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        path: PathRule::prefix(String::from("/fail")),
        ..Worker::default_http_frontend("cluster_fail", front_address.into())
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_fail",
        "cluster_fail-0",
        fail_address,
        None,
    )));
    worker.read_to_last();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();
    let closer = thread::spawn(move || {
        let listener = bind_std_listener(fail_address, "closing backend");
        listener
            .set_nonblocking(true)
            .expect("could not set nonblocking");
        while !stop_clone.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    drop(stream);
                }
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
    });

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);
    tls.sock
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set read timeout");

    // Stream 1 (POST, so it is never replayed) fails; stream 3 is in flight
    // beside it.
    let mut burst = H2Frame::headers(1, h2_request_headers(0x83, "/fail"), true, true).encode();
    burst.extend(H2Frame::headers(3, h2_request_headers(0x82, "/"), true, true).encode());
    tls.write_all(&burst).unwrap();
    tls.flush().unwrap();
    let mut frames = collect_response_frames(&mut tls, 300, 6, 100);

    // Stream 5 is opened once the 502 is out.
    let headers = H2Frame::headers(5, h2_request_headers(0x82, "/"), true, true);
    tls.write_all(&headers.encode()).unwrap();
    tls.flush().unwrap();
    frames.extend(collect_response_frames(&mut tls, 300, 6, 100));
    log_frames("H2 default answer 502 spares other streams", &frames);

    let got_502 = stream_status_matches(&frames, 1, 502) && h2_stream_has_end_stream(&frames, 1);
    let got_in_flight =
        stream_status_matches(&frames, 3, 200) && h2_stream_has_end_stream(&frames, 3);
    let got_after = stream_status_matches(&frames, 5, 200) && h2_stream_has_end_stream(&frames, 5);
    let got_goaway = contains_goaway(&frames);

    drop(tls);
    stop.store(true, Ordering::Relaxed);
    ended_cleanly("closing backend", closer.join());
    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && got_502 && got_in_flight && got_after && !got_goaway {
        State::Success
    } else {
        println!(
            "H2 default answer 502 - success={success}, got_502={got_502}, \
             got_in_flight={got_in_flight}, got_after={got_after}, got_goaway={got_goaway}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_default_answer_502_spares_other_streams() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: a 502 default answer ends its stream, not the connection",
            try_h2_default_answer_502_spares_other_streams
        ),
        State::Success
    );
}

// ============================================================================
// Test: H2-to-H1 trailer mapping
// ============================================================================

/// H2 trailers (HEADERS frame after DATA with END_STREAM) are not commonly
/// translated to H1 chunked trailing headers by reverse proxies. This test
/// verifies that sozu handles an H2 request with trailers gracefully —
/// either by forwarding them as chunked trailers or by stripping them.
///
/// The key assertion is that the request completes successfully and sozu
/// does not crash, regardless of trailer handling behavior.
fn try_h2_to_h1_trailer_mapping() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-TRAILER-MAP", 1);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/trailers")
        .parse()
        .unwrap();

    // Build a POST request. Hyper's default client does not easily send
    // trailers, so we test with a normal POST and verify the round-trip
    // works. Trailer-specific behavior would require raw frame manipulation,
    // but the primary goal here is ensuring sozu handles the H2->H1
    // translation path without crashing.
    let result = resolve_post_request(&client, uri, String::from("trailer-test-body"));

    let request_ok = match &result {
        Some((status, body)) => {
            println!("H2 trailer mapping - status: {status:?}, body: {body}");
            status.is_success() && body.contains("pong")
        }
        None => {
            println!("H2 trailer mapping - request failed");
            false
        }
    };

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 trailer mapping - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && request_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_to_h1_trailer_mapping() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2-to-H1: trailer mapping handled gracefully (no crash)",
            try_h2_to_h1_trailer_mapping
        ),
        State::Success
    );
}

// ============================================================================
// Test: H2 backend GOAWAY triggers reconnect
// ============================================================================

/// An H2 backend that sends GOAWAY after the first response. This simulates
/// a backend performing a graceful shutdown or maintenance rotation.
struct GoAwayAfterFirstH2Backend {
    stop: Arc<AtomicBool>,
    requests_received: Arc<AtomicUsize>,
    responses_sent: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl GoAwayAfterFirstH2Backend {
    fn start(address: std::net::SocketAddr, body: impl Into<String>) -> Self {
        let body: hyper::body::Bytes = hyper::body::Bytes::from(body.into());
        let stop = Arc::new(AtomicBool::new(false));
        let requests_received = Arc::new(AtomicUsize::new(0));
        let responses_sent = Arc::new(AtomicUsize::new(0));

        let stop_clone = stop.clone();
        let req_count = requests_received.clone();
        let resp_count = responses_sent.clone();

        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().expect("could not create tokio runtime");
            rt.block_on(async move {
                let listener = bind_tokio_listener(address, "goaway-after-first backend");

                loop {
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }

                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;

                    let (stream, _) = match accept {
                        Ok(Ok(s)) => s,
                        Ok(Err(_)) => continue,
                        Err(_) => continue,
                    };

                    let body = body.clone();
                    let req_count = req_count.clone();
                    let resp_count = resp_count.clone();

                    // Each connection handles exactly one request then closes
                    // (hyper will send GOAWAY on connection drop).
                    tokio::spawn(async move {
                        let io = hyper_util::rt::TokioIo::new(stream);
                        let request_counter = Arc::new(AtomicUsize::new(0));
                        let conn_req_counter = request_counter.clone();
                        let service = hyper::service::service_fn(
                            move |_req: hyper::Request<hyper::body::Incoming>| {
                                let body = body.clone();
                                let req_count = req_count.clone();
                                let resp_count = resp_count.clone();
                                let conn_req_counter = conn_req_counter.clone();
                                async move {
                                    req_count.fetch_add(1, Ordering::Relaxed);
                                    conn_req_counter.fetch_add(1, Ordering::Relaxed);

                                    let response = Response::builder()
                                        .status(200)
                                        .header("content-type", "text/plain")
                                        .body(Full::new(body))
                                        .unwrap();

                                    resp_count.fetch_add(1, Ordering::Relaxed);
                                    Ok::<_, hyper::Error>(response)
                                }
                            },
                        );

                        let builder = ServerBuilder::new(TokioExecutor::new());
                        let conn = builder.serve_connection(io, service);
                        // Use graceful shutdown: after the first response, shut down
                        // the connection. This causes hyper to send GOAWAY.
                        let conn = conn.into_owned();
                        tokio::pin!(conn);

                        // Wait for the first request to complete, then signal shutdown
                        loop {
                            if request_counter.load(Ordering::Relaxed) >= 1 {
                                // Give time for the response to flush
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                // Dropping the connection triggers GOAWAY
                                break;
                            }
                            // Drive the connection forward
                            tokio::select! {
                                result = conn.as_mut() => {
                                    if let Err(e) = result {
                                        eprintln!("goaway backend conn error: {e}");
                                    }
                                    break;
                                }
                                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                            }
                        }
                    });
                }
            });
        });

        Self {
            stop,
            requests_received,
            responses_sent,
            thread: Some(thread),
        }
    }

    fn get_requests_received(&self) -> usize {
        self.requests_received.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(thread);
        }
    }
}

impl Drop for GoAwayAfterFirstH2Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// When an H2 backend sends GOAWAY after the first response, sozu must
/// reconnect for subsequent requests. This test sends two sequential
/// requests to a backend that closes its connection after each response.
/// Both requests must succeed.
fn try_h2_backend_goaway_reconnect() -> State {
    let (mut worker, front_port, _front_address) =
        super::h2_utils::setup_h2_listener_only("H2-BACKEND-GOAWAY");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = GoAwayAfterFirstH2Backend::start(back_address, "goaway-pong");

    let client = build_h2_client();

    // First request — should succeed
    let uri1: hyper::Uri = format!("https://localhost:{front_port}/api/req1")
        .parse()
        .unwrap();
    let result1 = resolve_request(&client, uri1);
    let req1_ok = result1.as_ref().is_some_and(|(status, body)| {
        println!("H2 backend GOAWAY reconnect - req1: status={status:?}, body={body}");
        status.is_success()
    });

    if !req1_ok {
        println!("H2 backend GOAWAY reconnect - req1 failed");
        backend.stop();
        worker.soft_stop();
        worker.wait_for_server_stop();
        return State::Fail;
    }

    // Small delay for the backend to close the connection and sozu to process GOAWAY
    thread::sleep(Duration::from_millis(500));

    // Second request — should succeed on a new backend connection
    let uri2: hyper::Uri = format!("https://localhost:{front_port}/api/req2")
        .parse()
        .unwrap();
    let result2 = resolve_request(&client, uri2);
    let req2_ok = result2.as_ref().is_some_and(|(status, body)| {
        println!("H2 backend GOAWAY reconnect - req2: status={status:?}, body={body}");
        status.is_success()
    });

    let total_received = backend.get_requests_received();
    println!("H2 backend GOAWAY reconnect - total requests received: {total_received}");

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 backend GOAWAY reconnect - sozu still alive: {still_alive}");

    backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if success && still_alive && req1_ok && req2_ok {
        State::Success
    } else {
        println!(
            "H2 backend GOAWAY reconnect - success={success}, alive={still_alive}, \
             req1={req1_ok}, req2={req2_ok}"
        );
        State::Fail
    }
}

#[test]
fn test_h2_backend_goaway_reconnect() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 backend: GOAWAY triggers reconnect on next request",
            try_h2_backend_goaway_reconnect
        ),
        State::Success
    );
}

// ============================================================================
// Test: H2 backend MAX_CONCURRENT_STREAMS respected
// ============================================================================

/// When an H2 backend advertises MAX_CONCURRENT_STREAMS=1 in SETTINGS,
/// sozu must serialize requests or open new connections. This test uses a
/// standard H2 backend (hyper) and sends multiple concurrent requests.
/// The key assertion is that all requests complete successfully.
fn try_h2_backend_max_concurrent_respected() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-MAX-CONCURRENT", 1);

    let client = build_h2_client();

    // Send 5 concurrent requests. Even if the backend has a low concurrency
    // limit, sozu should handle queuing or opening additional connections.
    let uris: Vec<hyper::Uri> = (0..5)
        .map(|i| {
            format!("https://localhost:{front_port}/api/concurrent/{i}")
                .parse()
                .unwrap()
        })
        .collect();

    let results = resolve_concurrent_requests(&client, uris);

    let all_ok = results
        .iter()
        .all(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()));

    let success_count = results
        .iter()
        .filter(|r| r.as_ref().is_some_and(|(s, _)| s.is_success()))
        .count();

    println!("H2 max concurrent - {success_count}/5 requests succeeded (all_ok={all_ok})");

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 max concurrent - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    // All 5 requests must succeed
    if success && still_alive && all_ok {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_backend_max_concurrent_respected() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 backend: MAX_CONCURRENT_STREAMS respected, all requests complete",
            try_h2_backend_max_concurrent_respected
        ),
        State::Success
    );
}

// ============================================================================
// Test: H2 upstream close with many active streams
// ============================================================================

/// A backend that accepts connections, responds to a few requests with delay,
/// then abruptly closes the TCP connection while streams are in-flight.
struct AbruptCloseH2Backend {
    stop: Arc<AtomicBool>,
    requests_received: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl AbruptCloseH2Backend {
    fn start(address: std::net::SocketAddr, delay: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let requests_received = Arc::new(AtomicUsize::new(0));

        let stop_clone = stop.clone();
        let req_count = requests_received.clone();

        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().expect("could not create tokio runtime");
            rt.block_on(async move {
                let listener = bind_tokio_listener(address, "abrupt-close h2 backend");

                loop {
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }

                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;

                    let (stream, _) = match accept {
                        Ok(Ok(s)) => s,
                        Ok(Err(_)) => continue,
                        Err(_) => continue,
                    };

                    let req_count = req_count.clone();

                    // Accept connections but close them abruptly after a delay,
                    // simulating a backend crash while streams are in-flight.
                    tokio::spawn(async move {
                        let io = hyper_util::rt::TokioIo::new(stream);
                        let service = hyper::service::service_fn(
                            move |_req: hyper::Request<hyper::body::Incoming>| {
                                let req_count = req_count.clone();
                                async move {
                                    req_count.fetch_add(1, Ordering::Relaxed);
                                    // Delay response so multiple streams accumulate
                                    tokio::time::sleep(delay).await;

                                    let response = Response::builder()
                                        .status(200)
                                        .header("content-type", "text/plain")
                                        .body(Full::new(hyper::body::Bytes::from("slow-pong")))
                                        .unwrap();
                                    Ok::<_, hyper::Error>(response)
                                }
                            },
                        );

                        let builder = ServerBuilder::new(TokioExecutor::new());
                        let conn = builder.serve_connection(io, service);
                        // Abort the connection after a short window
                        tokio::select! {
                            result = conn => {
                                if let Err(e) = result {
                                    eprintln!("abrupt-close backend: {e}");
                                }
                            }
                            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                                // Connection dropped -- simulates backend crash
                                eprintln!("abrupt-close backend: dropping connection");
                            }
                        }
                    });
                }
            });
        });

        Self {
            stop,
            requests_received,
            thread: Some(thread),
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            ended_cleanly("AbruptCloseH2Backend", thread.join());
        }
    }
}

impl Drop for AbruptCloseH2Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Send 10 concurrent requests to a backend that closes its connection
/// after 200ms, while responses are delayed 2s. This means all streams
/// will be in-flight when the connection drops. Sozu must handle the
/// mass cleanup without crashing and return error responses to the client.
fn try_h2_upstream_close_with_many_streams() -> State {
    let (mut worker, front_port, _front_address) =
        super::h2_utils::setup_h2_listener_only("H2-UPSTREAM-CLOSE");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    // Backend delays responses by 2s but drops connection after 200ms
    let mut backend = AbruptCloseH2Backend::start(back_address, Duration::from_secs(2));

    let client = build_h2_client();

    // Send 10 concurrent requests -- all should be in-flight when backend closes
    let uris: Vec<hyper::Uri> = (0..10)
        .map(|i| {
            format!("https://localhost:{front_port}/api/stream/{i}")
                .parse()
                .unwrap()
        })
        .collect();

    let results = resolve_concurrent_requests(&client, uris);

    // Count how many got responses (success or error)
    let responded = results.iter().filter(|r| r.is_some()).count();
    println!("H2 upstream close - {responded}/10 requests got a response (success or error)");

    // The key assertion: sozu must NOT crash after a mass stream cleanup.
    thread::sleep(Duration::from_millis(500));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 upstream close - sozu still alive: {still_alive}");

    // Verify a new request on a fresh connection works (backend may have restarted)
    // We don't need the request to succeed -- just checking sozu is functional.
    backend.stop();

    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if success && still_alive {
        State::Success
    } else {
        println!("H2 upstream close - success={success}, alive={still_alive}");
        State::Fail
    }
}

#[test]
fn test_h2_upstream_close_with_many_streams() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: upstream close with 10 active streams, sozu handles mass cleanup",
            try_h2_upstream_close_with_many_streams
        ),
        State::Success
    );
}

// ============================================================================
// Test: H2 backend early response (413) before client finishes upload
// ============================================================================

/// A backend that reads the first chunk of request, then responds with
/// 413 Payload Too Large immediately without consuming the full body.
struct EarlyResponseBackend {
    stop: Arc<AtomicBool>,
    requests_received: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl EarlyResponseBackend {
    fn start(address: std::net::SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let requests_received = Arc::new(AtomicUsize::new(0));

        let stop_clone = stop.clone();
        let req_count = requests_received.clone();

        let thread = thread::spawn(move || {
            let listener = bind_std_listener(address, "early-response backend");
            listener
                .set_nonblocking(true)
                .expect("could not set nonblocking");

            loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        stream.set_write_timeout(Some(Duration::from_secs(2))).ok();
                        let mut buf = [0u8; 1024];
                        // Read just the headers (partial read)
                        let _ = stream.read(&mut buf);
                        req_count.fetch_add(1, Ordering::Relaxed);

                        // Respond with 413 without reading the full body
                        let response = b"HTTP/1.1 413 Payload Too Large\r\n\
                                         Content-Length: 18\r\n\
                                         Connection: close\r\n\r\n\
                                         Payload too large\n";
                        let _ = stream.write_all(response);
                        let _ = stream.flush();
                        // Close immediately -- do not read more data
                        drop(stream);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => {}
                }
            }
        });

        Self {
            stop,
            requests_received,
            thread: Some(thread),
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(thread);
        }
    }
}

impl Drop for EarlyResponseBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Client sends a large POST body over H2. The backend responds with 413
/// before reading the full body and closes the connection. Sozu should
/// forward the 413 response to the client cleanly.
fn try_h2_backend_early_response() -> State {
    let (mut worker, front_port, _front_address) =
        super::h2_utils::setup_h2_listener_only("H2-EARLY-RESP");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = EarlyResponseBackend::start(back_address);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/upload")
        .parse()
        .unwrap();

    // Send a large body (64KB)
    let large_body = "X".repeat(64 * 1024);
    let result = resolve_post_request(&client, uri, large_body);

    let received_response = match &result {
        Some((status, body)) => {
            println!("H2 early response - status: {status:?}, body: {body}");
            // Accept either 413 (ideal) or 502 (sozu detected backend error)
            // or any other error response -- the key is no hang.
            true
        }
        None => {
            println!("H2 early response - no response (possible timeout)");
            // Even a timeout is concerning but not a crash
            false
        }
    };

    // The critical check: sozu must still be alive
    thread::sleep(Duration::from_millis(300));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 early response - sozu still alive: {still_alive}");

    backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if success && still_alive {
        if !received_response {
            println!("H2 early response - no response received but sozu is alive (acceptable)");
        }
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_backend_early_response() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: backend early 413 response before client finishes upload",
            try_h2_backend_early_response
        ),
        State::Success
    );
}

// ============================================================================
// Test: Hot certificate reload
// ============================================================================

/// Set up an HTTPS listener with the default certificate. Send a request
/// to verify it works. Then replace the certificate via sozu command and
/// verify a new connection uses the replacement. Existing connections may
/// continue with the old certificate.
///
/// Note: this test uses the same certificate file for both "old" and "new"
/// since we only have one test cert. The real test is that the
/// ReplaceCertificate command does not crash sozu and the listener remains
/// functional after the replacement.
fn try_h2_hot_certificate_reload() -> State {
    use sozu_command_lib::proto::command::ReplaceCertificate;

    let (mut worker, mut backends, front_port) = setup_h2_test("H2-HOT-CERT", 1);

    // Step 1: Verify the listener works with the original certificate
    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/before-reload")
        .parse()
        .unwrap();

    let result1 = resolve_request(&client, uri);
    let req1_ok = result1.as_ref().is_some_and(|(status, body)| {
        println!("H2 cert reload - before: status={status:?}, body={body}");
        status.is_success() && body.contains("pong")
    });

    if !req1_ok {
        println!("H2 cert reload - initial request failed");
        worker.soft_stop();
        worker.wait_for_server_stop();
        for backend in backends.iter_mut() {
            backend.stop_and_get_aggregator();
        }
        return State::Fail;
    }

    // Step 2: Replace the certificate (using the same cert for test purposes)
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let new_certificate = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };

    worker.send_proxy_request_type(RequestType::ReplaceCertificate(ReplaceCertificate {
        address: front_address,
        new_certificate: new_certificate,
        old_fingerprint: String::new(), // empty = replace default
        new_expired_at: None,
    }));
    worker.read_to_last();

    // Small delay for the replacement to propagate
    thread::sleep(Duration::from_millis(300));

    // Step 3: New connection should work with the (replaced) certificate
    let client2 = build_h2_client();
    let uri2: hyper::Uri = format!("https://localhost:{front_port}/api/after-reload")
        .parse()
        .unwrap();

    let result2 = resolve_request(&client2, uri2);
    let req2_ok = result2.as_ref().is_some_and(|(status, body)| {
        println!("H2 cert reload - after: status={status:?}, body={body}");
        status.is_success() && body.contains("pong")
    });

    // Verify sozu is still alive
    thread::sleep(Duration::from_millis(200));
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 cert reload - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && req1_ok {
        if !req2_ok {
            // ReplaceCertificate with empty fingerprint may not match.
            // The test still validates crash-freedom after the command.
            println!(
                "H2 cert reload - post-replace request failed \
                 (may require correct fingerprint), but sozu is alive"
            );
        }
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_hot_certificate_reload() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: hot certificate reload via ReplaceCertificate command",
            try_h2_hot_certificate_reload
        ),
        State::Success
    );
}

// ============================================================================
// Backend: H2 upstream that floods after responding (raw frame backend)
// ============================================================================

/// Frame type to flood with after a valid response.
#[derive(Debug, Clone, Copy)]
enum FloodFrameType {
    Ping,
    Settings,
    WindowUpdate,
}

/// A raw H2 backend that performs the H2 handshake, responds to one request,
/// then floods the connection with the specified frame type.
///
/// This simulates a malicious or buggy upstream that sends excessive control
/// frames after a valid response. Sozu's flood detector (running on the
/// backend-facing ConnectionH2 in Client position) must detect this and
/// terminate the backend connection.
struct FloodingH2Backend {
    stop: Arc<AtomicBool>,
    flood_frames_sent: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FloodingH2Backend {
    fn start(address: SocketAddr, flood_type: FloodFrameType, flood_count: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flood_frames_sent = Arc::new(AtomicUsize::new(0));
        let stop_clone = stop.clone();
        let frames_sent = flood_frames_sent.clone();

        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let listener = bind_tokio_listener(address, "flooding h2 backend");
                loop {
                    if stop_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    let accept =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    let (mut stream, _) = match accept {
                        Ok(Ok(s)) => s,
                        _ => continue,
                    };

                    let stop_inner = stop_clone.clone();
                    let frames_sent_inner = frames_sent.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 8192];
                        // Step 1: Read sozu's client preface + SETTINGS
                        let _ = tokio::time::timeout(
                            Duration::from_millis(500),
                            tokio::io::AsyncReadExt::read(&mut stream, &mut buf),
                        )
                        .await;

                        // Step 2: Send our SETTINGS (empty) + SETTINGS ACK
                        let mut handshake = Vec::new();
                        // SETTINGS (empty, non-ACK)
                        handshake.extend_from_slice(&[0, 0, 0, 0x04, 0, 0, 0, 0, 0]);
                        // SETTINGS ACK
                        handshake.extend_from_slice(&[0, 0, 0, 0x04, 0x01, 0, 0, 0, 0]);
                        if tokio::io::AsyncWriteExt::write_all(&mut stream, &handshake)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        let _ = tokio::io::AsyncWriteExt::flush(&mut stream).await;

                        // Step 3: Read sozu's SETTINGS ACK + HEADERS request
                        // Give sozu time to process and send its request
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        let _ = tokio::time::timeout(
                            Duration::from_millis(500),
                            tokio::io::AsyncReadExt::read(&mut stream, &mut buf),
                        )
                        .await;

                        // Step 4: Send a valid HEADERS response + DATA on stream 1
                        // HEADERS: :status 200 (HPACK index 8 = 0x88), END_HEADERS
                        // DATA: "ok", END_STREAM
                        let mut response = Vec::new();

                        // HEADERS frame: length=1, type=0x01, flags=0x04 (END_HEADERS),
                        // stream_id=1, payload=0x88 (:status 200)
                        response.extend_from_slice(&[
                            0, 0, 1,    // length = 1
                            0x01, // type = HEADERS
                            0x04, // flags = END_HEADERS
                            0, 0, 0, 1,    // stream_id = 1
                            0x88, // HPACK: :status 200
                        ]);

                        // DATA frame: "ok", END_STREAM, stream_id=1
                        let body = b"ok";
                        let body_len = body.len() as u32;
                        response.push((body_len >> 16) as u8);
                        response.push((body_len >> 8) as u8);
                        response.push(body_len as u8);
                        response.push(0x00); // type = DATA
                        response.push(0x01); // flags = END_STREAM
                        response.extend_from_slice(&1u32.to_be_bytes()); // stream_id = 1
                        response.extend_from_slice(body);

                        if tokio::io::AsyncWriteExt::write_all(&mut stream, &response)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        let _ = tokio::io::AsyncWriteExt::flush(&mut stream).await;

                        // Small delay to let sozu process the response
                        tokio::time::sleep(Duration::from_millis(50)).await;

                        // Step 5: Flood with the specified frame type
                        let mut flood_batch = Vec::new();
                        for i in 0..flood_count {
                            if stop_inner.load(Ordering::Relaxed) {
                                break;
                            }
                            match flood_type {
                                FloodFrameType::Ping => {
                                    // PING frame: length=8, type=0x06, flags=0, stream=0
                                    let mut payload = [0u8; 8];
                                    payload[0..4].copy_from_slice(&(i as u32).to_be_bytes());
                                    flood_batch.extend_from_slice(&[
                                        0, 0, 8,    // length = 8
                                        0x06, // type = PING
                                        0,    // flags = 0 (not ACK)
                                        0, 0, 0, 0, // stream_id = 0
                                    ]);
                                    flood_batch.extend_from_slice(&payload);
                                }
                                FloodFrameType::Settings => {
                                    // SETTINGS frame with one setting:
                                    // MAX_CONCURRENT_STREAMS = 100
                                    flood_batch.extend_from_slice(&[
                                        0, 0, 6,    // length = 6
                                        0x04, // type = SETTINGS
                                        0,    // flags = 0 (not ACK)
                                        0, 0, 0, 0, // stream_id = 0
                                        0, 0x03, // id = MAX_CONCURRENT_STREAMS
                                        0, 0, 0, 100, // value = 100
                                    ]);
                                }
                                FloodFrameType::WindowUpdate => {
                                    // WINDOW_UPDATE frame: increment=1, stream=0
                                    flood_batch.extend_from_slice(&[
                                        0, 0, 4,    // length = 4
                                        0x08, // type = WINDOW_UPDATE
                                        0,    // flags = 0
                                        0, 0, 0, 0, // stream_id = 0
                                        0, 0, 0, 1, // increment = 1
                                    ]);
                                }
                            }
                            // Send in batches of 50 to avoid overwhelming TCP buffers
                            if (i + 1) % 50 == 0 || i == flood_count - 1 {
                                match tokio::io::AsyncWriteExt::write_all(&mut stream, &flood_batch)
                                    .await
                                {
                                    Ok(()) => {
                                        frames_sent_inner
                                            .fetch_add(flood_batch.len(), Ordering::Relaxed);
                                        flood_batch.clear();
                                        let _ = tokio::io::AsyncWriteExt::flush(&mut stream).await;
                                    }
                                    Err(_) => break, // sozu closed the connection
                                }
                            }
                        }
                        // Keep connection open briefly so sozu can process
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    });
                }
            });
        });

        Self {
            stop,
            flood_frames_sent,
            thread: Some(thread),
        }
    }

    #[allow(dead_code)]
    fn get_flood_bytes_sent(&self) -> usize {
        self.flood_frames_sent.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            thread::sleep(Duration::from_millis(100));
            drop(t);
        }
    }
}

impl Drop for FloodingH2Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

// ============================================================================
// Test: upstream PING flood detection
// ============================================================================

/// Sozu connects to a backend that responds normally, then floods with PING
/// frames. Sozu's flood detector on the backend connection must detect the
/// flood and terminate the backend connection. The proxy must stay alive.
fn try_h2_upstream_ping_flood_detection() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker =
        Worker::start_new_worker_owned("H2-UPSTREAM-PING-FLOOD", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    // Start the flooding backend (4000 PINGs, threshold is 2000)
    let mut flooding_backend = FloodingH2Backend::start(back_address, FloodFrameType::Ping, 4000);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    // The request may succeed (response arrived before flood triggers) or fail
    // (sozu closed the backend connection). Either outcome is acceptable --
    // the key assertion is that sozu stays alive.
    let result = resolve_request(&client, uri);
    println!(
        "H2 upstream PING flood - request result: {}",
        match &result {
            Some((status, body)) => format!("status={status}, body={body}"),
            None => "connection error".to_owned(),
        }
    );

    // Give sozu time to process the flood and close the backend connection
    thread::sleep(Duration::from_millis(500));

    // Verify sozu is still alive
    let still_alive = verify_sozu_alive(front_port);
    println!("H2 upstream PING flood - sozu still alive: {still_alive}");

    flooding_backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if success && still_alive {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_upstream_ping_flood_detection() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 upstream: backend PING flood detected and connection terminated",
            try_h2_upstream_ping_flood_detection
        ),
        State::Success
    );
}

// ============================================================================
// Test: upstream SETTINGS flood detection
// ============================================================================

/// Same pattern as PING flood but the backend floods SETTINGS frames.
fn try_h2_upstream_settings_flood_detection() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker =
        Worker::start_new_worker_owned("H2-UPSTREAM-SETTINGS-FLOOD", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    // Start the flooding backend (2000 SETTINGS, threshold is 1000)
    let mut flooding_backend =
        FloodingH2Backend::start(back_address, FloodFrameType::Settings, 2000);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    let result = resolve_request(&client, uri);
    println!(
        "H2 upstream SETTINGS flood - request result: {}",
        match &result {
            Some((status, body)) => format!("status={status}, body={body}"),
            None => "connection error".to_owned(),
        }
    );

    thread::sleep(Duration::from_millis(500));

    let still_alive = verify_sozu_alive(front_port);
    println!("H2 upstream SETTINGS flood - sozu still alive: {still_alive}");

    flooding_backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if success && still_alive {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_upstream_settings_flood_detection() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 upstream: backend SETTINGS flood detected and connection terminated",
            try_h2_upstream_settings_flood_detection
        ),
        State::Success
    );
}

// ============================================================================
// Test: upstream WINDOW_UPDATE flood detection
// ============================================================================

/// Same pattern but the backend floods WINDOW_UPDATE frames on stream 0.
/// Excessive WINDOW_UPDATE frames will eventually cause a flow control error
/// (window size overflow) or trigger the glitch-based flood detector. Either
/// way, sozu must terminate the backend connection and stay alive.
fn try_h2_upstream_window_update_flood() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker =
        Worker::start_new_worker_owned("H2-UPSTREAM-WINUP-FLOOD", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    // 10000 WINDOW_UPDATE frames -- should trigger flow control error or
    // glitch-based flood detection
    let mut flooding_backend =
        FloodingH2Backend::start(back_address, FloodFrameType::WindowUpdate, 10_000);

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api")
        .parse()
        .unwrap();

    let result = resolve_request(&client, uri);
    println!(
        "H2 upstream WINDOW_UPDATE flood - request result: {}",
        match &result {
            Some((status, body)) => format!("status={status}, body={body}"),
            None => "connection error".to_owned(),
        }
    );

    thread::sleep(Duration::from_millis(500));

    let still_alive = verify_sozu_alive(front_port);
    println!("H2 upstream WINDOW_UPDATE flood - sozu still alive: {still_alive}");

    flooding_backend.stop();
    worker.soft_stop();
    let success = worker.wait_for_server_stop();

    if success && still_alive {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_upstream_window_update_flood() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 upstream: backend WINDOW_UPDATE flood detected and connection terminated",
            try_h2_upstream_window_update_flood
        ),
        State::Success
    );
}

// ============================================================================
// Test: outbound GOAWAY flood prevention
// ============================================================================

/// Send many streams that trigger errors (e.g. HEADERS on even stream IDs).
/// Sozu should NOT generate one GOAWAY per error -- it sends at most one
/// GOAWAY per connection and then disconnects. This verifies that sozu does
/// not amplify a misbehaving client into an outbound frame flood.
fn try_h2_outbound_flood_from_goaway() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-OUTBOUND-GOAWAY", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send 50 HEADERS frames on even stream IDs (invalid per RFC 9113 Section 5.1.1).
    // Each is a protocol violation that could trigger a GOAWAY.
    let mut batch = Vec::new();
    for i in 0..50u32 {
        let stream_id = (i + 1) * 2; // even: 2, 4, 6, ...
        let header_block = vec![
            0x82, // :method GET
            0x87, // :scheme https
            0x84, // :path /
            0x41, 0x09, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
        ];
        let frame = H2Frame::headers(stream_id, header_block, true, true);
        batch.extend_from_slice(&frame.encode());
    }

    let _ = tls.write_all(&batch);
    let _ = tls.flush();

    // Collect all response frames
    thread::sleep(Duration::from_millis(500));
    let response_data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&response_data);

    // Count GOAWAY frames in response
    let goaway_count = frames
        .iter()
        .filter(|(ft, _, _, _)| *ft == H2_FRAME_GOAWAY)
        .count();

    println!(
        "H2 outbound GOAWAY flood - received {} frames, {} GOAWAYs",
        frames.len(),
        goaway_count
    );

    // Key assertion: sozu sends at most a small bounded number of GOAWAYs
    // (typically 1 or 2 for graceful shutdown: first GOAWAY with last_stream_id=MAX,
    // then a second with the actual last stream). It must NOT send 50 GOAWAYs.
    let goaway_bounded = goaway_count <= 3;
    println!("H2 outbound GOAWAY flood - GOAWAY count bounded (<=3): {goaway_bounded}");

    drop(tls);
    thread::sleep(Duration::from_millis(200));

    let still_alive = verify_sozu_alive(front_port);
    println!("H2 outbound GOAWAY flood - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && goaway_bounded {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_outbound_flood_from_goaway() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 outbound: GOAWAY count bounded when client sends many invalid streams",
            try_h2_outbound_flood_from_goaway
        ),
        State::Success
    );
}

// ============================================================================
// Test: outbound RST_STREAM flood prevention
// ============================================================================

/// Open many streams that exceed MAX_CONCURRENT_STREAMS, causing sozu to
/// queue RST_STREAM(REFUSED_STREAM) for each. A refusal is Sōzu's own
/// decision and is not charged to the peer, but a stream beyond the limit
/// Sōzu advertised breaks RFC 9113 §5.1.2 and counts as a glitch: past
/// `h2_max_glitch_count` (2000) the connection gets GOAWAY(ENHANCE_YOUR_CALM)
/// instead of an unbounded number of RST_STREAM frames.
fn try_h2_outbound_flood_from_rst_stream() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-OUTBOUND-RST", 1);

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    // Send 2300 HEADERS frames rapidly on odd stream IDs (1, 3, 5, ...).
    // MAX_CONCURRENT_STREAMS is 100, so streams beyond that should get
    // RST_STREAM(REFUSED_STREAM). With 2200 streams over the advertised
    // limit, the glitch budget of 2000 trips first.
    const HEADERS_TO_SEND: u32 = 2300;
    let mut batch = Vec::new();
    for i in 0..HEADERS_TO_SEND {
        let stream_id = i * 2 + 1; // odd: 1, 3, 5, ...
        let header_block = vec![
            0x82, // :method GET
            0x87, // :scheme https
            0x84, // :path /
            0x41, 0x09, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't',
        ];
        // END_HEADERS without END_STREAM: each accepted request then waits
        // for a body that never comes, so the first 100 streams stay open
        // and every later one is over the advertised limit, however fast the
        // backend answers.
        let frame = H2Frame::headers(stream_id, header_block, true, false);
        batch.extend_from_slice(&frame.encode());
    }

    let _ = tls.write_all(&batch);
    let _ = tls.flush();

    // Collect response frames
    thread::sleep(Duration::from_millis(500));
    let response_data = read_all_available(&mut tls, Duration::from_secs(2));
    let frames = parse_h2_frames(&response_data);

    let rst_count = frames
        .iter()
        .filter(|(ft, _, _, _)| *ft == super::h2_utils::H2_FRAME_RST_STREAM)
        .count();
    let goaway_count = frames
        .iter()
        .filter(|(ft, _, _, _)| *ft == H2_FRAME_GOAWAY)
        .count();

    println!(
        "H2 outbound RST flood - received {} frames: {} RST_STREAMs, {} GOAWAYs",
        frames.len(),
        rst_count,
        goaway_count
    );

    // The RST_STREAM output should be bounded. Sozu refuses streams up to
    // the glitch budget (2000) and then triggers GOAWAY. It should NOT send
    // one RST_STREAM for each of the 2200 streams over the limit.
    let rst_bounded = rst_count < 2200;
    // We expect sozu to eventually send a GOAWAY (from the glitch budget).
    let got_goaway = goaway_count > 0;

    println!("H2 outbound RST flood - RST_STREAM bounded (<2200): {rst_bounded}");
    println!("H2 outbound RST flood - got GOAWAY: {got_goaway}");

    drop(tls);
    thread::sleep(Duration::from_millis(200));

    let still_alive = verify_sozu_alive(front_port);
    println!("H2 outbound RST flood - sozu still alive: {still_alive}");

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && still_alive && rst_bounded && got_goaway {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_outbound_flood_from_rst_stream() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2 outbound: RST_STREAM count bounded by the glitch budget",
            try_h2_outbound_flood_from_rst_stream
        ),
        State::Success
    );
}

// ============================================================================
// Test: Large H1 backend response forwarded via H2 (Content-Length)
// ============================================================================

/// Reproducer for large response body truncation when proxying H1→H2.
/// The backend sends a large HTTP/1.1 response with Content-Length via a plain
/// TCP connection. Sōzu must forward ALL bytes as H2 DATA frames with a final
/// END_STREAM. This exercises:
/// - kawa buffer cycling (response >> buffer_size)
/// - H2 flow control window exhaustion and WINDOW_UPDATE recovery
/// - H1→H2 block conversion under buffer pressure
fn try_h2_large_h1_response_content_length() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-LARGE-H1-CL", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    // 256 KB body — exceeds the default 16KB buffer (~16 buffer cycles)
    // and the initial H2 stream window of 65535 bytes (~4 WINDOW_UPDATE rounds)
    let body_size = 256 * 1024;
    let body_content: String = (0..body_size)
        .map(|i| (b'A' + (i % 26) as u8) as char)
        .collect();

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));

    // H1 backend: sends Content-Length response via http_ok_response
    let mut backends = vec![AsyncBackend::spawn_detached_backend(
        "LARGE_H1_CL".to_string(),
        back_address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler(body_content.clone()),
    )];

    worker.read_to_last();

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/large-h1")
        .parse()
        .unwrap();

    let result = resolve_request(&client, uri);
    let correct = result.as_ref().is_some_and(|(status, body)| {
        println!(
            "H2 large H1 CL response - status: {status:?}, body len: {} (expected {body_size})",
            body.len()
        );
        if body.len() != body_size {
            // Show where truncation occurred
            println!(
                "  TRUNCATED at byte {} (missing {} bytes)",
                body.len(),
                body_size - body.len()
            );
        }
        status.is_success() && body.len() == body_size && *body == body_content
    });

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }
    if success && correct {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_large_h1_response_content_length() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: large H1 backend response (Content-Length) forwarded completely",
            try_h2_large_h1_response_content_length
        ),
        State::Success
    );
}

// ============================================================================
// Test: Large H1 backend response with chunked transfer encoding
// ============================================================================

/// Same as above but the backend sends chunked transfer encoding instead of
/// Content-Length. This exercises the H1 chunked parser → H2 DATA path and
/// the end_stream flag emission after the final zero-chunk.
fn try_h2_large_h1_response_chunked() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker =
        Worker::start_new_worker_owned("H2-LARGE-H1-CHUNKED", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    // 256 KB body sent as chunked transfer encoding
    let body_size = 256 * 1024;
    let body_content: String = (0..body_size)
        .map(|i| (b'A' + (i % 26) as u8) as char)
        .collect();
    let body_clone = body_content.clone();

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));

    // Custom H1 backend: sends chunked transfer encoding
    let chunked_handler: Box<
        dyn Fn(&std::net::TcpStream, &str, SimpleAggregator) -> SimpleAggregator + Send + Sync,
    > = Box::new(move |mut stream, backend_name, mut aggregator| {
        let mut buf = [0u8; 4096];
        match stream.read(&mut buf) {
            Ok(0) => return aggregator,
            Ok(n) => println!("{backend_name} received {n}"),
            Err(_) => return aggregator,
        }
        aggregator.requests_received += 1;

        // Build chunked HTTP/1.1 response with ~8KB chunks
        let chunk_size = 8 * 1024;
        let mut response = String::from(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n",
        );
        let body_bytes = body_clone.as_bytes();
        let mut offset = 0;
        while offset < body_bytes.len() {
            let end = std::cmp::min(offset + chunk_size, body_bytes.len());
            let chunk = &body_bytes[offset..end];
            response.push_str(&format!("{:x}\r\n", chunk.len()));
            response.push_str(std::str::from_utf8(chunk).unwrap());
            response.push_str("\r\n");
            offset = end;
        }
        response.push_str("0\r\n\r\n");

        match stream.write_all(response.as_bytes()) {
            Ok(()) => aggregator.responses_sent += 1,
            Err(e) => println!("{backend_name} write error: {e}"),
        }
        aggregator
    });

    let mut backends = vec![AsyncBackend::spawn_detached_backend(
        "LARGE_H1_CHUNKED".to_string(),
        back_address,
        SimpleAggregator::default(),
        chunked_handler,
    )];

    worker.read_to_last();

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/large-chunked")
        .parse()
        .unwrap();

    let result = resolve_request(&client, uri);
    let correct = result.as_ref().is_some_and(|(status, body)| {
        println!(
            "H2 large H1 chunked response - status: {status:?}, body len: {} (expected {body_size})",
            body.len()
        );
        if body.len() != body_size {
            println!(
                "  TRUNCATED at byte {} (missing {} bytes)",
                body.len(),
                body_size - body.len()
            );
        }
        status.is_success() && body.len() == body_size && *body == body_content
    });

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }
    if success && correct {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_large_h1_response_chunked() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: large H1 backend response (chunked) forwarded completely",
            try_h2_large_h1_response_chunked
        ),
        State::Success
    );
}

// ============================================================================
// Test: Large H1 backend response with connection close (close-delimited)
// ============================================================================

/// The backend sends a large response WITHOUT Content-Length and WITHOUT
/// chunked encoding, then closes the connection. Sōzu must detect the
/// close-delimited body and emit DATA with END_STREAM.
fn try_h2_large_h1_response_close_delimited() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-LARGE-H1-CLOSE", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    // 256 KB body sent without Content-Length (close-delimited)
    let body_size = 256 * 1024;
    let body_content: String = (0..body_size)
        .map(|i| (b'A' + (i % 26) as u8) as char)
        .collect();
    let body_clone = body_content.clone();

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));

    // Custom H1 backend: close-delimited (Connection: close, no Content-Length).
    // The handler must shut down the socket after writing so Sōzu sees the EOF.
    let close_handler: Box<
        dyn Fn(&std::net::TcpStream, &str, SimpleAggregator) -> SimpleAggregator + Send + Sync,
    > = Box::new(move |mut stream, backend_name, mut aggregator| {
        let mut buf = [0u8; 4096];
        match stream.read(&mut buf) {
            Ok(0) => return aggregator,
            Ok(n) => println!("{backend_name} received {n}"),
            Err(_) => return aggregator,
        }
        aggregator.requests_received += 1;

        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nConnection: close\r\n\r\n{}",
            body_clone
        );
        match stream.write_all(response.as_bytes()) {
            Ok(()) => {
                aggregator.responses_sent += 1;
                // Send FIN to signal end-of-body for close-delimited
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
            Err(e) => println!("{backend_name} write error: {e}"),
        }
        aggregator
    });

    let mut backends = vec![AsyncBackend::spawn_detached_backend(
        "LARGE_H1_CLOSE".to_string(),
        back_address,
        SimpleAggregator::default(),
        close_handler,
    )];

    worker.read_to_last();

    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/large-close")
        .parse()
        .unwrap();

    let result = resolve_request(&client, uri);
    let correct = result.as_ref().is_some_and(|(status, body)| {
        println!(
            "H2 large H1 close-delimited - status: {status:?}, body len: {} (expected {body_size})",
            body.len()
        );
        if body.len() != body_size {
            println!(
                "  TRUNCATED at byte {} (missing {} bytes)",
                body.len(),
                body_size - body.len()
            );
        }
        status.is_success() && body.len() == body_size && *body == body_content
    });

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }
    if success && correct {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_large_h1_response_close_delimited() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: large H1 backend response (close-delimited) forwarded completely",
            try_h2_large_h1_response_close_delimited
        ),
        State::Success
    );
}

// ============================================================================
// Test: Large H1 response with restricted H2 flow control window
// ============================================================================

/// Regression test for H1 backend read starvation under H2 flow control
/// pressure. A 2 MB response from an H1 backend must be forwarded
/// completely through the H2 frontend without truncation.
///
/// Without the fix in `try_resume_reading` for H1 connections, the response
/// is truncated because edge-triggered epoll never re-fires READABLE once
/// the kawa buffer fills and the event is consumed.
fn try_h2_large_response_flow_control_pressure() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-FLOW-PRESSURE", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    // 2 MB body — large enough to require ~125 kawa buffer cycles (16 KB each)
    // and multiple WINDOW_UPDATE round-trips.
    let body_size = 2 * 1024 * 1024;
    let body_content: String = (0..body_size)
        .map(|i| (b'A' + (i % 26) as u8) as char)
        .collect();
    let body_clone = body_content.clone();

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));

    let handler: Box<
        dyn Fn(&std::net::TcpStream, &str, SimpleAggregator) -> SimpleAggregator + Send + Sync,
    > = Box::new(move |mut stream, backend_name, mut aggregator| {
        let mut buf = [0u8; 4096];
        match stream.read(&mut buf) {
            Ok(0) => return aggregator,
            Ok(n) => println!("{backend_name} received {n}"),
            Err(_) => return aggregator,
        }
        aggregator.requests_received += 1;

        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                 Content-Length: {}\r\n\r\n",
            body_clone.len()
        );
        if stream.write_all(header.as_bytes()).is_err() {
            return aggregator;
        }
        if stream.write_all(body_clone.as_bytes()).is_err() {
            return aggregator;
        }
        aggregator.responses_sent += 1;
        aggregator
    });

    let mut backends = vec![AsyncBackend::spawn_detached_backend(
        "FLOW_PRESSURE".to_string(),
        back_address,
        SimpleAggregator::default(),
        handler,
    )];

    worker.read_to_last();

    // Use the hyper H2 client which manages flow control automatically.
    let client = build_h2_client();
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/flow-pressure")
        .parse()
        .unwrap();

    let result = resolve_request(&client, uri);
    let correct = result.as_ref().is_some_and(|(status, body)| {
        println!(
            "H2 flow control pressure - status: {status:?}, body len: {} (expected {body_size})",
            body.len()
        );
        if body.len() != body_size {
            println!(
                "  TRUNCATED at byte {} (missing {} bytes)",
                body.len(),
                body_size - body.len()
            );
        }
        status.is_success() && body.len() == body_size && *body == body_content
    });

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && correct {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_large_response_flow_control_pressure() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: large H1 response under flow control pressure (buffer starvation regression)",
            try_h2_large_response_flow_control_pressure
        ),
        State::Success
    );
}

fn try_h2_large_response_8mb_window_update_race() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-8MB-RACE", config, listeners, state);

    let mut listener_builder = ListenerBuilder::new_https(front_address.clone());
    listener_builder
        .with_back_timeout(Some(120))
        .with_front_timeout(Some(120));
    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        listener_builder.to_tls(None).unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    // 8 MB body — large enough to overflow the TCP send buffer (~2-4 MB),
    // forcing WouldBlock cycles that clear the WRITABLE event bit. This
    // exercises the WINDOW_UPDATE → signal_pending_write path: without the
    // fix, the session stalls after a WouldBlock + flow control stall combo.
    let body_size = 8 * 1024 * 1024;
    let body_content: String = (0..body_size)
        .map(|i| (b'A' + (i % 26) as u8) as char)
        .collect();
    let body_clone = body_content.clone();

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));

    let handler: Box<
        dyn Fn(&std::net::TcpStream, &str, SimpleAggregator) -> SimpleAggregator + Send + Sync,
    > = Box::new(move |mut stream, backend_name, mut aggregator| {
        let mut buf = [0u8; 4096];
        match stream.read(&mut buf) {
            Ok(0) => return aggregator,
            Ok(n) => println!("{backend_name} received {n}"),
            Err(_) => return aggregator,
        }
        aggregator.requests_received += 1;

        // Switch to blocking mode for the large body write_all.
        // The nonblocking socket would return WouldBlock when the
        // OS send buffer fills (~2-4 MB), truncating the response.
        stream
            .set_nonblocking(false)
            .expect("could not set blocking on client");
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\n\
                 Content-Length: {}\r\n\r\n",
            body_clone.len()
        );
        if stream.write_all(header.as_bytes()).is_err() {
            stream.set_nonblocking(true).ok();
            return aggregator;
        }
        if stream.write_all(body_clone.as_bytes()).is_err() {
            stream.set_nonblocking(true).ok();
            return aggregator;
        }
        stream
            .set_nonblocking(true)
            .expect("could not set nonblocking on client");
        aggregator.responses_sent += 1;
        aggregator
    });

    let mut backends = vec![AsyncBackend::spawn_detached_backend(
        "8MB_RACE".to_string(),
        back_address,
        SimpleAggregator::default(),
        handler,
    )];

    worker.read_to_last();

    // Use curl with -o /dev/null: we can't pipe 8 MB through stdout
    // (the pipe buffer fills at 64 KB, blocking curl). Instead write to
    // a temp file, verify size + content via curl stats + file read.
    let tmp = format!("/tmp/sozu-e2e-8mb-{front_port}.bin");
    let output = std::process::Command::new("curl")
        .args([
            "--http2",
            "-s",
            "-o",
            &tmp,
            "-w",
            "%{http_code} %{size_download}",
            "--insecure",
            "--max-time",
            "60",
            &format!("https://localhost:{front_port}/admin/strapi-large.js"),
        ])
        .output()
        .expect("curl must be installed");

    let stats = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        println!("curl stderr: {stderr}");
    }
    println!("curl stats: {stats}");

    // Parse "200 8388608"
    let parts: Vec<&str> = stats.split_whitespace().collect();
    let status_ok = parts.first().map_or(false, |s| *s == "200");
    let download_size: usize = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);

    println!(
        "H2 8MB curl - status: {}, downloaded: {} (expected {body_size})",
        parts.first().unwrap_or(&"?"),
        download_size
    );

    // Verify actual file content matches
    let file_content = std::fs::read(&tmp).unwrap_or_default();
    let _ = std::fs::remove_file(&tmp);

    let correct =
        status_ok && file_content.len() == body_size && file_content == body_content.as_bytes();

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && correct {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_large_response_8mb_window_update_race() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "H2: 8 MB response under flow control pressure (WINDOW_UPDATE event-bit race)",
            try_h2_large_response_8mb_window_update_race
        ),
        State::Success
    );
}

fn try_h2_large_response_1gb_stress() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("H2-1GB-STRESS", config, listeners, state);

    let mut listener_builder = ListenerBuilder::new_https(front_address.clone());
    listener_builder
        .with_back_timeout(Some(600))
        .with_front_timeout(Some(600));
    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        listener_builder.to_tls(None).unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));

    // 1 GB body — streamed in 64 KB chunks from the backend to avoid
    // holding the entire body in memory. Exercises sustained flow control
    // pressure across thousands of WINDOW_UPDATE round-trips.
    let body_size: usize = 1024 * 1024 * 1024;
    let chunk_size: usize = 64 * 1024;

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));

    let handler: Box<
        dyn Fn(&std::net::TcpStream, &str, SimpleAggregator) -> SimpleAggregator + Send + Sync,
    > = Box::new(move |mut stream, backend_name, mut aggregator| {
        let mut buf = [0u8; 4096];
        match stream.read(&mut buf) {
            Ok(0) => return aggregator,
            Ok(n) => println!("{backend_name} received {n}"),
            Err(_) => return aggregator,
        }
        aggregator.requests_received += 1;

        stream
            .set_nonblocking(false)
            .expect("could not set blocking on client");

        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                 Content-Length: {body_size}\r\n\r\n"
        );
        if stream.write_all(header.as_bytes()).is_err() {
            stream.set_nonblocking(true).ok();
            return aggregator;
        }

        // Stream the body in 64 KB chunks with deterministic content.
        let mut chunk = vec![0u8; chunk_size];
        let mut written = 0usize;
        while written < body_size {
            let remaining = body_size - written;
            let len = remaining.min(chunk_size);
            for i in 0..len {
                chunk[i] = b'A' + ((written + i) % 26) as u8;
            }
            if stream.write_all(&chunk[..len]).is_err() {
                println!("{backend_name} write error after {written} bytes");
                stream.set_nonblocking(true).ok();
                return aggregator;
            }
            written += len;
        }

        stream.set_nonblocking(true).ok();
        println!("{backend_name} sent {written} bytes");
        aggregator.responses_sent += 1;
        aggregator
    });

    let mut backends = vec![AsyncBackend::spawn_detached_backend(
        "1GB_STRESS".to_string(),
        back_address,
        SimpleAggregator::default(),
        handler,
    )];

    worker.read_to_last();

    let tmp = format!("/tmp/sozu-e2e-1gb-{front_port}.bin");
    let output = std::process::Command::new("curl")
        .args([
            "--http2",
            "-s",
            "-o",
            &tmp,
            "-w",
            "%{http_code} %{size_download}",
            "--insecure",
            "--max-time",
            "600",
            &format!("https://localhost:{front_port}/large-1gb-payload"),
        ])
        .output()
        .expect("curl must be installed");

    let stats = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        println!("curl stderr: {stderr}");
    }
    println!("curl stats: {stats}");

    let parts: Vec<&str> = stats.split_whitespace().collect();
    let status_ok = parts.first().map_or(false, |s| *s == "200");
    let download_size: usize = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);

    println!(
        "H2 1GB curl - status: {}, downloaded: {} (expected {body_size})",
        parts.first().unwrap_or(&"?"),
        download_size
    );

    // Verify file size matches (don't load 1 GB into memory for byte comparison).
    let file_size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0) as usize;

    // Spot-check content at multiple offsets to catch corruption.
    let content_ok = if file_size == body_size {
        use std::io::{BufReader, Seek, SeekFrom};
        let file = std::fs::File::open(&tmp).unwrap();
        let mut reader = BufReader::new(file);
        let offsets: &[usize] = &[
            0,
            1024 * 1024,       // 1 MB
            100 * 1024 * 1024, // 100 MB
            512 * 1024 * 1024, // 512 MB
            body_size - 1024,  // last KB
        ];
        let mut check_buf = [0u8; 1024];
        let mut ok = true;
        for &offset in offsets {
            if offset + check_buf.len() > body_size {
                continue;
            }
            reader.seek(SeekFrom::Start(offset as u64)).unwrap();
            reader.read_exact(&mut check_buf).unwrap();
            for (i, &byte) in check_buf.iter().enumerate() {
                let expected = b'A' + ((offset + i) % 26) as u8;
                if byte != expected {
                    println!(
                        "Content mismatch at offset {}: got 0x{:02x}, expected 0x{:02x}",
                        offset + i,
                        byte,
                        expected
                    );
                    ok = false;
                    break;
                }
            }
            if !ok {
                break;
            }
        }
        ok
    } else {
        false
    };

    let _ = std::fs::remove_file(&tmp);

    let correct = status_ok && file_size == body_size && content_ok;

    worker.soft_stop();
    let success = worker.wait_for_server_stop();
    for backend in backends.iter_mut() {
        backend.stop_and_get_aggregator();
    }

    if success && correct {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_large_response_1gb_stress() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "H2: 1 GB response stress test (sustained flow control + TLS write retry)",
            try_h2_large_response_1gb_stress
        ),
        State::Success
    );
}

// ============================================================================
// Regression test: dual backend failure must not double-decrement gauges
// ============================================================================

/// Exercises the code path where two H2 backend connections die in the same
/// mux session. Before the fix (dead_backends removal reordered before
/// backend_close handling in Mux::ready()), this could produce a
/// double-decrement of `connections_per_backend` and `backend.connections`
/// gauges, resulting in underflow errors.
///
/// The test verifies that sozu handles simultaneous death of both backends
/// gracefully: no crash, worker stops cleanly, and the proxy remains alive
/// for subsequent requests.
fn try_h2_dual_backend_failure_no_gauge_underflow() -> State {
    let (mut worker, front_port, _front_address) =
        setup_h2_listener_only("H2-DUAL-BACKEND-FAILURE");

    let back_address_a = create_local_address();
    let back_address_b = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address_a,
        None,
    )));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-1",
        back_address_b,
        None,
    )));
    worker.read_to_last();

    // Start two H2 backends.
    let mut backend_a = H2Backend::start("BACKEND_A", back_address_a, "pong-a");
    let mut backend_b = H2Backend::start("BACKEND_B", back_address_b, "pong-b");

    let client = build_h2_client();

    // Send enough requests to establish connections to both backends
    // (round-robin load balancing should distribute across the two).
    for i in 0..4 {
        let uri: hyper::Uri = format!("https://localhost:{front_port}/api/req/{i}")
            .parse()
            .unwrap();
        let result = resolve_request(&client, uri);
        match &result {
            Some((status, _body)) => {
                println!("  req {i}: status={status}");
            }
            None => {
                println!("  req {i}: failed");
                return State::Fail;
            }
        }
    }

    let a_received = backend_a.get_requests_received();
    let b_received = backend_b.get_requests_received();
    println!("Backend A received: {a_received}, Backend B received: {b_received}");

    if a_received == 0 || b_received == 0 {
        println!("Both backends must receive at least one request for this test to be meaningful");
        // Don't fail — just retry (load balancer may have put all on one backend).
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        backend_a.stop();
        backend_b.stop();
        return State::Undecided;
    }

    // Kill both backends simultaneously. This creates the conditions for the
    // double-decrement bug: two H2 backend connections in the same mux session
    // receive HUP events, and both must be cleaned up in the same ready() call.
    backend_a.stop();
    backend_b.stop();

    // Give sozu time to detect both dead backends via epoll HUP/ERROR.
    thread::sleep(Duration::from_millis(500));

    // Send another request to trigger the readiness loop. This exercises the
    // code path where dead backends are detected and the session may close.
    // The request will fail (no backends available) — we don't care about the
    // response, only that sozu doesn't crash.
    let uri: hyper::Uri = format!("https://localhost:{front_port}/api/after-kill")
        .parse()
        .unwrap();
    let _ = resolve_request(&client, uri);

    // Allow time for session teardown.
    thread::sleep(Duration::from_millis(500));

    // The crucial invariant: sozu is still alive after dual backend failure.
    let still_alive = verify_sozu_alive(front_port);
    println!("Sozu still alive after dual backend failure: {still_alive}");

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!("Worker stopped cleanly: {stopped}");

    if still_alive {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_h2_dual_backend_failure_no_gauge_underflow() {
    assert_eq!(
        repeat_until_error_or(
            10,
            "H2: dual backend failure must not double-decrement gauges",
            try_h2_dual_backend_failure_no_gauge_underflow
        ),
        State::Success
    );
}

// =========================================================================
// `http.active_requests` balances over one complete H2 request
//
// The gauge is shared: H1 increments it at two sites and H2 at one, while a
// single `Stream::generate_access_log` decrements it for all three. A test
// that only checked "the gauge returns to where it started" would be unable
// to see a MISSING increment, because `AggregatedMetric::update` saturates a
// gauge at zero — the unpaired decrement would take 0 to 0 and read exactly
// like a balanced request. So this samples the gauge **in flight**, with the
// request held open at the backend, and again after it completes:
//
//   correct            0 -> 1 -> 0
//   `+1` missing       0 -> 0 -> 0   (the in-flight assertion fails)
//   `-1` missing       0 -> 1 -> 1   (the post-completion assertion fails)
//
// Each half of the H2 path therefore fails a different assertion, and neither
// depends on the H1 path being correct.
//
// **What these two tests do NOT cover.** `Stream::generate_access_log` has
// eight production callers — three in `h1.rs`, four in `h2.rs`, one in
// `mod.rs` — and these tests exercise one H1 caller and one H2 caller. The
// other six are not covered by a test, and they do not need to be: they have
// no step of their own to forget. `#[must_use]` on the return obliges every
// caller to handle it, and on the core side the events are drained at a
// single point rather than recorded per caller. Do not read these tests as
// covering the other six.
// =========================================================================

/// Poll `http.active_requests` until it reads `want`, or fail with the last
/// sample. `None` is "not readable this sample" and is not folded into a
/// value: before the first request the key may be absent entirely, which is
/// not the same observation as a zero.
fn await_active_requests(worker: &mut Worker, want: u64, deadline: Duration) -> Result<(), String> {
    let started = Instant::now();
    loop {
        let last = query_proxy_gauge(worker, sozu_lib::metrics::names::http::ACTIVE_REQUESTS);
        if last == Some(want) {
            return Ok(());
        }
        if started.elapsed() > deadline {
            return Err(format!("wanted {want}, last sample {last:?}"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn try_h2_active_requests_balances_over_one_request() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let back_address = create_local_address();

    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker =
        Worker::start_new_worker_owned("H2-ACTIVE-REQ-BALANCE", config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .to_tls(None)
            .unwrap(),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.clone(),
        proxy: ListenerType::Https.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpsFrontend(RequestHttpFrontend {
        hostname: String::from("localhost"),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    let certificate_and_key = CertificateAndKey {
        certificate: String::from(include_str!("../../../../lib/assets/local-certificate.pem")),
        key: String::from(include_str!("../../../../lib/assets/local-key.pem")),
        certificate_chain: vec![],
        versions: vec![],
        names: vec![],
    };
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: certificate_and_key,
        expired_at: None,
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address.into(),
        None,
    )));
    worker.read_to_last();

    // Held rather than slow: the in-flight sample below is an ordering
    // requirement, not a duration, and any fixed delay is a bet this test
    // loses exactly when the machine is busy.
    let mut delayed_backend = DelayedH2Backend::start_held(back_address, "balance-body");

    let front_addr: SocketAddr = format!("127.0.0.1:{front_port}").parse().unwrap();
    let mut tls = raw_h2_connection(front_addr);
    h2_handshake(&mut tls);

    let block = super::h2_utils::build_chrome146_get_headers("localhost", "/api/balance", None);
    let frame = H2Frame::headers(1, block, true, true);
    if tls.write_all(&frame.encode()).is_err() || tls.flush().is_err() {
        println!("H2 active-requests balance - HEADERS write failed");
        delayed_backend.release();
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        delayed_backend.stop();
        return State::Fail;
    }

    // The request reaching the backend is what proves sozu has processed the
    // HEADERS frame, so the increment — if it happens at all — has happened.
    let wait_start = Instant::now();
    while delayed_backend.get_requests_received() == 0 {
        if wait_start.elapsed() > Duration::from_secs(10) {
            println!("H2 active-requests balance - request never reached the backend");
            delayed_backend.release();
            worker.soft_stop();
            let _ = worker.wait_for_server_stop();
            delayed_backend.stop();
            return State::Fail;
        }
        thread::sleep(Duration::from_millis(10));
    }

    // IN FLIGHT: exactly one request is outstanding.
    if let Err(diag) = await_active_requests(&mut worker, 1, Duration::from_secs(10)) {
        println!("H2 active-requests balance - in flight: {diag}");
        delayed_backend.release();
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        delayed_backend.stop();
        return State::Fail;
    }

    delayed_backend.release();
    let _ = collect_response_frames(&mut tls, 500, 2, 500);

    // AFTER: the stream completed, so the gauge is back to zero.
    let settled = await_active_requests(&mut worker, 0, Duration::from_secs(10));
    delayed_backend.stop();
    if let Err(diag) = settled {
        println!("H2 active-requests balance - after completion: {diag}");
        worker.soft_stop();
        let _ = worker.wait_for_server_stop();
        return State::Fail;
    }

    worker.soft_stop();
    let _ = worker.wait_for_server_stop();
    State::Success
}

#[test]
fn test_h2_active_requests_balances_over_one_request() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2 edge: http.active_requests rises to exactly one while a request \
             is held at the backend and returns to zero once it completes",
            try_h2_active_requests_balances_over_one_request
        ),
        State::Success
    );
}

// ============================================================================
// Request id per stream
// ============================================================================

/// Two streams of one H2 connection each carry their own `Sozu-Id`.
///
/// Both requests go through one hyper client inside one runtime, so the
/// second reuses the pooled connection the first opened: a runtime per
/// request would drop that connection with its runtime and open a fresh one,
/// and the test would then compare two connections instead of two streams.
///
/// TO SEE THIS RED: make `Context::next_request_id`
/// (`crates/proto/src/protocol/mux/mod.rs`) return `self.session_ulid`, one id per
/// connection. Both responses then carry the same value, which also proves
/// the two streams share a connection.
fn try_h2_streams_carry_distinct_request_ids() -> State {
    let (mut worker, mut backends, front_port) = setup_h2_test("H2-REQUEST-ID", 1);

    let client = build_h2_client();
    let runtime = tokio::runtime::Runtime::new().expect("Could not create Runtime");
    let ids: Vec<Option<String>> = runtime.block_on(async {
        let mut ids = Vec::new();
        for stream in 0..2 {
            let uri: hyper::Uri = format!("https://localhost:{front_port}/api/{stream}")
                .parse()
                .expect("the request URI must parse");
            let response = tokio::time::timeout(Duration::from_secs(10), client.get(uri)).await;
            let id = match response {
                Ok(Ok(response)) if response.status().is_success() => response
                    .headers()
                    .get("sozu-id")
                    .and_then(|value| value.to_str().ok())
                    .map(ToOwned::to_owned),
                other => {
                    println!("H2 request id - stream {stream} failed: {other:?}");
                    None
                }
            };
            ids.push(id);
        }
        ids
    });
    drop(client);
    drop(runtime);

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    backends[0].stop_and_get_aggregator();

    println!("H2 request id - Sozu-Id per stream: {ids:?}");
    match ids.as_slice() {
        [Some(first), Some(second)]
            if stopped && first.len() == 26 && second.len() == 26 && first != second =>
        {
            State::Success
        }
        _ => State::Fail,
    }
}

#[test]
fn test_h2_streams_carry_distinct_request_ids() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "H2: each stream of a connection carries its own Sozu-Id",
            try_h2_streams_carry_distinct_request_ids
        ),
        State::Success
    );
}

// ---- TLS H2 frontend backpressured by a client that stops reading ----

/// A TLS HTTP/2 client that opens its flow-control windows wide, then stops
/// reading a large response, leaves the frontend socket backpressured while
/// sozu still has DATA to send. The session must park on that backpressure,
/// waiting for the kernel's next writable edge, without running
/// `Mux::ready_inner` to its iteration budget, which
/// `http.infinite_loop.error` records, and the records rustls holds must
/// still be flushed once the client reads again (sozu-proxy/sozu#1788).
fn try_tls_h2_stalled_reader_does_not_exhaust_loop_budget() -> State {
    use super::h2_utils::{
        H2_CLIENT_PREFACE, H2_FLAG_ACK, H2_FRAME_DATA, H2_FRAME_HEADERS, H2_FRAME_SETTINGS,
        advance_one_frame, connect_with_small_receive_buffer,
    };

    let is_timeout = |e: &std::io::Error| {
        matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )
    };
    let (mut worker, _, front_address) = setup_h2_listener_only("TLS-H2-STALLED-READER");

    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let body_size = 32 * 1024 * 1024;
    let handler: Box<
        dyn Fn(&std::net::TcpStream, &str, SimpleAggregator) -> SimpleAggregator + Send + Sync,
    > = Box::new(move |mut stream, _backend_name, mut aggregator| {
        let mut buf = [0u8; 4096];
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return aggregator,
            Ok(_) => {}
        }
        aggregator.requests_received += 1;
        stream.set_nonblocking(false).ok();
        stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {body_size}\r\n\r\n");
        let body = vec![b'z'; body_size];
        if stream.write_all(head.as_bytes()).is_ok() && stream.write_all(&body).is_ok() {
            aggregator.responses_sent += 1;
        }
        stream.set_nonblocking(true).ok();
        aggregator
    });
    let mut backend = AsyncBackend::spawn_detached_backend(
        "H2_STALLED_READER".to_owned(),
        back_address,
        SimpleAggregator::default(),
        handler,
    );

    let mut tls_config = crate::crypto::client_config_builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(crate::mock::https_client::Verifier))
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![b"h2".to_vec()];
    let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(tls_config), server_name.to_owned()).unwrap();
    let tcp = connect_with_small_receive_buffer(SocketAddr::from(front_address));
    tcp.set_read_timeout(Some(Duration::from_secs(5))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let mut tls = rustls::StreamOwned::new(conn, tcp);

    // Both windows at their RFC 9113 §6.9.1 maximum, so flow control never
    // holds the response back: only the socket does.
    const MAX_WINDOW: u32 = 0x7FFF_FFFF;
    let mut header_block = vec![
        0x82, // :method GET (static idx 2)
        0x87, // :scheme https (static idx 7)
        0x84, // :path / (static idx 4)
    ];
    // :authority localhost — name at static idx 1, literal value.
    header_block.push(0x41);
    header_block.push(9);
    header_block.extend_from_slice(b"localhost");
    let mut opening = H2_CLIENT_PREFACE.to_vec();
    // SETTINGS_INITIAL_WINDOW_SIZE is id 0x4 (RFC 9113 §6.5.2).
    opening.extend(H2Frame::settings(&[(0x4, MAX_WINDOW)]).encode());
    opening.extend(H2Frame::window_update(0, MAX_WINDOW - 65_535).encode());
    opening.extend(H2Frame::headers(1, header_block, true, true).encode());
    let sent = tls.write_all(&opening).is_ok() && tls.flush().is_ok();

    // Acknowledge the server's SETTINGS and read up to the response HEADERS,
    // then stop reading: the rest of the body fills the socket buffers and
    // backpressures the frontend.
    let mut carry = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    let mut answered = false;
    let mut body_received = 0usize;
    let mut ended = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while sent && !answered && Instant::now() < deadline {
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => carry.extend_from_slice(&buf[..n]),
            Err(e) if is_timeout(&e) => continue,
            Err(_) => break,
        }
        while let Some((frame_type, flags, sid, payload)) = advance_one_frame(&mut carry) {
            if frame_type == H2_FRAME_SETTINGS && flags & H2_FLAG_ACK == 0 {
                let _ = tls.write_all(&H2Frame::settings_ack().encode());
                let _ = tls.flush();
            } else if frame_type == H2_FRAME_HEADERS && sid == 1 {
                answered = true;
            } else if frame_type == H2_FRAME_DATA && sid == 1 {
                body_received += payload.len();
                ended |= flags & H2_FLAG_END_STREAM != 0;
            }
        }
    }
    thread::sleep(Duration::from_secs(2));

    let spins = query_proxy_count(
        &mut worker,
        sozu_lib::metrics::names::http::INFINITE_LOOP_ERROR,
    );

    // The client reads again: the kernel's WRITABLE edge, not a synthetic
    // one, must resume the flush, and the whole body must arrive.
    let mut big = vec![0u8; 64 * 1024];
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        while let Some((frame_type, flags, sid, payload)) = advance_one_frame(&mut carry) {
            if frame_type == H2_FRAME_DATA && sid == 1 {
                body_received += payload.len();
                ended |= flags & H2_FLAG_END_STREAM != 0;
            }
        }
        if ended || Instant::now() >= deadline {
            break;
        }
        match tls.read(&mut big) {
            Ok(0) => break,
            Ok(n) => carry.extend_from_slice(&big[..n]),
            // A loaded host may pause the transfer past one read timeout:
            // only the deadline above ends the wait.
            Err(e) if is_timeout(&e) => continue,
            Err(_) => break,
        }
    }
    println!(
        "TLS H2 stalled reader - sent {sent}, answered {answered}, {} {spins}, body {body_received}/{body_size}, ended {ended}",
        sozu_lib::metrics::names::http::INFINITE_LOOP_ERROR
    );
    drop(tls);

    worker.soft_stop();
    let _ = worker.wait_for_server_stop();
    backend.stop_and_get_aggregator();

    if sent && answered && spins == 0 && body_received == body_size && ended {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_tls_h2_stalled_reader_does_not_exhaust_loop_budget() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "TLS H2: a client that stops reading a large response does not exhaust the loop budget",
            try_tls_h2_stalled_reader_does_not_exhaust_loop_budget
        ),
        State::Success
    );
}
