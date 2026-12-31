//! End-to-end tests for `load_metric = "REQUESTS"` on a TCP cluster
//! (sozu-proxy/sozu#1983).
//!
//! A TCP session counts no request, so every backend's request count stays
//! `0`. Read as it is, the metric tied every backend: `LEAST_LOADED` sent
//! every connection to the first backend and `POWER_OF_TWO` drew at random.
//! The configuration loader now refuses the pair, and so does the main process
//! for an order an operator sends; these tests send the cluster straight to a
//! worker, the path neither of them guards (a state saved by an older release
//! replays it), and hold the worker's answer: a TCP selection reads `REQUESTS`
//! as `CONNECTIONS`, one session being one request.
//!
//! # Provable, not sampled
//!
//! Every session stays open until the test ends, so a backend's connection
//! count is the number of sessions it was given. With two backends,
//! `LEAST_LOADED` picks the one holding fewer and `POWER_OF_TWO` samples both
//! and keeps the lighter, a tie aside: under either policy the two counts
//! never differ by more than one, whatever the ports or the seed. Before the
//! fix `LEAST_LOADED` gave every session to the first backend, which fails on
//! the second session. `POWER_OF_TWO` was a coin flip, which keeps the counts
//! level over [`SESSIONS`] sessions with probability `2^-(SESSIONS/2)`, so its
//! test can pass by chance on the old code; the `LEAST_LOADED` one cannot.

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, Cluster, ListenerType, LoadBalancingAlgorithms, LoadMetric,
        request::RequestType,
    },
};

use crate::{
    port_registry::bind_std_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or, tests::create_local_address},
    threads::ended_cleanly,
};

const CLUSTER: &str = "tcp_load_metric";

/// Sessions held open at once: even, so the two backends end level.
const SESSIONS: usize = 10;

/// How long a client waits for the greeting of the backend it reached.
const GREETING_DEADLINE: Duration = Duration::from_secs(5);

/// A TCP backend that greets every connection with `backend-{index}` and
/// holds it open until stopped, so each session it serves keeps one
/// connection counted on it.
struct HoldingBackend {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl HoldingBackend {
    fn start(index: usize, address: SocketAddr) -> Self {
        let listener = bind_std_listener(address, "load-metric tcp backend");
        listener
            .set_nonblocking(true)
            .expect("the backend listener must go non-blocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let mut held = Vec::new();
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_nonblocking(false)
                            .expect("an accepted stream must go blocking");
                        let _ = stream.write_all(format!("backend-{index}").as_bytes());
                        held.push(stream);
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("load-metric tcp backend accept failed: {error}"),
                }
            }
            drop(held);
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for HoldingBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            ended_cleanly("HoldingBackend", thread.join());
        }
    }
}

/// Open one session through `front` and return it with the index of the
/// backend that greeted it, read until the whole greeting arrived: the
/// backend holds the connection open, so there is no EOF to read to.
fn open_session(front: SocketAddr) -> Option<(TcpStream, usize)> {
    let mut stream = TcpStream::connect(front).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set read timeout");
    let deadline = Instant::now() + GREETING_DEADLINE;
    let mut greeting = Vec::new();
    let mut buf = [0u8; 32];
    while greeting.len() < "backend-0".len() && Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => greeting.extend_from_slice(&buf[..n]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return None,
        }
    }
    let index: usize = std::str::from_utf8(&greeting)
        .ok()?
        .strip_prefix("backend-")?
        .parse()
        .ok()?;
    // Only the two backends this suite starts can greet.
    (index < 2).then_some((stream, index))
}

/// A worker serving one TCP cluster of two holding backends under `policy`
/// with `load_metric = "REQUESTS"`, sent straight to the worker. Open
/// [`SESSIONS`] sessions one after the other, all held open, and check the two
/// backends never hold more than one session apart.
fn try_requests_metric_spreads_held_sessions(policy: LoadBalancingAlgorithms) -> State {
    let front = create_local_address();
    let (config, listeners, state) = Worker::empty_tcp_config(front);
    let mut worker = Worker::start_new_worker_owned("TCP-LOAD-METRIC", config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddTcpListener(
        ListenerBuilder::new_tcp(front.into())
            .to_tcp(None)
            .expect("test tcp listener config must build"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front.into(),
        proxy: ListenerType::Tcp.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        load_balancing: policy as i32,
        load_metric: Some(LoadMetric::Requests as i32),
        ..Worker::default_cluster(CLUSTER)
    }));
    worker.send_proxy_request_type(RequestType::AddTcpFrontend(Worker::default_tcp_frontend(
        CLUSTER, front,
    )));
    let mut backends = Vec::with_capacity(2);
    for index in 0..2 {
        let address = create_local_address();
        worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
            CLUSTER,
            format!("{CLUSTER}-{index}"),
            address,
            None,
        )));
        backends.push(HoldingBackend::start(index, address));
    }
    worker.read_to_last();

    let mut sessions = Vec::with_capacity(SESSIONS);
    let mut held = [0usize; 2];
    let mut reached = Vec::with_capacity(SESSIONS);
    let mut level = true;
    for _ in 0..SESSIONS {
        let Some((stream, index)) = open_session(front) else {
            println!("{policy:?}: a session got no greeting, reached so far {reached:?}");
            level = false;
            break;
        };
        sessions.push(stream);
        reached.push(index);
        held[index] += 1;
        if held[0].abs_diff(held[1]) > 1 {
            println!("{policy:?}: backends hold {held:?} sessions after {reached:?}");
            level = false;
            break;
        }
    }
    let spread = level && held == [SESSIONS / 2, SESSIONS / 2];
    if !spread {
        println!(
            "{policy:?}: expected {} sessions each, got {held:?}",
            SESSIONS / 2
        );
    }

    drop(sessions);
    drop(backends);
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if spread && stopped {
        State::Success
    } else {
        State::Fail
    }
}

/// `LEAST_LOADED` + `REQUESTS` on a TCP cluster: held sessions alternate over
/// the two backends instead of all landing on the first.
///
/// TO SEE THIS RED: pass `RequestUnit::Request` to `select_backend` in
/// `BackendMap::backend_from_cluster_id` (`crates/proto/src/backends.rs`); every
/// session then reaches the first backend and the second session fails.
#[test]
fn test_tcp_least_loaded_requests_spreads_held_sessions() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "TCP LEAST_LOADED + REQUESTS: held sessions spread over both backends",
            || try_requests_metric_spreads_held_sessions(LoadBalancingAlgorithms::LeastLoaded),
        ),
        State::Success
    );
}

/// `POWER_OF_TWO` + `REQUESTS` on a TCP cluster: with two backends both are
/// sampled on every selection, so the lighter by connections always wins and
/// the held sessions stay level, instead of following a coin flip.
#[test]
fn test_tcp_power_of_two_requests_spreads_held_sessions() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "TCP POWER_OF_TWO + REQUESTS: held sessions stay level over both backends",
            || try_requests_metric_spreads_held_sessions(LoadBalancingAlgorithms::PowerOfTwo),
        ),
        State::Success
    );
}
