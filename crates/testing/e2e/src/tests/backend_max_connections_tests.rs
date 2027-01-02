//! End-to-end tests for per-backend connection caps (sozu-proxy/sozu#1984).
//!
//! A backend at its `max_connections` takes no new connection from its
//! worker: new connections go to backends below their cap, and when every
//! backend is at its cap the worker refuses without dialing one: HTTP answers
//! `503`, TCP closes the client connection. A slot frees when a connection to
//! the backend closes.
//!
//! Every test runs one worker, so the per-worker cap is the whole bound. The
//! connections are held open by the mock backends, which never answer until
//! told to, so the caps are reached deterministically. Ports come from the
//! registry; nothing waits on a fixed sleep: each step polls a socket against
//! a deadline.

use std::{
    collections::HashMap,
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddBackend, Cluster, ListenerType, LoadBalancingAlgorithms,
        QueryMetricsOptions, ResponseStatus, filtered_metrics, request::RequestType,
        response_content::ContentType,
    },
};

use crate::{
    http_utils::http_ok_response,
    mock::{client::Client, sync_backend::Backend as SyncBackend},
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, setup_test, tests::create_local_address},
};

const CLUSTER: &str = "cluster_0";
/// How long a step may take before the test fails.
const STEP: Duration = Duration::from_secs(5);
/// Metric names, as `sozu_lib::metrics::names::backend` declares them.
const EXHAUSTED: &str = "backend.max_connections.exhausted";
const SKIPPED: &str = "backend.max_connections.skipped";

/// Accept the next connection the worker opens to `backend` as `client_id`,
/// or give up at `deadline`. The listener gives up after `EVENT_BUDGET`,
/// so this polls.
fn accept_within(backend: &mut SyncBackend, client_id: usize, deadline: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < deadline {
        if backend.accept(client_id) {
            return true;
        }
    }
    false
}

/// Accept the next connection the worker opens to either backend as
/// `client_id`, returning which backend took it.
fn accept_on_either(backends: &mut [SyncBackend; 2], client_id: usize) -> Option<usize> {
    let started = Instant::now();
    while started.elapsed() < STEP {
        for (index, backend) in backends.iter_mut().enumerate() {
            if backend.accept(client_id) {
                return Some(index);
            }
        }
    }
    None
}

/// Whether the peer of `stream` closed it (EOF or reset) within `deadline`,
/// without sending a byte first.
fn closed_within(stream: &mut TcpStream, deadline: Duration) -> bool {
    stream
        .set_read_timeout(Some(Duration::from_millis(50)))
        .expect("set a read timeout");
    let started = Instant::now();
    let mut buf = [0u8; 256];
    while started.elapsed() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => return true,
            Ok(read) => {
                println!("expected a close, read {read} bytes");
                return false;
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(error) => {
                println!("closed by an error: {error}");
                return true;
            }
        }
    }
    false
}

/// Whether the peer of `stream` closed it (EOF or reset) within `deadline`,
/// reading past whatever bytes it still had to deliver.
fn drained_to_close(stream: &mut TcpStream, deadline: Duration) -> bool {
    let started = Instant::now();
    let mut buf = [0u8; 256];
    while started.elapsed() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return true,
        }
    }
    false
}

/// The address of the worker on the connection `client_id` of `backend`: two
/// requests that come from the same one share a connection.
fn peer_of(backend: &SyncBackend, client_id: usize) -> Option<SocketAddr> {
    backend.clients.get(&client_id)?.peer_addr().ok()
}

/// Read bytes from `stream` until one line ends or `deadline` passes, and
/// return the status code of the HTTP/1 status line read.
fn status_within(stream: &mut TcpStream, deadline: Duration) -> Option<u16> {
    let started = Instant::now();
    let mut acc = Vec::new();
    let mut buf = [0u8; 1024];
    while started.elapsed() < deadline {
        if let Some(end) = acc.windows(2).position(|pair| pair == b"\r\n") {
            let line = String::from_utf8_lossy(&acc[..end]).into_owned();
            return line.split(' ').nth(1)?.parse().ok();
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => acc.extend_from_slice(&buf[..read]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    println!("no status line: {:?}", String::from_utf8_lossy(&acc));
    None
}

/// The cluster-labelled counters of `cluster_id`.
fn cluster_counters(worker: &mut Worker, cluster_id: &str) -> HashMap<String, i64> {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![cluster_id.to_owned()],
        backend_ids: vec![],
        metric_names: vec![],
        no_clusters: false,
        workers: false,
    }));
    let Some(response) = worker.read_proxy_response() else {
        return HashMap::new();
    };
    if response.status != ResponseStatus::Ok as i32 {
        return HashMap::new();
    }
    let Some(ContentType::WorkerMetrics(metrics)) =
        response.content.and_then(|content| content.content_type)
    else {
        return HashMap::new();
    };
    metrics
        .clusters
        .get(cluster_id)
        .map(|cluster| {
            cluster
                .cluster
                .iter()
                .filter_map(|(name, metric)| match metric.inner {
                    Some(filtered_metrics::Inner::Count(value)) => Some((name.to_owned(), value)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn backend_order(address: SocketAddr, index: usize, max_connections: Option<u32>) -> AddBackend {
    AddBackend {
        max_connections,
        ..Worker::default_backend(CLUSTER, format!("{CLUSTER}-{index}"), address, None)
    }
}

/// A worker with a TCP listener and a `ROUND_ROBIN` cluster of two backends,
/// each capped at `max_connections`, and the two bound mock backends.
fn setup_tcp(name: &str, max_connections: Option<u32>) -> (Worker, [SyncBackend; 2], SocketAddr) {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_tcp_config(front_address);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddTcpListener(
        ListenerBuilder::new_tcp(front_address.into())
            .to_tcp(None)
            .expect("a TCP listener config"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Tcp.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        load_balancing: LoadBalancingAlgorithms::RoundRobin as i32,
        ..Worker::default_cluster(CLUSTER)
    }));
    worker.send_proxy_request_type(RequestType::AddTcpFrontend(Worker::default_tcp_frontend(
        CLUSTER,
        front_address,
    )));
    let backends = [0, 1].map(|index| {
        let address = create_local_address();
        worker.send_proxy_request_type(RequestType::AddBackend(backend_order(
            address,
            index,
            max_connections,
        )));
        let mut backend = SyncBackend::new(format!("BACKEND_{index}"), address, "pong");
        backend.connect();
        backend
    });
    worker.read_to_last();
    (worker, backends, front_address)
}

fn tcp_client(front_address: SocketAddr, payload: &[u8]) -> TcpStream {
    let mut stream = TcpStream::connect(front_address).expect("connect to the TCP frontend");
    stream
        .set_write_timeout(Some(Duration::from_millis(500)))
        .expect("set a write timeout");
    stream.write_all(payload).expect("send the first bytes");
    stream
}

/// Two TCP backends capped at one connection each: two long connections land
/// on one backend each, the third is closed without a dial, and closing one
/// connection frees its backend for the next client.
fn try_tcp_backends_at_their_cap_refuse_the_next_connection() -> State {
    let (mut worker, mut backends, front_address) = setup_tcp("TCP-MAXCONN", Some(1));

    let mut first = Client::new("first", front_address, "first");
    first.connect();
    first.send();
    let Some(first_backend) = accept_on_either(&mut backends, 0) else {
        println!("the first connection reached no backend");
        return State::Fail;
    };
    let _second = tcp_client(front_address, b"second");
    let Some(second_backend) = accept_on_either(&mut backends, 1) else {
        println!("the second connection reached no backend");
        return State::Fail;
    };
    if first_backend == second_backend {
        println!("backend {first_backend} took two connections over its cap of one");
        return State::Fail;
    }

    // Both backends are full: the third client is closed, and neither
    // backend sees a connection.
    let mut third = tcp_client(front_address, b"third");
    if !closed_within(&mut third, STEP) {
        println!("the third connection was not closed");
        return State::Fail;
    }
    for backend in backends.iter_mut() {
        if backend.accept(2) {
            println!("{} was dialed although it is at its cap", backend.name);
            return State::Fail;
        }
    }
    let counters = cluster_counters(&mut worker, CLUSTER);
    if counters.get(EXHAUSTED).copied().unwrap_or(0) < 1 {
        println!("{EXHAUSTED} not counted: {counters:?}");
        return State::Fail;
    }

    // The first client resets its connection: the worker closes the whole
    // session and releases its backend's slot in the same close
    // (`TcpSession::remove_backend`, `crates/proto/src/tcp.rs`), so once the backend
    // sees the close the next client is served there.
    first.reset();
    let Some(stream) = backends[first_backend].clients.get_mut(&0) else {
        return State::Fail;
    };
    if !drained_to_close(stream, STEP) {
        println!("the worker never closed the first backend connection");
        return State::Fail;
    }
    let _fourth = tcp_client(front_address, b"fourth");
    if !accept_within(&mut backends[first_backend], 3, STEP) {
        println!("the freed backend did not take the next connection");
        return State::Fail;
    }

    worker.hard_stop();
    worker.wait_for_server_stop();
    State::Success
}

#[test]
fn tcp_backends_at_their_cap_refuse_the_next_connection() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "TCP backends at their connection cap refuse the next connection",
            try_tcp_backends_at_their_cap_refuse_the_next_connection
        ),
        State::Success
    );
}

/// The same cluster without a cap serves the third connection: a cap that
/// is not configured changes nothing.
fn try_tcp_backends_without_a_cap_serve_every_connection() -> State {
    let (mut worker, mut backends, front_address) = setup_tcp("TCP-NO-MAXCONN", None);

    let mut clients = Vec::new();
    for client_id in 0..3 {
        clients.push(tcp_client(front_address, b"held"));
        if accept_on_either(&mut backends, client_id).is_none() {
            println!("connection {client_id} reached no backend without a cap");
            return State::Fail;
        }
    }
    let counters = cluster_counters(&mut worker, CLUSTER);
    if counters.contains_key(EXHAUSTED) || counters.contains_key(SKIPPED) {
        println!("an uncapped cluster counted a cap: {counters:?}");
        return State::Fail;
    }

    worker.hard_stop();
    worker.wait_for_server_stop();
    State::Success
}

#[test]
fn tcp_backends_without_a_cap_serve_every_connection() {
    assert_eq!(
        repeat_until_error_or(
            2,
            "TCP backends without a connection cap serve every connection",
            try_tcp_backends_without_a_cap_serve_every_connection
        ),
        State::Success
    );
}

/// An HTTP cluster whose default caps each of its two backends at one
/// connection: two requests the backends hold take one backend each, the
/// third is answered `503` without a dial, and a backend whose connection is at
/// rest serves the next request on it, whoever sends it.
fn try_http_backends_at_their_cap_answer_503() -> State {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_config();
    let (mut worker, addresses) = setup_test(
        "HTTP-MAXCONN",
        config,
        listeners,
        state,
        front_address,
        2,
        false,
    );
    // An upsert of the cluster, as `sozu cluster add` would send it: the
    // default reaches the backends already registered.
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        load_balancing: LoadBalancingAlgorithms::RoundRobin as i32,
        max_connections_per_backend: Some(1),
        ..Worker::default_cluster(CLUSTER)
    }));
    worker.read_to_last();
    let mut backends = [0, 1].map(|index| {
        let mut backend = SyncBackend::new(
            format!("BACKEND_{index}"),
            addresses[index],
            http_ok_response(format!("pong{index}")),
        );
        backend.connect();
        backend
    });
    let request = "GET /api HTTP/1.1\r\nHost: localhost\r\n\r\n";

    let mut first = Client::new("first", front_address, request);
    first.connect();
    first.send();
    let Some(first_backend) = accept_on_either(&mut backends, 0) else {
        println!("the first request reached no backend");
        return State::Fail;
    };
    let mut second = Client::new("second", front_address, request);
    second.connect();
    second.send();
    let Some(second_backend) = accept_on_either(&mut backends, 1) else {
        println!("the second request reached no backend");
        return State::Fail;
    };
    if first_backend == second_backend {
        println!("backend {first_backend} took two connections over its cap of one");
        return State::Fail;
    }

    let mut third = Client::new("third", front_address, request);
    third.connect();
    third.send();
    let status = third
        .stream
        .as_mut()
        .and_then(|stream| status_within(stream, STEP));
    if status != Some(503) {
        println!("the third request got {status:?}, expected 503");
        return State::Fail;
    }
    for backend in backends.iter_mut() {
        if backend.accept(2) {
            println!("{} was dialed although it is at its cap", backend.name);
            return State::Fail;
        }
    }
    let counters = cluster_counters(&mut worker, CLUSTER);
    if counters.get(EXHAUSTED).copied().unwrap_or(0) < 1 {
        println!("{EXHAUSTED} not counted: {counters:?}");
        return State::Fail;
    }

    // The first backend answers and its client leaves. The worker keeps the
    // connection to the backend, and the next request takes it: the cap of one
    // leaves no room for another.
    backends[first_backend].receive(0);
    backends[first_backend].send(0);
    if first.receive_response(STEP).is_none() {
        println!("the first request was not answered");
        return State::Fail;
    }
    first.disconnect();
    let at_rest = peer_of(&backends[first_backend], 0);
    let mut fourth = Client::new("fourth", front_address, request);
    fourth.connect();
    fourth.send();
    if !accept_within(&mut backends[first_backend], 3, STEP) {
        println!("the freed backend did not take the next request");
        return State::Fail;
    }
    let taken = peer_of(&backends[first_backend], 3);
    if at_rest.is_none() || taken != at_rest {
        println!("the next request came from {taken:?}, the connection at rest is {at_rest:?}");
        return State::Fail;
    }
    backends[first_backend].receive(3);
    backends[first_backend].send(3);
    match fourth.receive_response(STEP) {
        Some(response) if response.starts_with("HTTP/1.1 200") => {}
        other => {
            println!("the fourth request got {other:?}");
            return State::Fail;
        }
    }

    worker.hard_stop();
    worker.wait_for_server_stop();
    State::Success
}

#[test]
fn http_backends_at_their_cap_answer_503() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "HTTP backends at their connection cap answer 503",
            try_http_backends_at_their_cap_answer_503
        ),
        State::Success
    );
}
