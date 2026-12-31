//! End-to-end tests for configurable passive backend failure detection
//! (sozu-proxy/sozu#1985): a cluster's `error_limit`, `on_error` and
//! `observe`.
//!
//! - `observe = layer7` counts the 5xx responses a backend sends: with
//!   `error_limit = 3` and `on_error = mark_down`, the third consecutive 500
//!   takes the backend out of selection, past the longest backoff window the
//!   same count would open, until its active health check passes
//!   `healthy_threshold` times in a row; then it serves again.
//! - Without the settings nothing changes: a backend answering 500 to every
//!   request stays in rotation however many it sends.
//! - `observe = layer4` on a TCP cluster counts a backend that accepts the
//!   connection and then resets it: two resets take it out of selection.
//! - A backend that its health check and its failed connections both keep out
//!   reads `backend.available = 0` until it is back for both.
//!
//! Every cluster keeps a second, sound backend, so the load balancer always
//! has a candidate and never fails open onto a backend these tests expect
//! excluded. The clusters of the last item have a single backend, because they
//! need just that: only the fail-open regime sends a request to a backend that
//! its health check marked down. The verdicts are read both from routing —
//! which backend answers — and from the worker's cluster-level
//! `backend.passive.*` counters (`publish_passive_outcome`,
//! `crates/proto/src/backends.rs`).

use std::{
    collections::HashMap,
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::fd::AsRawFd,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, Cluster, HealthCheckConfig, HealthCheckMode, ListenerType, ObserveMode,
        OnError, QueryMetricsOptions, ResponseStatus, filtered_metrics, request::RequestType,
        response_content::ContentType,
    },
};
use sozu_lib::metrics::names::{
    backend::{
        AVAILABLE, DOWN, PASSIVE_ERRORS_LAYER4, PASSIVE_ERRORS_LAYER7, PASSIVE_MARKED_DOWN, UP,
    },
    health_check,
};

use crate::{
    http_utils::http_request,
    mock::{
        aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend, client::Client,
    },
    port_registry::bind_std_listener,
    sozu::worker::Worker,
    tests::{
        State, repeat_until_error_or, setup_async_test,
        tests::{create_local_address, create_unbound_local_address},
    },
};

/// Upper bound for a verdict that waits on health-check probes: they run
/// every second, and two must pass; the margin absorbs a loaded CI host.
const VERDICT_BUDGET: Duration = Duration::from_secs(15);

/// How long a marked backend must stay out of selection to prove it is
/// marked rather than merely in backoff: longer than the longest window the
/// limit of three opens (`ExponentialBackoffPolicy::record_error` in
/// `crates/proto/src/retry.rs` opens it with exponent 2, so under 4 s).
const HOLD: Duration = Duration::from_secs(5);

/// Per-response read budget.
const RESPONSE_BUDGET: Duration = Duration::from_secs(3);

/// Send `request` and read responses up to the one answering it: the worker
/// queues `BackendDown`/`BackendUp` events on the same channel.
fn send_and_expect_ok(worker: &mut Worker, request: RequestType) {
    worker.send_proxy_request_type(request);
    loop {
        let response = worker
            .read_proxy_response()
            .expect("the worker answers the order");
        if response.id == worker.command_id.last {
            assert_eq!(
                response.status,
                ResponseStatus::Ok as i32,
                "the worker must accept the order: {response:?}"
            );
            return;
        }
    }
}

/// The count of each of `names` in the cluster-level metrics of
/// `cluster_0`. At the default `Cluster` metric detail a metric published
/// with a `(cluster, backend)` label pair lands in its cluster's row. An
/// absent counter reads as 0.
pub(super) fn cluster_counts(worker: &mut Worker, names: &[&str]) -> Vec<i64> {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec!["cluster_0".to_owned()],
        backend_ids: vec![],
        metric_names: vec![],
        no_clusters: false,
        workers: false,
    }));
    let response = loop {
        let response = worker
            .read_proxy_response()
            .expect("the worker answers the metrics query");
        if response.id == worker.command_id.last {
            break response;
        }
    };
    let metrics: HashMap<String, i64> = match response.content.and_then(|c| c.content_type) {
        Some(ContentType::WorkerMetrics(metrics)) => metrics
            .clusters
            .get("cluster_0")
            .map(|cluster| {
                cluster
                    .cluster
                    .iter()
                    .filter_map(|(name, metric)| match metric.inner {
                        Some(filtered_metrics::Inner::Count(value)) => {
                            Some((name.to_owned(), value))
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => panic!("the metrics query must answer with worker metrics"),
    };
    names
        .iter()
        .map(|name| metrics.get(*name).copied().unwrap_or(0))
        .collect()
}

fn stop(mut worker: Worker) {
    worker.soft_stop();
    worker.wait_for_server_stop();
}

// ---------------------------------------------------------------------------
// HTTP: observe = layer7
// ---------------------------------------------------------------------------

/// A backend answering every request, health-check probes included, with a
/// 500 while `healthy` is false, and with 200 and `body` once it is true.
fn spawn_switchable_backend(
    name: &str,
    address: SocketAddr,
    body: &'static str,
    healthy: Arc<AtomicBool>,
) -> AsyncBackend<SimpleAggregator> {
    AsyncBackend::spawn_detached_backend(
        name,
        address,
        SimpleAggregator {
            requests_received: 0,
            responses_sent: 0,
        },
        Box::new(move |mut stream: &TcpStream, _name: &str, mut aggregator| {
            let mut buf = [0u8; 4096];
            match stream.read(&mut buf) {
                Ok(n) if n > 0 => {}
                _ => return aggregator,
            }
            aggregator.requests_received += 1;
            let response = if healthy.load(Ordering::SeqCst) {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else {
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            };
            if stream.write_all(response.as_bytes()).is_ok() {
                aggregator.responses_sent += 1;
            }
            aggregator
        }),
    )
}

/// One request through the frontend: the whole response, if one came.
fn request_through(front_address: SocketAddr) -> Option<String> {
    let mut client = Client::new(
        "client",
        front_address,
        http_request("GET", "/api", "ping", "localhost"),
    );
    client.connect();
    client.send();
    client.receive_response(RESPONSE_BUDGET)
}

/// Whether a response is the backend's 500 (Sōzu's own answers carry no
/// `500 Internal Server Error` from a backend in these tests).
fn is_backend_500(response: &str) -> bool {
    response.starts_with("HTTP/1.1 500")
}

/// Probe every second, two passes to vouch for a backend, and a fall
/// threshold no run of this test reaches: the active check never takes the
/// failing backend down on its own, so its exclusion is passive detection's.
fn reinstating_health_check() -> HealthCheckConfig {
    HealthCheckConfig {
        uri: "/livez".to_owned(),
        interval: 1,
        timeout: 1,
        healthy_threshold: 2,
        unhealthy_threshold: 1000,
        expected_status: 0,
        mode: HealthCheckMode::Http as i32,
        accepted_statuses: Vec::new(),
        port: None,
        headers: Vec::new(),
        method: None,
        tls: None,
        alpn: None,
    }
}

/// `observe = layer7`, `error_limit = 3`, `on_error = mark_down`: three 500s
/// exclude the backend, it stays excluded past any backoff window while its
/// probe fails, and it serves again once the probe has passed twice.
fn try_layer7_mark_down_excludes_then_health_check_reinstates() -> State {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_config();
    let (mut worker, _) = setup_async_test(
        "PASSIVE-L7",
        config,
        listeners,
        state,
        front_address,
        0,
        false,
    );
    let bad_address = create_local_address();
    let good_address = create_local_address();
    let healthy = Arc::new(AtomicBool::new(false));
    let mut bad = spawn_switchable_backend("PASSIVE_BAD", bad_address, "pong-bad", healthy.clone());
    let mut good = spawn_switchable_backend(
        "PASSIVE_GOOD",
        good_address,
        "pong-good",
        Arc::new(AtomicBool::new(true)),
    );
    for (backend_id, address) in [
        ("cluster_0-bad", bad_address),
        ("cluster_0-good", good_address),
    ] {
        send_and_expect_ok(
            &mut worker,
            RequestType::AddBackend(Worker::default_backend(
                "cluster_0",
                backend_id,
                address,
                None,
            )),
        );
    }
    // An update of the cluster: it reaches the two backends it already has.
    send_and_expect_ok(
        &mut worker,
        RequestType::AddCluster(Cluster {
            error_limit: Some(3),
            on_error: Some(OnError::MarkDown as i32),
            observe: Some(ObserveMode::Layer7 as i32),
            health_check: Some(reinstating_health_check()),
            ..Worker::default_cluster("cluster_0")
        }),
    );

    // Phase 1: round robin alternates, so three 500s come within a few
    // requests; the third marks the backend.
    let mut errors = 0;
    let mut sent = 0;
    while errors < 3 && sent < 30 {
        sent += 1;
        if request_through(front_address).is_some_and(|response| is_backend_500(&response)) {
            errors += 1;
        }
    }

    // Phase 2: marked, the backend gets no request — not when a backoff
    // window would have ended either.
    let hold_until = Instant::now() + HOLD;
    let mut held = errors == 3;
    let mut hold_requests = 0;
    while held && Instant::now() < hold_until {
        hold_requests += 1;
        held =
            request_through(front_address).is_some_and(|response| response.contains("pong-good"));
        thread::sleep(Duration::from_millis(100));
    }
    let [layer7_errors, marked_down, _] = cluster_counts(
        &mut worker,
        &[PASSIVE_ERRORS_LAYER7, PASSIVE_MARKED_DOWN, UP],
    )[..] else {
        unreachable!("three names, three counts")
    };

    // Phase 3: the probe passes from now on; two passes lift the mark.
    healthy.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + VERDICT_BUDGET;
    let mut reinstated = false;
    while held && !reinstated && Instant::now() < deadline {
        reinstated =
            request_through(front_address).is_some_and(|response| response.contains("pong-bad"));
        if !reinstated {
            thread::sleep(Duration::from_millis(200));
        }
    }
    let [_, _, up] = cluster_counts(
        &mut worker,
        &[PASSIVE_ERRORS_LAYER7, PASSIVE_MARKED_DOWN, UP],
    )[..] else {
        unreachable!("three names, three counts")
    };

    stop(worker);
    bad.stop_and_get_aggregator();
    good.stop_and_get_aggregator();

    println!(
        "layer7 mark_down: {errors} 500s in {sent} requests, held={held} over {hold_requests} \
         requests, reinstated={reinstated}, {PASSIVE_ERRORS_LAYER7}={layer7_errors}, \
         {PASSIVE_MARKED_DOWN}={marked_down}, {UP}={up}"
    );
    if errors != 3 {
        println!("the failing backend never sent its three 500s");
        State::Fail
    } else if !held {
        println!("the marked backend got traffic before its health check passed");
        State::Fail
    } else if layer7_errors != 3 || marked_down != 1 {
        println!("expected exactly 3 layer-7 errors and 1 mark");
        State::Fail
    } else if !reinstated || up < 1 {
        println!("the health check never brought the marked backend back");
        State::Fail
    } else {
        State::Success
    }
}

#[test]
fn test_passive_layer7_mark_down_excludes_then_health_check_reinstates() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "observe = layer7 + mark_down: excluded after 3 500s, reinstated by the health check",
            try_layer7_mark_down_excludes_then_health_check_reinstates,
        ),
        State::Success
    );
}

/// The defaults are the historical behaviour: a backend's 500s are not
/// failures, so one answering nothing but 500 keeps its share of the
/// traffic well past six of them, the default `error_limit`.
fn try_default_detection_keeps_a_5xx_backend_in_rotation() -> State {
    const REQUESTS: usize = 20;
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_config();
    let (mut worker, _) = setup_async_test(
        "PASSIVE-DEFAULT",
        config,
        listeners,
        state,
        front_address,
        0,
        false,
    );
    let bad_address = create_local_address();
    let good_address = create_local_address();
    let mut bad = spawn_switchable_backend(
        "DEFAULT_BAD",
        bad_address,
        "pong-bad",
        Arc::new(AtomicBool::new(false)),
    );
    let mut good = spawn_switchable_backend(
        "DEFAULT_GOOD",
        good_address,
        "pong-good",
        Arc::new(AtomicBool::new(true)),
    );
    for (backend_id, address) in [
        ("cluster_0-bad", bad_address),
        ("cluster_0-good", good_address),
    ] {
        send_and_expect_ok(
            &mut worker,
            RequestType::AddBackend(Worker::default_backend(
                "cluster_0",
                backend_id,
                address,
                None,
            )),
        );
    }

    let responses: Vec<Option<String>> = (0..REQUESTS)
        .map(|_| request_through(front_address))
        .collect();
    let answered = responses
        .iter()
        .filter(|response| response.is_some())
        .count();
    let errors = responses
        .iter()
        .flatten()
        .filter(|response| is_backend_500(response))
        .count();
    let late_errors = responses[REQUESTS / 2..]
        .iter()
        .flatten()
        .filter(|response| is_backend_500(response))
        .count();
    let [layer7_errors, marked_down] =
        cluster_counts(&mut worker, &[PASSIVE_ERRORS_LAYER7, PASSIVE_MARKED_DOWN])[..]
    else {
        unreachable!("two names, two counts")
    };

    stop(worker);
    bad.stop_and_get_aggregator();
    good.stop_and_get_aggregator();

    println!(
        "default detection: {answered}/{REQUESTS} answered, {errors} 500s ({late_errors} in the \
         second half), {PASSIVE_ERRORS_LAYER7}={layer7_errors}, {PASSIVE_MARKED_DOWN}={marked_down}"
    );
    // Round robin over two backends sends the 500 backend half the traffic;
    // more than the default limit of six 500s, still arriving in the second
    // half, proves none of them was counted.
    if answered == REQUESTS
        && errors > 6
        && late_errors > 0
        && layer7_errors == 0
        && marked_down == 0
    {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_passive_default_detection_keeps_a_5xx_backend_in_rotation() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "default passive detection ignores backend 5xx",
            try_default_detection_keeps_a_5xx_backend_in_rotation,
        ),
        State::Success
    );
}

// ---------------------------------------------------------------------------
// TCP: observe = layer4
// ---------------------------------------------------------------------------

/// Spawn a backend on `address` that serves until `stop` is set and counts
/// its connections in `accepted`: each accepted connection gets one read and
/// is then either echoed (`reset == false`) or reset (`reset == true`, an
/// RST through `SO_LINGER` 0).
fn spawn_tcp_backend(
    address: SocketAddr,
    reset: bool,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    let listener: TcpListener = bind_std_listener(address, "passive-detection tcp backend");
    listener
        .set_nonblocking(true)
        .expect("could not set the backend listener nonblocking");
    thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("backend accept failed: {error}"),
            };
            accepted.fetch_add(1, Ordering::SeqCst);
            stream
                .set_nonblocking(false)
                .expect("could not set the accepted stream blocking");
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("set read timeout");
            let mut buf = [0u8; 64];
            let read = stream.read(&mut buf).unwrap_or(0);
            if reset {
                let linger = libc::linger {
                    l_onoff: 1,
                    l_linger: 0,
                };
                // SAFETY: `setsockopt(2)` on a socket this thread owns, with
                // a pointer to a live `linger` and its exact size. A zero
                // linger makes the close below send an RST.
                let result = unsafe {
                    libc::setsockopt(
                        stream.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_LINGER,
                        (&linger as *const libc::linger).cast(),
                        std::mem::size_of::<libc::linger>() as libc::socklen_t,
                    )
                };
                assert_eq!(result, 0, "setsockopt(SO_LINGER) failed");
                drop(stream);
            } else if read > 0 {
                let _ = stream.write_all(&buf[..read]);
            }
        }
    })
}

/// One session through the TCP frontend: whether `payload` came back.
fn echoed_through(front_address: SocketAddr, payload: &str) -> bool {
    let Ok(mut stream) = TcpStream::connect(front_address) else {
        return false;
    };
    stream
        .set_read_timeout(Some(RESPONSE_BUDGET))
        .expect("set read timeout");
    if stream.write_all(payload.as_bytes()).is_err() {
        return false;
    }
    let mut received = Vec::new();
    let mut buf = [0u8; 64];
    while received.len() < payload.len() {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
        }
    }
    received == payload.as_bytes()
}

/// `observe = layer4`, `error_limit = 2`, `on_error = mark_down` on a TCP
/// cluster: a backend that accepts and then resets is out of selection after
/// its second reset, and every later session reaches the echo backend.
///
/// The health check probes a port nobody listens on, so it never vouches
/// for the resetting backend, and its fall threshold is out of reach, so it
/// never takes it down on its own either.
fn try_layer4_resets_take_a_tcp_backend_out() -> State {
    const LATER_SESSIONS: usize = 10;
    let front_address = create_local_address();
    let reset_address = create_local_address();
    let echo_address = create_local_address();
    let probe_address = create_unbound_local_address();

    let (config, listeners, state) = Worker::empty_tcp_config(front_address);
    let mut worker = Worker::start_new_worker_owned("PASSIVE-L4", config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddTcpListener(
        ListenerBuilder::new_tcp(front_address.into())
            .to_tcp(None)
            .expect("a valid TCP listener"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Tcp.into(),
        from_scm: false,
    }));
    worker.read_to_last();
    send_and_expect_ok(
        &mut worker,
        RequestType::AddCluster(Cluster {
            error_limit: Some(2),
            on_error: Some(OnError::MarkDown as i32),
            observe: Some(ObserveMode::Layer4 as i32),
            health_check: Some(HealthCheckConfig {
                uri: String::new(),
                interval: 1,
                timeout: 1,
                healthy_threshold: 1,
                unhealthy_threshold: 1000,
                expected_status: 0,
                mode: HealthCheckMode::Tcp as i32,
                accepted_statuses: Vec::new(),
                port: Some(u32::from(probe_address.port())),
                headers: Vec::new(),
                method: None,
                tls: None,
                alpn: None,
            }),
            ..Worker::default_cluster("cluster_0")
        }),
    );
    send_and_expect_ok(
        &mut worker,
        RequestType::AddTcpFrontend(Worker::default_tcp_frontend("cluster_0", front_address)),
    );
    for (backend_id, address) in [
        ("cluster_0-reset", reset_address),
        ("cluster_0-echo", echo_address),
    ] {
        send_and_expect_ok(
            &mut worker,
            RequestType::AddBackend(Worker::default_backend(
                "cluster_0",
                backend_id,
                address,
                None,
            )),
        );
    }

    let stop_backends = Arc::new(AtomicBool::new(false));
    let resets = Arc::new(AtomicUsize::new(0));
    let echoes = Arc::new(AtomicUsize::new(0));
    let reset_thread =
        spawn_tcp_backend(reset_address, true, resets.clone(), stop_backends.clone());
    let echo_thread = spawn_tcp_backend(echo_address, false, echoes.clone(), stop_backends.clone());

    // Phase 1: round robin alternates, so the resetting backend takes its
    // second connection within a few sessions.
    let mut sessions = 0;
    while resets.load(Ordering::SeqCst) < 2 && sessions < 20 {
        echoed_through(front_address, &format!("warmup-{sessions}"));
        sessions += 1;
    }
    let resets_at_mark = resets.load(Ordering::SeqCst);

    // Phase 2: every later session must be echoed, none reset.
    let served = (0..LATER_SESSIONS)
        .filter(|i| echoed_through(front_address, &format!("session-{i}")))
        .count();
    let resets_after = resets.load(Ordering::SeqCst);
    let [layer4_errors, marked_down] =
        cluster_counts(&mut worker, &[PASSIVE_ERRORS_LAYER4, PASSIVE_MARKED_DOWN])[..]
    else {
        unreachable!("two names, two counts")
    };

    stop_backends.store(true, Ordering::SeqCst);
    reset_thread.join().expect("reset backend thread");
    echo_thread.join().expect("echo backend thread");
    stop(worker);

    println!(
        "layer4: {resets_at_mark} resets in {sessions} sessions, then {served}/{LATER_SESSIONS} \
         served and {resets_after} resets in all, {PASSIVE_ERRORS_LAYER4}={layer4_errors}, \
         {PASSIVE_MARKED_DOWN}={marked_down}"
    );
    if resets_at_mark != 2 {
        println!("the resetting backend never took its two connections");
        State::Fail
    } else if served != LATER_SESSIONS || resets_after != 2 {
        println!("the resetting backend was still selected after its second reset");
        State::Fail
    } else if layer4_errors != 2 || marked_down != 1 {
        println!("expected exactly 2 layer-4 errors and 1 mark");
        State::Fail
    } else {
        State::Success
    }
}

#[test]
fn test_passive_layer4_resets_take_a_tcp_backend_out() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "observe = layer4: two backend resets take a TCP backend out",
            try_layer4_resets_take_a_tcp_backend_out,
        ),
        State::Success
    );
}

// ---------------------------------------------------------------------------
// `backend.available`
// ---------------------------------------------------------------------------

/// What ends one of the two reasons that keep the backend of
/// [`try_backend_available_waits_for`] out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cure {
    /// The health check passes.
    Check,
    /// A connection is accepted.
    Connection,
}

/// The value that the worker holds for the metric `name`, a proxy-level one or
/// one of `cluster_0`: a count or a gauge. An absent one reads as `None`.
pub(super) fn metric(worker: &mut Worker, name: &str) -> Option<i64> {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        metric_names: vec![name.to_owned()],
        ..Default::default()
    }));
    let response = loop {
        let response = worker.read_proxy_response()?;
        if response.id == worker.command_id.last {
            break response;
        }
    };
    let Some(ContentType::WorkerMetrics(metrics)) = response.content?.content_type else {
        return None;
    };
    let of_cluster = metrics.clusters.get("cluster_0");
    let of_cluster = of_cluster.and_then(|cluster| cluster.cluster.get(name));
    match of_cluster.or(metrics.proxy.get(name))?.inner.as_ref()? {
        filtered_metrics::Inner::Count(count) => Some(*count),
        filtered_metrics::Inner::Gauge(gauge) => i64::try_from(*gauge).ok(),
        _ => None,
    }
}

/// Run `step` until the metric `name` reaches 1, or the budget runs out.
fn reaches_one(worker: &mut Worker, name: &str, mut step: impl FnMut()) -> bool {
    let deadline = Instant::now() + VERDICT_BUDGET;
    while Instant::now() < deadline {
        step();
        if metric(worker, name) == Some(1) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

/// The only backend of a cluster is out for its health check, which is
/// refused, and for its failed connections: one is enough (`error_limit = 1`).
/// Then `first` ends one of the two reasons, and the other one ends later.
fn try_backend_available_waits_for(first: Cure) -> State {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_config();
    let name = format!("AVAILABLE-{first:?}");
    let (mut worker, _) = setup_async_test(name, config, listeners, state, front_address, 0, false);
    let (address, probed) = (
        create_unbound_local_address(),
        create_unbound_local_address(),
    );
    send_and_expect_ok(
        &mut worker,
        RequestType::AddCluster(Cluster {
            error_limit: Some(1),
            health_check: Some(HealthCheckConfig {
                healthy_threshold: 1,
                unhealthy_threshold: 1,
                mode: HealthCheckMode::Tcp as i32,
                port: Some(probed.port().into()),
                ..reinstating_health_check()
            }),
            ..Worker::default_cluster("cluster_0")
        }),
    );
    send_and_expect_ok(
        &mut worker,
        RequestType::AddBackend(Worker::default_backend(
            "cluster_0",
            "cluster_0-0",
            address,
            None,
        )),
    );
    let request = || {
        request_through(front_address);
    };
    let out = reaches_one(&mut worker, health_check::DOWN, || {})
        && reaches_one(&mut worker, DOWN, request)
        && metric(&mut worker, AVAILABLE) == Some(0);

    let mut listeners = Vec::new();
    let mut backends = Vec::new();
    let mut cure = |cure: Cure, worker: &mut Worker| match cure {
        Cure::Check => {
            listeners.push(bind_std_listener(probed, "probed port"));
            reaches_one(worker, health_check::UP, || {})
        }
        Cure::Connection => {
            let healthy = Arc::new(AtomicBool::new(true));
            backends.push(spawn_switchable_backend(
                "BACKEND", address, "pong", healthy,
            ));
            reaches_one(worker, UP, request)
        }
    };
    let last = match first {
        Cure::Check => Cure::Connection,
        Cure::Connection => Cure::Check,
    };
    let half_back = out && cure(first, &mut worker);
    let halfway = metric(&mut worker, AVAILABLE);
    let back = half_back && cure(last, &mut worker);
    let end = metric(&mut worker, AVAILABLE);

    stop(worker);
    for mut backend in backends {
        backend.stop_and_get_aggregator();
    }

    println!(
        "{AVAILABLE}: out={out}, then {first:?}={half_back} and it reads {halfway:?}, \
         then {last:?}={back} and it reads {end:?}"
    );
    if !back {
        println!("the backend did not go out and come back as the test needs");
        State::Fail
    } else if (halfway, end) != (Some(0), Some(1)) {
        println!("the gauge must read 0 until both reasons end, then 1");
        State::Fail
    } else {
        State::Success
    }
}

#[test]
fn test_backend_available_waits_for_a_connection_once_the_check_passes() {
    assert_eq!(try_backend_available_waits_for(Cure::Check), State::Success);
}

#[test]
fn test_backend_available_waits_for_the_check_once_a_connection_is_accepted() {
    assert_eq!(
        try_backend_available_waits_for(Cure::Connection),
        State::Success
    );
}
