//! End-to-end tests for the soft-stop drain of TCP and WebSocket sessions
//! (`drain_timeout_seconds`, sozu-proxy/sozu#1982), and of the HTTP/1.1
//! connections between two requests.
//!
//! A soft stop closes the listening sockets at once. A TCP session, or a
//! WebSocket session on an HTTP or HTTPS listener, whose listener sets
//! `drain_timeout_seconds` keeps forwarding both ways until a peer closes it
//! or the deadline, counted from the soft stop, elapses
//! (`SoftStopDrain::for_pipe`, `crates/proto/src/lib.rs`, driven by
//! `Worker::shut_down_sessions`, `crates/proto/src/server.rs`). Without the key, or
//! with `0`, such a session closes on the first pass, as before; a hard stop
//! ends the worker at once either way. The `server.drain.*_sessions` gauges
//! count the sessions still draining.
//!
//! The same key bounds how long an HTTP/1.1 connection stays open between two
//! requests (`SoftStopDrain::for_http1`), except that it means five seconds when
//! it is absent. A client that has asked for nothing yet has another rule, see
//! `soft_stop_opening_tests`.
//!
//! The deadline tests assert a lower bound that holds by construction: the
//! worker records the soft stop after the test sent it, so the proxy cannot
//! close a draining session before `drain_timeout_seconds` measured from the
//! send.

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, AddCertificate, CertificateAndKey, ListenerType, QueryMetricsOptions,
        RequestHttpFrontend, ResponseStatus, SocketAddress, UpdateHttpListenerConfig,
        filtered_metrics, request::RequestType, response_content::ContentType,
    },
};
use sozu_lib::metrics::names::server::{
    DRAIN_HTTP1_SESSIONS, DRAIN_TCP_SESSIONS, DRAIN_WEBSOCKET_SESSIONS, LIVE,
};

use crate::{
    mock::{client::Client, https_client::Verifier, sync_backend::Backend as SyncBackend},
    sozu::worker::Worker,
    tests::{State, provide_port, repeat_until_error_or, setup_sync_test},
};

use super::tests::create_local_address;

/// A drain no test waits out: the session must end because a peer closed it.
const LONG_DRAIN: u32 = 60;
/// A drain the deadline tests wait out.
const SHORT_DRAIN: u32 = 2;
/// How long a read waits for bytes, or for the proxy to close the connection.
const BUDGET: Duration = Duration::from_secs(2);
/// How long a worker whose last session closed takes to stop: the drain is
/// checked every 100 ms, this leaves room for a loaded host.
const STOP_BUDGET: Duration = Duration::from_secs(3);

const GET_REQUEST: &str = "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
const OK_RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong";
const UPGRADE_REQUEST: &str = "GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
const UPGRADE_RESPONSE: &str =
    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";

// =========================================================================
// Helpers
// =========================================================================

/// Read from `stream` until `needle` arrived. `false` when `budget` elapses,
/// or the peer closes, first.
fn read_until_contains<S: Read>(stream: &mut S, needle: &str, budget: Duration) -> bool {
    let started = Instant::now();
    let mut received = Vec::new();
    let mut buf = [0u8; 1024];
    while started.elapsed() < budget {
        match stream.read(&mut buf) {
            Ok(0) => {
                println!("the peer closed before {needle:?} arrived");
                return false;
            }
            Ok(n) => received.extend_from_slice(&buf[..n]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(error) => {
                println!("the connection broke before {needle:?} arrived: {error}");
                return false;
            }
        }
        if String::from_utf8_lossy(&received).contains(needle) {
            return true;
        }
    }
    println!(
        "{needle:?} did not arrive within {budget:?}, received {:?}",
        String::from_utf8_lossy(&received)
    );
    false
}

/// Read from `stream` until the other end closes it (EOF or reset) and return
/// when that happened. `None` when a byte arrives instead, or `budget`
/// elapses first.
fn closed_within<S: Read>(stream: &mut S, budget: Duration) -> Option<Instant> {
    let started = Instant::now();
    let mut buf = [0u8; 256];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return Some(Instant::now()),
            Ok(n) => {
                println!("{n} byte(s) arrived instead of a close");
                return None;
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if started.elapsed() >= budget {
                    println!("the connection is still open after {budget:?}");
                    return None;
                }
            }
            Err(error) => {
                println!("the connection broke: {error}");
                return Some(Instant::now());
            }
        }
    }
}

/// `true` when no byte arrives on `stream` for `window`.
fn nothing_arrives<S: Read>(stream: &mut S, window: Duration) -> bool {
    let started = Instant::now();
    let mut buf = [0u8; 256];
    while started.elapsed() < window {
        match stream.read(&mut buf) {
            Ok(0) => return true,
            Ok(n) => {
                println!("{n} byte(s) arrived");
                return false;
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return true,
        }
    }
    true
}

/// One message each way through a session: `front` to `back`, then back.
fn forwards_both_ways<F: Read + Write, B: Read + Write>(
    front: &mut F,
    back: &mut B,
    round: &str,
) -> bool {
    let up = format!("up-{round}");
    let down = format!("down-{round}");
    let forwarded = front.write_all(up.as_bytes()).is_ok()
        && front.flush().is_ok()
        && read_until_contains(back, &up, BUDGET)
        && back.write_all(down.as_bytes()).is_ok()
        && back.flush().is_ok()
        && read_until_contains(front, &down, BUDGET);
    if !forwarded {
        println!("round {round} was not forwarded both ways");
    }
    forwarded
}

/// The value of the drain gauge `name` on `worker`. `None` when the worker
/// has not set it yet, or the query failed.
fn drain_gauge(worker: &mut Worker, name: &str) -> Option<u64> {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![],
        backend_ids: vec![],
        metric_names: vec![name.to_owned()],
        no_clusters: true,
        workers: false,
    }));
    let expected_id = worker.command_id.last.to_owned();
    loop {
        let response = worker.read_proxy_response()?;
        if response.id != expected_id {
            continue;
        }
        if response.status != ResponseStatus::Ok as i32 {
            return None;
        }
        let ContentType::WorkerMetrics(metrics) = response.content?.content_type? else {
            return None;
        };
        return match metrics.proxy.get(name).and_then(|m| m.inner.as_ref()) {
            Some(filtered_metrics::Inner::Gauge(value)) => Some(*value),
            _ => None,
        };
    }
}

/// Poll the gauge `name` until it reads `expected`, within `BUDGET`.
pub(super) fn gauge_reaches(worker: &mut Worker, name: &str, expected: u64) -> bool {
    let deadline = Instant::now() + BUDGET;
    loop {
        let value = drain_gauge(worker, name);
        if value == Some(expected) {
            return true;
        }
        if Instant::now() >= deadline {
            println!("{name} reads {value:?}, expected {expected}");
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// `true` once the worker's event loop has returned, within `budget`.
pub(super) fn stops_within(worker: &Worker, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while !worker.server_job.is_finished() {
        if Instant::now() >= deadline {
            println!("{} still runs after {budget:?}", worker.name);
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Join `worker`. One still running, which only a failed run leaves, is hard
/// stopped first, so a failure does not hold the suite for a whole drain.
pub(super) fn reap(mut worker: Worker) -> bool {
    if !worker.server_job.is_finished() {
        // A worker that is leaving closes its end of the channel before its thread
        // ends: nobody reads the order then, and nobody has to.
        let _ = worker.try_hard_stop();
    }
    worker.wait_for_server_stop()
}

/// Give `order` to `worker`, and say whether it answers ok.
pub(super) fn takes_order(worker: &mut Worker, order: RequestType) -> bool {
    worker.send_proxy_request_type(order);
    let expected_id = worker.command_id.last.to_owned();
    while let Some(response) = worker.read_proxy_response() {
        if response.id == expected_id {
            return response.status == ResponseStatus::Ok as i32;
        }
    }
    false
}

fn verdict(passed: bool) -> State {
    if passed { State::Success } else { State::Fail }
}

// =========================================================================
// TCP setup
// =========================================================================

/// A worker with one TCP listener on `front_address`, its
/// `drain_timeout_seconds` set to `drain`, routing to one backend at
/// `back_address`.
fn tcp_worker(
    name: &str,
    front_address: SocketAddr,
    back_address: SocketAddr,
    drain: Option<u32>,
) -> Worker {
    let (config, listeners, state) = Worker::empty_tcp_config(front_address);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    worker.send_proxy_request_type(RequestType::AddTcpListener(
        ListenerBuilder::new_tcp(front_address.into())
            .with_drain_timeout_seconds(drain)
            .to_tcp(None)
            .expect("could not build the TCP listener config"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Tcp.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddTcpFrontend(Worker::default_tcp_frontend(
        "cluster_0",
        front_address,
    )));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();
    worker
}

/// Connect `client` through the proxy, accept its backend connection as
/// `backend`'s client `id`, and forward one message each way.
fn open_tcp_session(client: &mut Client, backend: &mut SyncBackend, id: usize) -> bool {
    client.connect();
    if !backend.accept(id) {
        println!("the backend connection of session {id} never arrived");
        return false;
    }
    let front = client.stream.as_mut().expect("the client is connected");
    let back = backend.clients.get_mut(&id).expect("the backend accepted");
    forwards_both_ways(front, back, "open")
}

// =========================================================================
// TCP: a draining session keeps forwarding until a peer closes it
// =========================================================================

#[derive(Clone, Copy, Debug)]
enum Closer {
    Client,
    Backend,
}

fn try_tcp_drain_until_a_peer_closes(closer: Closer) -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = tcp_worker(
        &format!("DRAIN-TCP-{closer:?}-CLOSES"),
        front_address,
        back_address,
        Some(LONG_DRAIN),
    );
    let mut backend = SyncBackend::new("BACKEND", back_address, "");
    backend.connect();
    let mut client = Client::new("DRAINED", front_address, "");
    if !open_tcp_session(&mut client, &mut backend, 0) {
        reap(worker);
        return State::Undecided;
    }

    worker.soft_stop();
    let counted = gauge_reaches(&mut worker, DRAIN_TCP_SESSIONS, 1);
    // The gauge proves at least one pass kept the session; it must still
    // forward, both ways, across the passes that follow.
    let front = client.stream.as_mut().expect("the client is connected");
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let forwards = forwards_both_ways(front, back, "draining-1")
        && forwards_both_ways(front, back, "draining-2");

    let other_side_closed = match closer {
        Closer::Client => {
            client.disconnect();
            let back = backend.clients.get_mut(&0).expect("the backend accepted");
            closed_within(back, BUDGET).is_some()
        }
        Closer::Backend => {
            backend.close(0);
            let front = client.stream.as_mut().expect("the client is connected");
            closed_within(front, BUDGET).is_some()
        }
    };
    let stopped = stops_within(&worker, STOP_BUDGET);
    let joined = reap(worker);
    println!(
        "closer: {closer:?}, counted: {counted}, forwards: {forwards}, \
         other side closed: {other_side_closed}, stopped: {stopped}, joined: {joined}"
    );
    verdict(counted && forwards && other_side_closed && stopped && joined)
}

#[test]
fn test_drain_keeps_a_tcp_session_until_the_client_closes() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "drain_timeout_seconds: a TCP session forwards both ways after a soft stop, \
             and the worker stops once the client closes it",
            || try_tcp_drain_until_a_peer_closes(Closer::Client),
        ),
        State::Success,
    );
}

#[test]
fn test_drain_keeps_a_tcp_session_until_the_backend_closes() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "drain_timeout_seconds: a TCP session forwards both ways after a soft stop, \
             and the worker stops once the backend closes it",
            || try_tcp_drain_until_a_peer_closes(Closer::Backend),
        ),
        State::Success,
    );
}

// =========================================================================
// TCP: the deadline closes a session no peer closed
// =========================================================================

fn try_tcp_drain_deadline() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = tcp_worker(
        "DRAIN-TCP-DEADLINE",
        front_address,
        back_address,
        Some(SHORT_DRAIN),
    );
    let mut backend = SyncBackend::new("BACKEND", back_address, "");
    backend.connect();
    let mut client = Client::new("DRAINED", front_address, "");
    if !open_tcp_session(&mut client, &mut backend, 0) {
        reap(worker);
        return State::Undecided;
    }

    let soft_stop_sent = Instant::now();
    worker.soft_stop();
    let counted = gauge_reaches(&mut worker, DRAIN_TCP_SESSIONS, 1);
    let front = client.stream.as_mut().expect("the client is connected");
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let forwards = forwards_both_ways(front, back, "draining");

    let drain = Duration::from_secs(u64::from(SHORT_DRAIN));
    let closed_after =
        closed_within(front, drain + BUDGET).map(|at| at.saturating_duration_since(soft_stop_sent));
    let stopped = stops_within(&worker, STOP_BUDGET);
    let joined = reap(worker);
    println!(
        "counted: {counted}, forwards: {forwards}, closed after: {closed_after:?}, \
         stopped: {stopped}, joined: {joined}"
    );
    verdict(
        counted
            && forwards
            && closed_after.is_some_and(|after| after >= drain)
            && stopped
            && joined,
    )
}

/// One run is enough: the lower bound holds by construction, and each run
/// waits the whole drain.
#[test]
fn test_drain_closes_a_tcp_session_at_its_deadline() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "drain_timeout_seconds: a TCP session no peer closes is closed at the deadline, \
             not before",
            try_tcp_drain_deadline,
        ),
        State::Success,
    );
}

// =========================================================================
// TCP: `0` keeps the former behavior, a hard stop does not drain
// =========================================================================

fn try_tcp_without_drain_closes_at_once() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = tcp_worker("DRAIN-TCP-ZERO", front_address, back_address, Some(0));
    let mut backend = SyncBackend::new("BACKEND", back_address, "");
    backend.connect();
    let mut client = Client::new("UNDRAINED", front_address, "");
    if !open_tcp_session(&mut client, &mut backend, 0) {
        reap(worker);
        return State::Undecided;
    }

    worker.soft_stop();
    let front = client.stream.as_mut().expect("the client is connected");
    let closed = closed_within(front, BUDGET).is_some();
    let stopped = stops_within(&worker, STOP_BUDGET);
    let joined = reap(worker);
    println!("closed: {closed}, stopped: {stopped}, joined: {joined}");
    verdict(closed && stopped && joined)
}

#[test]
fn test_drain_timeout_zero_closes_a_tcp_session_at_once() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "drain_timeout_seconds = 0: a soft stop closes a TCP session on its first pass",
            try_tcp_without_drain_closes_at_once,
        ),
        State::Success,
    );
}

fn try_hard_stop_cuts_a_draining_tcp_session() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = tcp_worker(
        "DRAIN-TCP-HARD-STOP",
        front_address,
        back_address,
        Some(LONG_DRAIN),
    );
    let mut backend = SyncBackend::new("BACKEND", back_address, "");
    backend.connect();
    let mut client = Client::new("DRAINED", front_address, "");
    if !open_tcp_session(&mut client, &mut backend, 0) {
        reap(worker);
        return State::Undecided;
    }

    worker.soft_stop();
    let counted = gauge_reaches(&mut worker, DRAIN_TCP_SESSIONS, 1);
    worker.hard_stop();
    // The event loop returns at once, drain or not. A real worker process
    // exits right after (`begin_worker_process`, `crates/bin/src/worker.rs`), which
    // closes the session's sockets; this one is a thread whose sockets
    // outlive the loop, so the test asserts that nothing forwards any more.
    let stopped = stops_within(&worker, STOP_BUDGET);
    let front = client.stream.as_mut().expect("the client is connected");
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let cut = stopped
        && front.write_all(b"after-hard-stop").is_ok()
        && nothing_arrives(back, Duration::from_millis(500));
    let joined = reap(worker);
    println!("counted: {counted}, stopped: {stopped}, cut: {cut}, joined: {joined}");
    verdict(counted && stopped && cut && joined)
}

#[test]
fn test_hard_stop_cuts_a_draining_tcp_session_at_once() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "a hard stop ends a worker draining a TCP session at once, and the session no \
             longer forwards",
            try_hard_stop_cuts_a_draining_tcp_session,
        ),
        State::Success,
    );
}

// =========================================================================
// TCP: a worker upgrade drains the old worker's sessions
// =========================================================================

fn try_upgrade_drains_a_tcp_session() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = tcp_worker(
        "DRAIN-UPGRADE-OLD",
        front_address,
        back_address,
        Some(LONG_DRAIN),
    );
    let mut backend = SyncBackend::new("BACKEND", back_address, "");
    backend.connect();
    let mut old_client = Client::new("OLD", front_address, "");
    if !open_tcp_session(&mut old_client, &mut backend, 0) {
        reap(worker);
        return State::Undecided;
    }

    // Soft stops the old worker, then starts the new one on its sockets.
    let mut new_worker = worker.upgrade("DRAIN-UPGRADE-NEW");
    let counted = gauge_reaches(&mut worker, DRAIN_TCP_SESSIONS, 1);

    // A new connection reaches the new worker while the old session drains.
    let mut new_client = Client::new("NEW", front_address, "");
    let new_session = open_tcp_session(&mut new_client, &mut backend, 1);
    let front = old_client.stream.as_mut().expect("the client is connected");
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let old_forwards = forwards_both_ways(front, back, "draining");

    old_client.disconnect();
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let old_closed = closed_within(back, BUDGET).is_some();
    let old_stopped = stops_within(&worker, STOP_BUDGET);
    let old_joined = reap(worker);

    // The new worker kept serving through the old one's drain.
    let front = new_client.stream.as_mut().expect("the client is connected");
    let back = backend.clients.get_mut(&1).expect("the backend accepted");
    let new_forwards = forwards_both_ways(front, back, "after-old-stopped");
    new_client.disconnect();
    new_worker.soft_stop();
    let new_stopped = stops_within(&new_worker, STOP_BUDGET);
    let new_joined = reap(new_worker);

    println!(
        "counted: {counted}, new session: {new_session}, old forwards: {old_forwards}, \
         old closed: {old_closed}, old stopped: {old_stopped}, old joined: {old_joined}, \
         new forwards: {new_forwards}, new stopped: {new_stopped}, new joined: {new_joined}"
    );
    verdict(
        counted
            && new_session
            && old_forwards
            && old_closed
            && old_stopped
            && old_joined
            && new_forwards
            && new_stopped
            && new_joined,
    )
}

#[test]
fn test_upgrade_drains_the_old_worker_tcp_session() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "worker upgrade: the old worker keeps forwarding its TCP session while the new one \
             serves new connections, and stops once that session closes",
            try_upgrade_drains_a_tcp_session,
        ),
        State::Success,
    );
}

// =========================================================================
// Orders to a worker that drains
// =========================================================================

/// An upgrade while a backend prepares its response: the old worker stays until
/// that response is sent. The main process gives each order to both workers, and
/// reports a failure when one of them refuses it.
fn try_frontend_added_during_an_upgrade() -> State {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_config();
    let (mut old_worker, mut backends) = setup_sync_test(
        "DRAIN-ORDERS-OLD",
        config,
        listeners,
        state,
        front_address,
        1,
        false,
    );
    let mut backend = backends.pop().expect("setup_sync_test returns one backend");
    backend.set_response(OK_RESPONSE);
    backend.connect();
    let mut client = Client::new("IN-FLIGHT", front_address, GET_REQUEST);
    client.connect();
    client.send();
    if !backend.accept(0) || backend.receive(0).is_none() {
        reap(old_worker);
        return State::Undecided;
    }

    let mut new_worker = old_worker.upgrade("DRAIN-ORDERS-NEW");
    let draining = gauge_reaches(&mut old_worker, LIVE, 0);
    let added = RequestType::AddHttpFrontend(RequestHttpFrontend {
        hostname: "added.example".to_owned(),
        ..Worker::default_http_frontend("cluster_0", front_address)
    });
    let old_takes_it = takes_order(&mut old_worker, added.to_owned());
    let new_takes_it = takes_order(&mut new_worker, added);

    let answered = backend.send(0).is_some() && {
        let front = client.stream.as_mut().expect("the client is connected");
        read_until_contains(front, "\r\n\r\npong", BUDGET)
    };
    let old_stopped = stops_within(&old_worker, STOP_BUDGET);
    let old_joined = reap(old_worker);

    let request = GET_REQUEST.replace("localhost", "added.example");
    let mut new_client = Client::new("ADDED", front_address, request);
    new_client.connect();
    new_client.send();
    let served = backend.accept(1)
        && backend.receive(1).is_some()
        && backend.send(1).is_some()
        && read_until_contains(
            new_client.stream.as_mut().expect("the client is connected"),
            "\r\n\r\npong",
            BUDGET,
        );
    drop(new_client);
    new_worker.soft_stop();
    let new_stopped = stops_within(&new_worker, STOP_BUDGET);
    let new_joined = reap(new_worker);

    println!(
        "draining: {draining}, old takes it: {old_takes_it}, new takes it: {new_takes_it}, \
         answered: {answered}, old stopped: {old_stopped}, old joined: {old_joined}, \
         served: {served}, new stopped: {new_stopped}, new joined: {new_joined}"
    );
    verdict(
        draining
            && old_takes_it
            && new_takes_it
            && answered
            && old_stopped
            && old_joined
            && served
            && new_stopped
            && new_joined,
    )
}

#[test]
fn test_a_frontend_added_during_an_upgrade_is_taken_by_both_workers() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "a frontend added while the old worker finishes a response is taken by both \
             workers, and the response is whole",
            try_frontend_added_during_an_upgrade,
        ),
        State::Success,
    );
}

// =========================================================================
// WebSocket on an HTTP listener
// =========================================================================

/// A worker with one HTTP listener routing to one backend that answers the
/// upgrade, its `drain_timeout_seconds` patched to `drain` at runtime
/// (`UpdateHttpListener`) when `drain` is set. `None` when the patch failed.
fn websocket_worker(name: &str, drain: Option<u32>) -> (Worker, SyncBackend, SocketAddr, bool) {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_config();
    let (mut worker, mut backends) =
        setup_sync_test(name, config, listeners, state, front_address, 1, false);
    let mut backend = backends.pop().expect("setup_sync_test returns one backend");
    backend.set_response(UPGRADE_RESPONSE);
    backend.connect();

    let mut patched = true;
    if let Some(drain) = drain {
        worker.send_proxy_request_type(RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
            address: front_address.into(),
            drain_timeout_seconds: Some(drain),
            ..Default::default()
        }));
        let expected_id = worker.command_id.last.to_owned();
        patched = loop {
            let Some(response) = worker.read_proxy_response() else {
                break false;
            };
            if response.id == expected_id {
                break response.status == ResponseStatus::Ok as i32;
            }
        };
    }
    (worker, backend, front_address, patched)
}

/// Upgrade `client` to a WebSocket through the proxy, accepting its backend
/// connection as `backend`'s client 0, then forward one message each way.
fn open_websocket(client: &mut Client, backend: &mut SyncBackend) -> bool {
    client.connect();
    client.send();
    if !backend.accept(0) {
        println!("the backend connection never arrived");
        return false;
    }
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let front = client.stream.as_mut().expect("the client is connected");
    read_until_contains(back, "\r\n\r\n", BUDGET)
        && back.write_all(UPGRADE_RESPONSE.as_bytes()).is_ok()
        && read_until_contains(front, "101 Switching Protocols", BUDGET)
        && forwards_both_ways(front, back, "open")
}

fn try_websocket_drain_until_the_backend_closes() -> State {
    let (mut worker, mut backend, front_address, patched) =
        websocket_worker("DRAIN-WS-BACKEND-CLOSES", Some(LONG_DRAIN));
    let mut client = Client::new("WEBSOCKET", front_address, UPGRADE_REQUEST);
    if !patched || !open_websocket(&mut client, &mut backend) {
        reap(worker);
        return State::Undecided;
    }

    worker.soft_stop();
    let counted = gauge_reaches(&mut worker, DRAIN_WEBSOCKET_SESSIONS, 1);
    let front = client.stream.as_mut().expect("the client is connected");
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let forwards = forwards_both_ways(front, back, "draining-1")
        && forwards_both_ways(front, back, "draining-2");

    backend.close(0);
    let front = client.stream.as_mut().expect("the client is connected");
    let closed = closed_within(front, BUDGET).is_some();
    let stopped = stops_within(&worker, STOP_BUDGET);
    let joined = reap(worker);
    println!(
        "counted: {counted}, forwards: {forwards}, closed: {closed}, stopped: {stopped}, \
         joined: {joined}"
    );
    verdict(counted && forwards && closed && stopped && joined)
}

#[test]
fn test_drain_keeps_a_websocket_session_until_the_backend_closes() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "drain_timeout_seconds patched on an HTTP listener: a WebSocket session forwards \
             both ways after a soft stop, and the worker stops once the backend closes it",
            try_websocket_drain_until_the_backend_closes,
        ),
        State::Success,
    );
}

fn try_websocket_upgraded_during_the_drain() -> State {
    let (mut worker, mut backend, front_address, patched) =
        websocket_worker("DRAIN-WS-LATE-101", Some(LONG_DRAIN));
    let mut client = Client::new("WEBSOCKET", front_address, UPGRADE_REQUEST);
    client.connect();
    client.send();
    let asked = backend.accept(0) && {
        let back = backend.clients.get_mut(&0).expect("the backend accepted");
        read_until_contains(back, "\r\n\r\n", BUDGET)
    };
    if !patched || !asked {
        reap(worker);
        return State::Undecided;
    }

    // The worker sets `server.live` at the end of a turn, then asks its sessions.
    worker.soft_stop();
    let stopping = gauge_reaches(&mut worker, LIVE, 0);
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let front = client.stream.as_mut().expect("the client is connected");
    let upgraded = back.write_all(UPGRADE_RESPONSE.as_bytes()).is_ok()
        && read_until_contains(front, "101 Switching Protocols", BUDGET);
    let counted = gauge_reaches(&mut worker, DRAIN_WEBSOCKET_SESSIONS, 1);
    let forwards = forwards_both_ways(front, back, "draining-1")
        && forwards_both_ways(front, back, "draining-2");

    backend.close(0);
    let front = client.stream.as_mut().expect("the client is connected");
    let closed = closed_within(front, BUDGET).is_some();
    let stopped = stops_within(&worker, STOP_BUDGET);
    let joined = reap(worker);
    println!(
        "stopping: {stopping}, upgraded: {upgraded}, counted: {counted}, forwards: {forwards}, \
         closed: {closed}, stopped: {stopped}, joined: {joined}"
    );
    verdict(stopping && upgraded && counted && forwards && closed && stopped && joined)
}

#[test]
fn test_drain_keeps_a_websocket_session_upgraded_after_the_soft_stop() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "drain_timeout_seconds: an upgrade asked for before a soft stop, and agreed to \
             after it, gives a WebSocket session that forwards both ways",
            try_websocket_upgraded_during_the_drain,
        ),
        State::Success,
    );
}

fn try_websocket_drain_deadline() -> State {
    let (mut worker, mut backend, front_address, patched) =
        websocket_worker("DRAIN-WS-DEADLINE", Some(SHORT_DRAIN));
    let mut client = Client::new("WEBSOCKET", front_address, UPGRADE_REQUEST);
    if !patched || !open_websocket(&mut client, &mut backend) {
        reap(worker);
        return State::Undecided;
    }

    let soft_stop_sent = Instant::now();
    worker.soft_stop();
    let counted = gauge_reaches(&mut worker, DRAIN_WEBSOCKET_SESSIONS, 1);
    let front = client.stream.as_mut().expect("the client is connected");
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let forwards = forwards_both_ways(front, back, "draining");

    let drain = Duration::from_secs(u64::from(SHORT_DRAIN));
    let closed_after =
        closed_within(front, drain + BUDGET).map(|at| at.saturating_duration_since(soft_stop_sent));
    let stopped = stops_within(&worker, STOP_BUDGET);
    let joined = reap(worker);
    println!(
        "counted: {counted}, forwards: {forwards}, closed after: {closed_after:?}, \
         stopped: {stopped}, joined: {joined}"
    );
    verdict(
        counted
            && forwards
            && closed_after.is_some_and(|after| after >= drain)
            && stopped
            && joined,
    )
}

/// One run is enough: the lower bound holds by construction, and each run
/// waits the whole drain.
#[test]
fn test_drain_closes_a_websocket_session_at_its_deadline() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "drain_timeout_seconds: a WebSocket session no peer closes is closed at the \
             deadline, not before",
            try_websocket_drain_deadline,
        ),
        State::Success,
    );
}

fn try_websocket_without_drain_closes_at_once() -> State {
    let (mut worker, mut backend, front_address, patched) = websocket_worker("DRAIN-WS-NONE", None);
    let mut client = Client::new("WEBSOCKET", front_address, UPGRADE_REQUEST);
    if !patched || !open_websocket(&mut client, &mut backend) {
        reap(worker);
        return State::Undecided;
    }

    worker.soft_stop();
    let front = client.stream.as_mut().expect("the client is connected");
    let closed = closed_within(front, BUDGET).is_some();
    let stopped = stops_within(&worker, STOP_BUDGET);
    let joined = reap(worker);
    println!("closed: {closed}, stopped: {stopped}, joined: {joined}");
    verdict(closed && stopped && joined)
}

#[test]
fn test_without_drain_a_websocket_session_closes_at_once() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "no drain_timeout_seconds: a soft stop closes a WebSocket session on its first pass",
            try_websocket_without_drain_closes_at_once,
        ),
        State::Success,
    );
}

// =========================================================================
// WebSocket on an HTTPS listener (wss://)
// =========================================================================

fn try_wss_drain_until_the_client_closes() -> State {
    let front_port = provide_port();
    let front_address = SocketAddress::new_v4(127, 0, 0, 1, front_port);
    let back_address = create_local_address();

    let (config, listeners, state) = Worker::empty_https_config(front_address.clone().into());
    let mut worker = Worker::start_new_worker_owned("DRAIN-WSS", config, listeners, state);
    worker.send_proxy_request_type(RequestType::AddHttpsListener(
        ListenerBuilder::new_https(front_address.clone())
            .with_drain_timeout_seconds(Some(LONG_DRAIN))
            .to_tls(None)
            .expect("could not build the HTTPS listener config"),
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
        hostname: "localhost".to_owned(),
        ..Worker::default_http_frontend("cluster_0", front_address.clone().into())
    }));
    worker.send_proxy_request_type(RequestType::AddCertificate(AddCertificate {
        address: front_address,
        certificate: CertificateAndKey {
            certificate: include_str!("../../../../lib/assets/local-certificate.pem").to_owned(),
            key: include_str!("../../../../lib/assets/local-key.pem").to_owned(),
            certificate_chain: vec![],
            versions: vec![],
            names: vec![],
        },
        expired_at: None,
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "cluster_0",
        "cluster_0-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = SyncBackend::new("BACKEND", back_address, UPGRADE_RESPONSE);
    backend.connect();

    let tls_config = {
        let mut config = crate::crypto::client_config_builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Verifier))
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        config
    };
    let server_name = rustls::pki_types::ServerName::try_from("localhost")
        .expect("localhost is a valid server name");
    let connection = rustls::ClientConnection::new(Arc::new(tls_config), server_name)
        .expect("could not build the TLS client");
    let address: SocketAddr = ([127, 0, 0, 1], front_port).into();
    let tcp = TcpStream::connect_timeout(&address, BUDGET).expect("could not connect");
    tcp.set_read_timeout(Some(Duration::from_millis(100))).ok();
    tcp.set_write_timeout(Some(Duration::from_millis(500))).ok();
    let mut tls = rustls::StreamOwned::new(connection, tcp);
    super::h2_utils::finish_tls_handshake(&mut tls).expect("the TLS handshake with sozu completes");

    let upgraded = tls.write_all(UPGRADE_REQUEST.as_bytes()).is_ok()
        && tls.flush().is_ok()
        && backend.accept(0)
        && {
            let back = backend.clients.get_mut(&0).expect("the backend accepted");
            read_until_contains(back, "\r\n\r\n", BUDGET)
                && back.write_all(UPGRADE_RESPONSE.as_bytes()).is_ok()
                && read_until_contains(&mut tls, "101 Switching Protocols", BUDGET)
                && forwards_both_ways(&mut tls, back, "open")
        };
    if !upgraded {
        println!("the premise failed, the session did not upgrade");
        reap(worker);
        return State::Undecided;
    }

    worker.soft_stop();
    let counted = gauge_reaches(&mut worker, DRAIN_WEBSOCKET_SESSIONS, 1);
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let forwards = forwards_both_ways(&mut tls, back, "draining-1")
        && forwards_both_ways(&mut tls, back, "draining-2");

    // The client ends the session: close_notify, then FIN.
    tls.conn.send_close_notify();
    let notified = tls.flush().is_ok();
    drop(tls);
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let closed = closed_within(back, BUDGET).is_some();
    let stopped = stops_within(&worker, STOP_BUDGET);
    let joined = reap(worker);
    println!(
        "counted: {counted}, forwards: {forwards}, notified: {notified}, closed: {closed}, \
         stopped: {stopped}, joined: {joined}"
    );
    verdict(counted && forwards && closed && stopped && joined)
}

#[test]
fn test_drain_keeps_a_wss_session_until_the_client_closes() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "drain_timeout_seconds on an HTTPS listener: a wss:// session forwards both ways \
             after a soft stop, and the worker stops once the client closes it",
            try_wss_drain_until_the_client_closes,
        ),
        State::Success,
    );
}

/// To SEE THIS RED: call `worker.hard_stop()` in [`reap`]. It panics with "Could not
/// write message on command channel".
#[test]
fn a_worker_that_is_leaving_is_joined() {
    let (config, listeners, state) = Worker::empty_config();
    let mut worker = Worker::start_new_worker("LEAVING", config, &listeners, state);
    worker.soft_stop();
    // Its server closes the channel, and its thread ends later.
    let server_job = std::mem::replace(&mut worker.server_job, thread::spawn(|| ()));
    worker.server_job = thread::spawn(move || {
        server_job.join().expect("the server stops");
        thread::sleep(Duration::from_millis(200));
    });
    while worker.server_end.get().is_none() {
        thread::sleep(Duration::from_millis(1));
    }
    assert!(reap(worker), "the worker stopped cleanly");
}

// =========================================================================
// HTTP/1.1 connections between two requests
// =========================================================================

const REQUEST: &str = "GET /api HTTP/1.1\r\nHost: localhost\r\n\r\n";
const RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong";
/// What an idle connection has when its listener does not say. Longer than
/// [`STOP_BUDGET`], which tells a worker that waits from one that does not.
const DEFAULT_IDLE_DRAIN: Duration = Duration::from_secs(5);

/// Have `client` served one request, by `backend`'s client `id`.
fn serve_one(client: &mut Client, backend: &mut SyncBackend, id: usize) -> bool {
    client.send();
    if !backend.is_connected(id) && !backend.accept(id) {
        println!("the backend connection {id} never arrived");
        return false;
    }
    let back = backend.clients.get_mut(&id).expect("the backend accepted");
    let front = client.stream.as_mut().expect("the client is connected");
    read_until_contains(back, "\r\n\r\n", BUDGET)
        && back.write_all(RESPONSE.as_bytes()).is_ok()
        && read_until_contains(front, "\r\n\r\npong", BUDGET)
}

/// An idle client sends its next request while the worker stops. It is served, told that
/// the connection closes, and the worker then stops without waiting for anything else.
fn try_idle_client_is_served_during_the_drain() -> State {
    let (mut worker, mut backend, front_address, _) = websocket_worker("DRAIN-IDLE", None);
    let mut client = Client::new("IDLE", front_address, REQUEST);
    client.connect();
    if !serve_one(&mut client, &mut backend, 0) {
        reap(worker);
        return State::Undecided;
    }

    let soft_stop_sent = Instant::now();
    worker.soft_stop();
    let counted = gauge_reaches(&mut worker, DRAIN_HTTP1_SESSIONS, 1);
    client.send();
    let back = backend.clients.get_mut(&0).expect("the backend accepted");
    let answered = read_until_contains(back, "\r\n\r\n", BUDGET)
        && back.write_all(RESPONSE.as_bytes()).is_ok();
    let received = client.receive_until_eof(BUDGET).unwrap_or_default();
    let announced = received.contains("\r\nConnection: close\r\n");
    let served = received.ends_with("\r\n\r\npong");
    let stopped = stops_within(&worker, STOP_BUDGET);
    let took = soft_stop_sent.elapsed();
    let joined = reap(worker);
    println!(
        "counted: {counted}, answered: {answered}, received: {received:?}, \
         stopped: {stopped} after {took:?}, joined: {joined}"
    );
    verdict(counted && answered && announced && served && stopped && joined)
}

#[test]
fn test_drain_serves_the_next_request_of_an_idle_client() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "soft stop: the next request of an idle HTTP/1.1 client is served, and its answer \
             announces the close",
            try_idle_client_is_served_during_the_drain,
        ),
        State::Success,
    );
}

/// Two connections that had a request, and wait for the next one, close together at the
/// deadline of their listener.
fn try_idle_drain_deadline(drain: Option<u32>) -> State {
    let (mut worker, mut backend, front_address, patched) =
        websocket_worker("DRAIN-IDLE-DEADLINE", drain);
    let mut clients = [0, 1].map(|id| Client::new(format!("IDLE-{id}"), front_address, REQUEST));
    let served = clients.iter_mut().enumerate().all(|(id, client)| {
        client.connect();
        serve_one(client, &mut backend, id)
    });
    if !patched || !served {
        reap(worker);
        return State::Undecided;
    }

    let soft_stop_sent = Instant::now();
    worker.soft_stop();
    let counted = gauge_reaches(&mut worker, DRAIN_HTTP1_SESSIONS, 2);
    let drain = drain.map_or(DEFAULT_IDLE_DRAIN, |drain| {
        Duration::from_secs(drain.into())
    });
    let closed_after = clients.map(|mut client| {
        let front = client.stream.as_mut().expect("the client is connected");
        closed_within(front, drain + BUDGET).map(|at| at.saturating_duration_since(soft_stop_sent))
    });
    // Read in turn, the first one tells for itself, and the gauge for the other.
    let in_time = |after: &Option<Duration>| after.is_some_and(|after| after >= drain);
    let stopped = stops_within(&worker, STOP_BUDGET);
    let joined = reap(worker);
    println!(
        "counted: {counted}, closed after: {closed_after:?}, stopped: {stopped}, joined: {joined}"
    );
    verdict(counted && closed_after.iter().all(in_time) && stopped && joined)
}

/// One run is enough: the lower bound holds by construction, and each run
/// waits the whole drain.
#[test]
fn test_drain_closes_the_idle_clients_at_their_deadline() {
    for drain in [Some(SHORT_DRAIN), None] {
        assert_eq!(
            repeat_until_error_or(
                1,
                "soft stop: the HTTP/1.1 connections between two requests close at the \
                 deadline, not before",
                || try_idle_drain_deadline(drain),
            ),
            State::Success,
            "{drain:?}"
        );
    }
}

/// Nothing holds the worker with `drain_timeout_seconds = 0`, in a hard stop, or without
/// a connection.
fn try_stop_without_a_wait(drain: Option<u32>, hard: bool, connects: bool) -> State {
    let (mut worker, mut backend, front_address, patched) =
        websocket_worker("DRAIN-IDLE-NONE", drain);
    let mut client = Client::new("IDLE", front_address, REQUEST);
    if connects {
        client.connect();
    }
    if !patched || (connects && !serve_one(&mut client, &mut backend, 0)) {
        reap(worker);
        return State::Undecided;
    }
    if hard {
        worker.hard_stop();
    } else {
        worker.soft_stop();
    }
    let stopped = stops_within(&worker, STOP_BUDGET);
    let joined = reap(worker);
    println!("stopped: {stopped}, joined: {joined}");
    verdict(stopped && joined)
}

#[test]
fn test_a_stop_does_not_wait_without_an_idle_drain() {
    for (name, drain, hard, connects) in [
        ("drain_timeout_seconds = 0", Some(0), false, true),
        ("a hard stop", None, true, true),
        ("no connection", None, false, false),
    ] {
        assert_eq!(
            repeat_until_error_or(3, name, || try_stop_without_a_wait(drain, hard, connects)),
            State::Success,
            "{name}"
        );
    }
}
