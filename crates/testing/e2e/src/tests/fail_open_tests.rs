//! End-to-end tests for `fail_open = false` (sozu-proxy/sozu#1986).
//!
//! By default a cluster whose backends are all marked down by their health
//! check fails open: selection routes to them anyway. A cluster with
//! `fail_open = false` refuses instead — HTTP answers 503, TCP closes the
//! connection, UDP admits no new flow — contacts no backend, and counts each
//! refusal in `backends.fail_closed`. Traffic resumes as soon as one backend
//! is marked up again.
//!
//! The health checks here run in `TCP` mode against a probe `port` that
//! differs from the data port: the probe port is unbound at first, so every
//! probe is refused and every backend is marked down, while the data port is
//! a real backend that counts every connection it accepts. Binding the probe
//! port later is what marks the backends up. "No backend is contacted" is
//! therefore an exact count, not an inference from the answers.
//!
//! The verdicts are read from the worker's counters (`health_check.down` /
//! `up`, `udp.backend.health`), never waited for with a fixed sleep.

use std::{
    io::{ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::{Config, ListenerBuilder},
    proto::command::{
        ActivateListener, Cluster, HealthCheckConfig, HealthCheckMode, ListenerType,
        LoadBalancingAlgorithms, QueryMetricsOptions, filtered_metrics, request::RequestType,
        response_content::ContentType,
    },
};
use sozu_lib::metrics::names;

use crate::{
    mock::{client::Client, udp_backend::UdpBackend, udp_client::UdpClient},
    port_registry::bind_std_listener,
    sozu::worker::Worker,
    tests::{
        State, repeat_until_error_or,
        tests::{create_local_address, create_unbound_local_address},
    },
    threads::ended_cleanly,
};

const CLUSTER: &str = "cluster_0";

/// Upper bound for a counter to reach its target. Probes run every second
/// with a one-second timeout and flip a backend on one result; the margin
/// absorbs a loaded CI host.
const VERDICT_BUDGET: Duration = Duration::from_secs(15);

/// How long a client waits for the proxy to answer or close.
const ANSWER_BUDGET: Duration = Duration::from_secs(5);

/// Requests sent while every backend is down.
const REFUSED_REQUESTS: i64 = 3;

const HTTP_REQUEST: &str =
    "GET /fail-open HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
const HTTP_ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
const TCP_REQUEST: &[u8] = b"ping";
const TCP_ANSWER: &[u8] = b"pong";

/// Which proxy fronts the test cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Front {
    Http,
    Tcp,
}

impl Front {
    /// Whether `request` holds everything the backend waits for before it
    /// answers.
    fn request_complete(self, request: &[u8]) -> bool {
        match self {
            Front::Http => request.windows(4).any(|window| window == b"\r\n\r\n"),
            Front::Tcp => request.ends_with(TCP_REQUEST),
        }
    }

    fn answer(self) -> &'static [u8] {
        match self {
            Front::Http => HTTP_ANSWER,
            Front::Tcp => TCP_ANSWER,
        }
    }
}

/// A backend on a data port that counts every connection it accepts, and
/// answers each one once its request is complete, then closes it.
struct CountingBackend {
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl CountingBackend {
    fn spawn(address: SocketAddr, front: Front) -> Self {
        let listener = bind_std_listener(address, "fail-open counting backend");
        listener
            .set_nonblocking(true)
            .expect("could not make the backend listener nonblocking");
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (accepted, stop) = (accepted.clone(), stop.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            accepted.fetch_add(1, Ordering::AcqRel);
                            serve(stream, front);
                        }
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return,
                    }
                }
            })
        };
        Self {
            accepted,
            stop,
            thread: Some(thread),
        }
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::Acquire)
    }
}

impl Drop for CountingBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            ended_cleanly("CountingBackend", thread.join());
        }
    }
}

/// Read the request until `front` says it is complete, answer, close.
fn serve(mut stream: TcpStream, front: Front) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut request = Vec::new();
    let mut buf = [0u8; 1024];
    while !front.request_complete(&request) {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend_from_slice(&buf[..n]),
        }
    }
    let _ = stream.write_all(front.answer());
    let _ = stream.shutdown(Shutdown::Write);
}

/// A `TCP`-mode health check on `probe_port`, one result per transition.
fn probe_on(probe_port: u16) -> HealthCheckConfig {
    HealthCheckConfig {
        uri: "/livez".to_owned(),
        interval: 1,
        timeout: 1,
        healthy_threshold: 1,
        unhealthy_threshold: 1,
        expected_status: 0,
        mode: HealthCheckMode::Tcp as i32,
        accepted_statuses: Vec::new(),
        port: Some(u32::from(probe_port)),
        headers: Vec::new(),
        method: None,
        tls: None,
        alpn: None,
    }
}

fn cluster(fail_open: Option<bool>, probe: SocketAddr) -> Cluster {
    Cluster {
        load_balancing: LoadBalancingAlgorithms::RoundRobin as i32,
        health_check: Some(probe_on(probe.port())),
        fail_open,
        ..Worker::default_cluster(CLUSTER)
    }
}

/// The worker's proxy-level counters `names`, an absent one reading 0.
///
/// The health checker queues events on the command channel as backends go
/// down, so the responses are read up to the one answering this query.
fn proxy_counters<const N: usize>(worker: &mut Worker, names: [&str; N]) -> [i64; N] {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![],
        backend_ids: vec![],
        metric_names: names.iter().map(|name| (*name).to_owned()).collect(),
        no_clusters: true,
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
    let Some(ContentType::WorkerMetrics(metrics)) =
        response.content.and_then(|content| content.content_type)
    else {
        panic!("the metrics query must answer with worker metrics");
    };
    names.map(
        |name| match metrics.proxy.get(name).and_then(|m| m.inner.as_ref()) {
            Some(filtered_metrics::Inner::Count(value)) => *value,
            _ => 0,
        },
    )
}

/// Poll the counter `name` until it reaches `target` or the budget runs out;
/// returns the last sample.
fn wait_for_counter(worker: &mut Worker, name: &str, target: i64) -> i64 {
    let deadline = Instant::now() + VERDICT_BUDGET;
    loop {
        let [value] = proxy_counters(worker, [name]);
        if value >= target || Instant::now() >= deadline {
            return value;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// A worker fronting [`CLUSTER`] over `front`, with two counting backends
/// whose health check probes `probe`, unbound for now.
struct Setup {
    worker: Worker,
    front: SocketAddr,
    probe: SocketAddr,
    backends: Vec<CountingBackend>,
}

impl Setup {
    fn new(name: &str, front_kind: Front, fail_open: Option<bool>) -> Self {
        let front = create_local_address();
        let (config, listeners, state) = match front_kind {
            Front::Http => Worker::empty_http_config(front),
            Front::Tcp => Worker::empty_tcp_config(front),
        };
        let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);
        match front_kind {
            Front::Http => worker.send_proxy_request_type(RequestType::AddHttpListener(
                ListenerBuilder::new_http(front.into())
                    .to_http(None)
                    .expect("test http listener config must build"),
            )),
            Front::Tcp => worker.send_proxy_request_type(RequestType::AddTcpListener(
                ListenerBuilder::new_tcp(front.into())
                    .to_tcp(None)
                    .expect("test tcp listener config must build"),
            )),
        }
        worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: front.into(),
            proxy: match front_kind {
                Front::Http => ListenerType::Http.into(),
                Front::Tcp => ListenerType::Tcp.into(),
            },
            from_scm: false,
        }));
        // Unbound, so every probe is refused until the test binds it.
        let probe = create_unbound_local_address();
        worker.send_proxy_request_type(RequestType::AddCluster(cluster(fail_open, probe)));
        match front_kind {
            Front::Http => worker.send_proxy_request_type(RequestType::AddHttpFrontend(
                Worker::default_http_frontend(CLUSTER, front),
            )),
            Front::Tcp => worker.send_proxy_request_type(RequestType::AddTcpFrontend(
                Worker::default_tcp_frontend(CLUSTER, front),
            )),
        }
        let backends = (0..2)
            .map(|index| {
                let address = create_local_address();
                let backend = CountingBackend::spawn(address, front_kind);
                worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
                    CLUSTER,
                    format!("{CLUSTER}-{index}"),
                    address,
                    None,
                )));
                backend
            })
            .collect();
        worker.read_to_last();
        Self {
            worker,
            front,
            probe,
            backends,
        }
    }

    fn accepted(&self) -> usize {
        self.backends.iter().map(CountingBackend::accepted).sum()
    }

    /// Wait until the probes marked both backends down.
    fn wait_until_all_down(&mut self) -> bool {
        wait_for_counter(&mut self.worker, names::health_check::DOWN, 2) >= 2
    }

    /// Bind the probe port, so the next probes pass, and wait until a
    /// backend is marked up. The listener must outlive the test's last
    /// request.
    fn recover(&mut self) -> (TcpListener, bool) {
        let listener = bind_std_listener(self.probe, "fail-open probe port");
        let up = wait_for_counter(&mut self.worker, names::health_check::UP, 1) >= 1;
        (listener, up)
    }

    fn stop(self) -> bool {
        let Self {
            mut worker,
            backends,
            ..
        } = self;
        worker.soft_stop();
        let stopped = worker.wait_for_server_stop();
        drop(backends);
        stopped
    }
}

/// One HTTP request on a connection of its own, the response read until the
/// proxy closes it.
fn http_exchange(front: SocketAddr) -> Option<String> {
    let mut client = Client::new("fail-open-client", front, HTTP_REQUEST);
    client.connect();
    client.send();
    client.receive_until_eof(ANSWER_BUDGET)
}

/// What the proxy did with one TCP connection.
#[derive(Debug, PartialEq, Eq)]
enum TcpOutcome {
    /// Closed (FIN or RST) without writing a byte.
    Closed,
    /// Wrote these bytes, then closed.
    Answered(Vec<u8>),
    /// Neither answered nor closed within the budget.
    Silent,
}

/// One TCP connection: send the request, read until the proxy closes.
fn tcp_exchange(front: SocketAddr) -> TcpOutcome {
    let mut stream = TcpStream::connect(front).expect("the TCP frontend accepts");
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("could not bound reads");
    // The proxy may already have closed: a failed write is the refusal the
    // read below observes.
    let _ = stream.write_all(TCP_REQUEST);
    let started = Instant::now();
    let mut received = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ) =>
            {
                break;
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                    && started.elapsed() < ANSWER_BUDGET => {}
            Err(_) => return TcpOutcome::Silent,
        }
    }
    if received.is_empty() {
        TcpOutcome::Closed
    } else {
        TcpOutcome::Answered(received)
    }
}

/// HTTP: every backend down and `fail_open = false` → each request is
/// answered 503, no backend accepts a connection, each refusal counts in
/// `backends.fail_closed` and none in `backends.fail_open`. Binding the probe
/// port marks the backends up and the next request is served.
///
/// TO SEE THIS RED: delete the `if !self.fail_open` branch of
/// `BackendList::select_tiers` (`crates/proto/src/backends.rs`); the requests fail
/// open and reach a backend.
fn try_http_fail_closed_answers_503_until_a_backend_recovers() -> State {
    let mut setup = Setup::new("FAIL-CLOSED-HTTP", Front::Http, Some(false));
    if !setup.wait_until_all_down() {
        println!("the probes never marked both backends down");
        setup.stop();
        return State::Fail;
    }
    let [open_before, closed_before] = proxy_counters(
        &mut setup.worker,
        [names::backend::FAIL_OPEN, names::backend::FAIL_CLOSED],
    );
    let refusals: Vec<Option<String>> = (0..REFUSED_REQUESTS)
        .map(|_| http_exchange(setup.front))
        .collect();
    let all_503 = refusals.iter().all(|response| {
        response
            .as_deref()
            .is_some_and(|response| response.starts_with("HTTP/1.1 503"))
    });
    let contacted_while_down = setup.accepted();
    let [open_after, closed_after] = proxy_counters(
        &mut setup.worker,
        [names::backend::FAIL_OPEN, names::backend::FAIL_CLOSED],
    );

    let (_probe_listener, up) = setup.recover();
    let served = http_exchange(setup.front);
    let recovered = up
        && served.as_deref().is_some_and(|response| {
            response.starts_with("HTTP/1.1 200") && response.ends_with("ok")
        });
    let contacted_after = setup.accepted();

    let refused = all_503
        && contacted_while_down == 0
        && closed_after - closed_before == REFUSED_REQUESTS
        && open_after == open_before;
    if !(refused && recovered && contacted_after == 1) {
        println!(
            "refusals {refusals:?}, backend connections while down {contacted_while_down}, \
             fail_closed {closed_before} -> {closed_after}, fail_open {open_before} -> \
             {open_after}; after recovery (up {up}): {served:?}, backend connections \
             {contacted_after}"
        );
    }
    let stopped = setup.stop();
    if refused && recovered && contacted_after == 1 && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_http_fail_closed_answers_503_until_a_backend_recovers() {
    // One run: the verdicts are read from counters and the assertions are
    // exact counts, so a second run would prove nothing more.
    assert_eq!(
        repeat_until_error_or(
            1,
            "fail_open = false: HTTP answers 503 until a backend recovers",
            try_http_fail_closed_answers_503_until_a_backend_recovers,
        ),
        State::Success
    );
}

/// TCP: every backend down and `fail_open = false` → each connection is
/// closed without a byte, no backend accepts a connection, each refusal
/// counts; once a backend is marked up the next connection is proxied.
fn try_tcp_fail_closed_closes_until_a_backend_recovers() -> State {
    let mut setup = Setup::new("FAIL-CLOSED-TCP", Front::Tcp, Some(false));
    if !setup.wait_until_all_down() {
        println!("the probes never marked both backends down");
        setup.stop();
        return State::Fail;
    }
    let [closed_before] = proxy_counters(&mut setup.worker, [names::backend::FAIL_CLOSED]);
    let refusals: Vec<TcpOutcome> = (0..REFUSED_REQUESTS)
        .map(|_| tcp_exchange(setup.front))
        .collect();
    let all_closed = refusals
        .iter()
        .all(|outcome| *outcome == TcpOutcome::Closed);
    let contacted_while_down = setup.accepted();
    let [closed_after] = proxy_counters(&mut setup.worker, [names::backend::FAIL_CLOSED]);

    let (_probe_listener, up) = setup.recover();
    let served = tcp_exchange(setup.front);
    let recovered = up && served == TcpOutcome::Answered(TCP_ANSWER.to_vec());
    let contacted_after = setup.accepted();

    let refused =
        all_closed && contacted_while_down == 0 && closed_after - closed_before == REFUSED_REQUESTS;
    if !(refused && recovered && contacted_after == 1) {
        println!(
            "refusals {refusals:?}, backend connections while down {contacted_while_down}, \
             fail_closed {closed_before} -> {closed_after}; after recovery (up {up}): \
             {served:?}, backend connections {contacted_after}"
        );
    }
    let stopped = setup.stop();
    if refused && recovered && contacted_after == 1 && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_tcp_fail_closed_closes_until_a_backend_recovers() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "fail_open = false: TCP closes until a backend recovers",
            try_tcp_fail_closed_closes_until_a_backend_recovers,
        ),
        State::Success
    );
}

/// The setting is hot: re-sending `AddCluster` without `fail_open` (the
/// health check unchanged, so the backends stay down) restores the default
/// fail-open — the request reaches a backend — and re-sending it with
/// `false` refuses again.
///
/// TO SEE THIS RED: in `Worker::add_cluster` (`crates/proto/src/server.rs`), call
/// `set_fail_open_for_cluster` only when the cluster carries `fail_open`;
/// the re-added cluster then keeps refusing.
fn try_re_adding_a_cluster_toggles_fail_open() -> State {
    let mut setup = Setup::new("FAIL-OPEN-TOGGLE", Front::Http, Some(false));
    if !setup.wait_until_all_down() {
        println!("the probes never marked both backends down");
        setup.stop();
        return State::Fail;
    }
    let closed = http_exchange(setup.front);

    let probe = setup.probe;
    setup
        .worker
        .send_proxy_request_type(RequestType::AddCluster(cluster(None, probe)));
    setup.worker.read_to_last();
    let [open_before] = proxy_counters(&mut setup.worker, [names::backend::FAIL_OPEN]);
    let opened = http_exchange(setup.front);
    let [open_after] = proxy_counters(&mut setup.worker, [names::backend::FAIL_OPEN]);
    let contacted = setup.accepted();

    setup
        .worker
        .send_proxy_request_type(RequestType::AddCluster(cluster(Some(false), probe)));
    setup.worker.read_to_last();
    let closed_again = http_exchange(setup.front);

    let is_503 = |response: &Option<String>| {
        response
            .as_deref()
            .is_some_and(|r| r.starts_with("HTTP/1.1 503"))
    };
    let ok = is_503(&closed)
        && opened
            .as_deref()
            .is_some_and(|r| r.starts_with("HTTP/1.1 200"))
        && open_after - open_before == 1
        && contacted == 1
        && is_503(&closed_again)
        && setup.accepted() == 1;
    if !ok {
        println!(
            "fail_open = false: {closed:?}; unset: {opened:?} (fail_open {open_before} -> \
             {open_after}, backend connections {contacted}); false again: {closed_again:?}"
        );
    }
    let stopped = setup.stop();
    if ok && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_re_adding_a_cluster_toggles_fail_open() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "fail_open is hot-updated by AddCluster",
            try_re_adding_a_cluster_toggles_fail_open,
        ),
        State::Success
    );
}

/// UDP, through the legacy `udp.health.fail_open = false` the issue found
/// ignored: with the UDP prober marking the only backend down, a new flow is
/// not admitted and the backend receives nothing; once the companion TCP
/// port answers, the next flow is proxied.
#[test]
fn test_udp_legacy_fail_open_false_drops_new_flows_until_a_backend_recovers() {
    let front = create_unbound_local_address();
    let backend_address = create_unbound_local_address();
    let probe = create_unbound_local_address();
    let backend = UdpBackend::bind("A", backend_address, 1).spawn();

    let directory = tempfile::tempdir().expect("create the configuration directory");
    let config_path = directory.path().join("config.toml");
    let probe_port = probe.port();
    std::fs::write(
        &config_path,
        format!(
            r#"
activate_listeners = true

[[listeners]]
protocol = "udp"
address = "{front}"
front_timeout = 60
back_timeout = 60

[clusters.{CLUSTER}]
protocol = "tcp"
load_balancing = "ROUND_ROBIN"
frontends = [{{ address = "{front}" }}]
backends = [{{ address = "{backend_address}", backend_id = "A" }}]

[clusters.{CLUSTER}.udp.health]
mode = "TCP_PROBE"
tcp_port = {probe_port}
rise = 1
fall = 1
probe_interval_seconds = 1
probe_timeout_seconds = 1
fail_open = false
"#
        ),
    )
    .expect("write the UDP configuration");
    let config = Config::load_from_path(config_path.to_str().expect("UTF-8 configuration path"))
        .expect("load the UDP configuration");
    let (server_config, listeners, state) = Worker::empty_config();
    let mut worker =
        Worker::start_new_worker_owned("FAIL-CLOSED-UDP", server_config, listeners, state);
    for request in config
        .generate_config_messages()
        .expect("generate UDP configuration requests")
    {
        worker.send_proxy_request(request.content);
    }
    worker.read_to_last();

    // One transition: the backend marked down.
    let transitions = wait_for_counter(&mut worker, names::udp::BACKEND_HEALTH, 1);
    assert_eq!(transitions, 1, "the UDP prober must mark the backend down");
    let [closed_before] = proxy_counters(&mut worker, [names::backend::FAIL_CLOSED]);
    let refused = UdpClient::new("FAIL-CLOSED-UDP-0", front);
    refused.send(b"echo");
    let reply = refused.recv_string(Duration::from_secs(1));
    let [closed_after] = proxy_counters(&mut worker, [names::backend::FAIL_CLOSED]);
    assert_eq!(reply, None, "a new flow must not be admitted");
    assert_eq!(
        backend.requests_received(),
        0,
        "the backend must receive nothing"
    );
    assert!(
        closed_after > closed_before,
        "the refusal must count in backends.fail_closed ({closed_before} -> {closed_after})"
    );

    // The companion TCP port answers: the backend is marked up again.
    let _probe_listener = bind_std_listener(probe, "UDP companion probe port");
    let transitions = wait_for_counter(&mut worker, names::udp::BACKEND_HEALTH, 2);
    assert_eq!(transitions, 2, "the UDP prober must mark the backend up");
    let served = UdpClient::new("FAIL-CLOSED-UDP-1", front);
    served.send(b"echo");
    assert_eq!(
        served.recv_string(Duration::from_secs(2)).as_deref(),
        Some("A:echo"),
        "a new flow is admitted once the backend is up"
    );

    worker.hard_stop();
    assert!(worker.wait_for_server_stop(), "UDP worker did not stop");
    backend.stop();
}
