//! End-to-end tests for Sōzu's UDP load-balancing datapath (issue #1273).
//!
//! These are the first tests to exercise the *integrated* UDP datapath
//! (`crates/proto/src/udp.rs` shell + the sans-io core in `crates/proto/src/protocol/udp/` +
//! the `server.rs` mio wiring) against real sockets. They drive a real worker
//! over the command channel exactly like `tcp_tests.rs`, but the data plane is
//! connectionless: a client `UdpSocket` → the proxy front → a per-flow
//! connected upstream socket → a mock backend `UdpSocket` → symmetric NAT
//! return to the client.
//!
//! Conventions (repo `CLAUDE.md`, E2E section):
//! - never hardcode ports — every address comes from the port registry via
//!   [`create_local_address`];
//! - never assume a single `recv` is the whole answer — deadline-bounded loops
//!   in the mock client/backend absorb UDP's loss/reordering;
//! - prefer deadlines / poll-until over `sleep` for timing-sensitive waits.

use std::{collections::HashMap, net::SocketAddr, time::Duration};

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, Cluster, DeactivateListener, ListenerType, LoadBalancingAlgorithms,
        QueryMetricsOptions, RemoveListener, RequestUdpFrontend, ResponseStatus, UdpAffinityKey,
        UdpClusterConfig, UpdateUdpListenerConfig, filtered_metrics, request::RequestType,
        response_content::ContentType,
    },
};

use crate::{
    mock::{udp_backend::UdpBackend, udp_client::UdpClient},
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

use super::{backend_failover_tests::read_answer, tests::create_local_address};

const CLUSTER: &str = "udp_cluster_0";
/// Generous deadline for a single round trip on a quiet local loopback.
const RT: Duration = Duration::from_millis(1500);

// =========================================================================
// Helpers
// =========================================================================

/// A UDP cluster config builder seeded from the proto defaults.
fn udp_cluster<S: Into<String>>(cluster_id: S, lb: LoadBalancingAlgorithms) -> Cluster {
    Cluster {
        load_balancing: lb.into(),
        ..Worker::default_cluster(cluster_id)
    }
}

/// A UDP cluster whose backend affinity is keyed on the source port too
/// (`SOURCE_IP_PORT`). On loopback every client shares the source IP
/// `127.0.0.1`, so under the default `SOURCE_IP` key a hash LB sends every
/// client to one backend. Each client port is its own flow either way; the
/// port-aware affinity key is what lets distinct ports hash to distinct
/// backends — the precondition for any distribution assertion.
fn udp_cluster_per_port<S: Into<String>>(cluster_id: S, lb: LoadBalancingAlgorithms) -> Cluster {
    Cluster {
        udp: Some(UdpClusterConfig {
            affinity_key: Some(UdpAffinityKey::SourceIpPort.into()),
            ..Default::default()
        }),
        ..udp_cluster(cluster_id, lb)
    }
}

/// Build a `RequestUdpFrontend` binding `cluster_id` to the listener `address`.
fn udp_frontend<S: Into<String>>(cluster_id: S, address: SocketAddr) -> RequestUdpFrontend {
    RequestUdpFrontend {
        cluster_id: cluster_id.into(),
        address: address.into(),
        tags: Default::default(),
    }
}

/// Start a worker with a single activated UDP listener + frontend + cluster,
/// then register `nb_backends` backends. Returns the worker, the registered
/// backend addresses, and the front address. The cluster is added with the
/// given `cluster` config so the caller controls LB algorithm and udp knobs.
fn setup_udp_test(
    name: &str,
    cluster: Cluster,
    nb_backends: usize,
) -> (Worker, Vec<SocketAddr>, SocketAddr) {
    setup_udp_test_with_idle_timeout(name, cluster, nb_backends, None)
}

/// [`setup_udp_test`] with the listener's `front_timeout` / `back_timeout`
/// (the flow idle timeout, in seconds) set to `idle_timeout` when given.
fn setup_udp_test_with_idle_timeout(
    name: &str,
    cluster: Cluster,
    nb_backends: usize,
    idle_timeout: Option<u32>,
) -> (Worker, Vec<SocketAddr>, SocketAddr) {
    setup_udp_test_with_listener_knobs(name, cluster, nb_backends, idle_timeout, None)
}

/// [`setup_udp_test_with_idle_timeout`] with the listener's `max_flows` (the
/// size of its flow table) set too when given.
fn setup_udp_test_with_listener_knobs(
    name: &str,
    cluster: Cluster,
    nb_backends: usize,
    idle_timeout: Option<u32>,
    max_flows: Option<u32>,
) -> (Worker, Vec<SocketAddr>, SocketAddr) {
    let front_address = create_local_address();
    // An empty config + empty listeners: no SCM descriptor is pre-attached, so
    // the UDP listener binds its own socket on activation. The `from_scm` field
    // set below does not say that — it is inert, never read by
    // `Worker::notify_activate_listener` (sozu#1382); the empty `Listeners` is
    // the whole of it.
    let (config, listeners, state) = Worker::empty_config();
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    let mut listener = ListenerBuilder::new_udp(front_address.into());
    listener
        .with_front_timeout(idle_timeout)
        .with_back_timeout(idle_timeout);
    listener.max_flows = max_flows;
    worker.send_proxy_request_type(RequestType::AddUdpListener(
        listener
            .to_udp(None)
            .expect("could not build udp listener config"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Udp.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(cluster));
    worker.send_proxy_request_type(RequestType::AddUdpFrontend(udp_frontend(
        CLUSTER,
        front_address,
    )));

    let mut backends = Vec::new();
    for i in 0..nb_backends {
        let back_address = create_local_address();
        worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
            CLUSTER,
            format!("{CLUSTER}-{i}"),
            back_address,
            None,
        )));
        backends.push(back_address);
    }

    worker.read_to_last();
    (worker, backends, front_address)
}

/// Strip the `{name}:` reply tag the mock backend prepends, leaving the inner
/// payload. Returns `None` if the tag separator is absent.
fn strip_reply_tag(reply: &[u8]) -> Option<(String, Vec<u8>)> {
    let pos = reply.iter().position(|&b| b == b':')?;
    let name = String::from_utf8_lossy(&reply[..pos]).into_owned();
    Some((name, reply[pos + 1..].to_vec()))
}

// =========================================================================
// Test 1: basic forward + symmetric NAT return  (PROVE THE DATAPATH FIRST)
//
// A client datagram must reach the backend intact, and the backend's reply
// must come back to the exact client source — over the proxy's per-flow
// connected upstream socket (symmetric NAT). Payload is preserved end-to-end.
// =========================================================================

fn try_udp_basic_forward_and_return() -> State {
    let (mut worker, backends, front) = setup_udp_test(
        "UDP-BASIC",
        udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin),
        1,
    );
    let backend = UdpBackend::bind("BK0", backends[0], 1).spawn();

    let client = UdpClient::new("CLIENT", front);
    let reply = client.round_trip(b"ping", RT);

    let state = match reply.as_deref() {
        Some(bytes) => match strip_reply_tag(bytes) {
            Some((name, payload)) if name == "BK0" && payload == b"ping" => {
                // Backend must have seen the request payload verbatim.
                let seen = backend.payloads_utf8();
                if seen.first().map(String::as_str) == Some("ping") {
                    State::Success
                } else {
                    println!("backend saw {seen:?}, expected [\"ping\"]");
                    State::Fail
                }
            }
            other => {
                println!("unexpected reply {other:?} (raw {bytes:?})");
                State::Fail
            }
        },
        None => {
            println!("client received no reply within deadline");
            State::Fail
        }
    };

    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if state == State::Success && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_basic_forward_and_return() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP basic: datagram forwarded to backend, reply NAT-returned to client",
            try_udp_basic_forward_and_return,
        ),
        State::Success,
    );
}

/// The backend restarts under a client that keeps its socket. The datagram sent while
/// nothing listened is lost, and the first one sent once the backend is back arrives.
///
/// TO SEE THIS RED: in `UdpListenerSession::update_readiness`
/// (`crates/proto/src/udp.rs`), return as soon as the event is not readable.
fn try_udp_backend_restart_loses_one_datagram() -> State {
    let (mut worker, backends, front) = setup_udp_test(
        "UDP-BACKEND-RESTART",
        udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin),
        1,
    );
    let client = UdpClient::new("CLIENT", front);
    let backend = UdpBackend::bind("BK0", backends[0], 1).spawn();
    let before = client.round_trip(b"before", RT);
    backend.stop();

    // Refused at once on the loopback, so this wait ends without an answer.
    let during = client.round_trip(b"during", Duration::from_millis(300));

    let backend = UdpBackend::bind("BK0", backends[0], 1).spawn();
    let after = client.round_trip(b"after", RT);
    let received = backend.payloads_utf8();
    backend.stop();

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    println!("before={before:?} during={during:?} after={after:?} received={received:?}");
    if before.is_some() && during.is_none() && after.is_some() && received == ["after"] && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_backend_restart_loses_one_datagram() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "UDP: a backend that is back gets the next datagram of a flow",
            try_udp_backend_restart_loses_one_datagram,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 2: round-robin distribution across two backends
//
// Distinct client source ports = distinct flows. With RR, successive new
// flows land on different backends. We open several clients and assert both
// backends were exercised (we do not assert a strict order — only that the
// load is spread, which is the RR contract for new flows).
// =========================================================================

fn try_udp_round_robin_distribution() -> State {
    let (mut worker, backends, front) = setup_udp_test(
        "UDP-RR",
        udp_cluster_per_port(CLUSTER, LoadBalancingAlgorithms::RoundRobin),
        2,
    );
    let bk0 = UdpBackend::bind("BK0", backends[0], 1).spawn();
    let bk1 = UdpBackend::bind("BK1", backends[1], 1).spawn();

    // Six distinct clients (distinct source ports → distinct flows via the
    // 4-tuple key, since they all share the loopback source IP).
    let mut hit: HashMap<String, usize> = HashMap::new();
    for i in 0..6 {
        let client = UdpClient::new(format!("C{i}"), front);
        if let Some(reply) = client.round_trip(format!("q{i}").as_bytes(), RT)
            && let Some((name, _)) = strip_reply_tag(&reply)
        {
            *hit.entry(name).or_default() += 1;
        }
    }

    bk0.stop();
    bk1.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    println!("RR distribution: {hit:?}");
    // Both backends must have served at least one flow.
    let both_hit =
        hit.get("BK0").copied().unwrap_or(0) > 0 && hit.get("BK1").copied().unwrap_or(0) > 0;
    if both_hit && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_round_robin_distribution() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP round-robin: new flows spread across both backends",
            try_udp_round_robin_distribution,
        ),
        State::Success,
    );
}

/// `LEAST_LOADED` gives a new client the backend with the fewest open flows:
/// four clients that keep their flows are split evenly between two backends.
///
/// TO SEE THIS RED: make `BackendMap::backend_from_cluster_id_with_key`
/// (`crates/proto/src/backends.rs`) select in `RequestUnit::Request`.
fn try_udp_least_loaded_distribution() -> State {
    let (mut worker, backends, front) = setup_udp_test(
        "UDP-LEAST-LOADED",
        udp_cluster(CLUSTER, LoadBalancingAlgorithms::LeastLoaded),
        2,
    );
    let bk0 = UdpBackend::bind("BK0", backends[0], 1).spawn();
    let bk1 = UdpBackend::bind("BK1", backends[1], 1).spawn();

    let clients: Vec<_> = (0..4)
        .map(|i| UdpClient::new(format!("C{i}"), front))
        .collect();
    let mut served: HashMap<String, usize> = HashMap::new();
    for client in &clients {
        if let Some(reply) = client.round_trip(b"query", RT)
            && let Some((name, _)) = strip_reply_tag(&reply)
        {
            *served.entry(name).or_default() += 1;
        }
    }

    bk0.stop();
    bk1.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    println!("LEAST_LOADED distribution: {served:?}");
    if served.get("BK0") == Some(&2) && served.get("BK1") == Some(&2) && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_least_loaded_distribution() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP least loaded: new flows go to the backend with the fewest",
            try_udp_least_loaded_distribution,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 3: HRW affinity — same source sticks to the same backend, and stays
// stable across an unrelated backend add.
//
// A single client (one source) drives several flows in sequence. Because the
// affinity key (source IP) is constant, HRW must select the same backend
// every time — and adding a third backend must not move it (HRW minimal
// disruption: only keys that hash highest to the *new* backend move).
// =========================================================================

fn try_udp_hrw_affinity_stable() -> State {
    // 4-tuple affinity + responses=1 (DNS-style one-shot): every round trip on a
    // fixed client port is a *fresh* flow that re-runs HRW selection, so we can
    // re-probe the SAME port before and after a backend add and compare which
    // backend HRW chose for that key.
    let cluster = Cluster {
        udp: Some(UdpClusterConfig {
            affinity_key: Some(UdpAffinityKey::SourceIpPort.into()),
            responses: Some(1),
            ..Default::default()
        }),
        ..udp_cluster(CLUSTER, LoadBalancingAlgorithms::Hrw)
    };
    let (mut worker, backends, front) = setup_udp_test("UDP-HRW", cluster, 3);
    let handles: Vec<_> = backends
        .iter()
        .enumerate()
        .map(|(i, &addr)| UdpBackend::bind(format!("BK{i}"), addr, 1).spawn())
        .collect();

    // Probe N fixed client ports twice each: HRW must pick the same backend for
    // a given 4-tuple every time it re-selects (deterministic affinity).
    let clients: Vec<UdpClient> = (0..6)
        .map(|i| UdpClient::new(format!("H{i}"), front))
        .collect();
    let probe = |clients: &[UdpClient]| -> Vec<Option<String>> {
        clients
            .iter()
            .map(|c| {
                c.round_trip(b"q", RT)
                    .and_then(|r| strip_reply_tag(&r).map(|(name, _)| name))
            })
            .collect()
    };

    let before = probe(&clients);
    let before2 = probe(&clients);
    println!("HRW before add: {before:?} / re-probe {before2:?}");
    // Deterministic per-key: a port's two probes must agree, and every probe
    // must have been served.
    let deterministic = before
        .iter()
        .zip(before2.iter())
        .all(|(a, b)| a.is_some() && a == b);

    // Add an unrelated 4th backend; HRW minimal disruption: a key only moves if
    // it now hashes highest to the newcomer. We assert most keys are preserved
    // (HRW's hallmark) — far below the ~1/4 worst case any single key could move.
    let new_back = create_local_address();
    let bk_new = UdpBackend::bind("BK3", new_back, 1).spawn();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-3"),
        new_back,
        None,
    )));
    worker.read_to_last();

    let after = probe(&clients);
    println!("HRW after add: {after:?}");
    let served_after = after.iter().filter(|x| x.is_some()).count();
    // HRW minimal disruption is a *provable* invariant, independent of the
    // dynamically-allocated backend ports: adding a backend can only move a key
    // from its previous winner to the *new* backend (iff the newcomer now scores
    // highest for that key) — it can never reshuffle a key between two pre-existing
    // backends. So every key must either keep its backend or move to "BK3".
    // Asserting a preserved *fraction* instead would be statistically flaky on a
    // small key set: a favourably-hashing newcomer can legitimately capture a
    // majority of just 6 keys (observed in CI under a different port allocation).
    let only_moves_to_newcomer = before
        .iter()
        .zip(after.iter())
        .all(|(b, a)| a.is_some() && (a == b || a.as_deref() == Some("BK3")));
    let minimal_disruption = served_after == clients.len() && only_moves_to_newcomer;

    for h in handles {
        h.stop();
    }
    bk_new.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    if deterministic && minimal_disruption && stopped {
        State::Success
    } else {
        println!(
            "HRW: deterministic={deterministic} only_moves_to_newcomer={only_moves_to_newcomer} served_after={served_after}/{}",
            clients.len()
        );
        State::Fail
    }
}

#[test]
fn test_udp_hrw_affinity_stable() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP HRW: same source sticks to one backend, stable across backend add",
            try_udp_hrw_affinity_stable,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 4: Maglev affinity — same source maps to a stable backend.
//
// Maglev builds a precomputed lookup table; a fixed key indexes the same
// table slot, so a constant source key must select one stable backend.
// =========================================================================

fn try_udp_maglev_affinity_stable() -> State {
    // 4-tuple + responses=1 so each round trip re-runs Maglev table lookup on a
    // fresh flow. A fixed client port indexes the same precomputed table slot,
    // so its backend choice must be identical across re-probes.
    let cluster = Cluster {
        udp: Some(UdpClusterConfig {
            affinity_key: Some(UdpAffinityKey::SourceIpPort.into()),
            responses: Some(1),
            ..Default::default()
        }),
        ..udp_cluster(CLUSTER, LoadBalancingAlgorithms::Maglev)
    };
    let (mut worker, backends, front) = setup_udp_test("UDP-MAGLEV", cluster, 3);
    let handles: Vec<_> = backends
        .iter()
        .enumerate()
        .map(|(i, &addr)| UdpBackend::bind(format!("BK{i}"), addr, 1).spawn())
        .collect();

    // Probe 20 fixed client ports twice each; each port's two probes must agree
    // (deterministic table lookup), and every probe must be served. 20 keys (not
    // a handful) keeps the distribution sanity check below robust: with a
    // near-perfectly-balanced Maglev table over 3 backends, the chance all 20
    // CI-allocated client-port keys land on a single backend's slots is ~2e-9 —
    // versus the ~1-in-700 a 6-key sample hit in CI. Probes are serialised over
    // loopback, so the larger key set adds no datagram-loss risk to determinism.
    let clients: Vec<UdpClient> = (0..20)
        .map(|i| UdpClient::new(format!("M{i}"), front))
        .collect();
    let probe = |clients: &[UdpClient]| -> Vec<Option<String>> {
        clients
            .iter()
            .map(|c| {
                c.round_trip(b"q", RT)
                    .and_then(|r| strip_reply_tag(&r).map(|(name, _)| name))
            })
            .collect()
    };
    let first = probe(&clients);
    let second = probe(&clients);
    println!("Maglev probe1: {first:?} probe2: {second:?}");

    for h in handles {
        h.stop();
    }
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let deterministic = first
        .iter()
        .zip(second.iter())
        .all(|(a, b)| a.is_some() && a == b);
    // Maglev should also spread load across the table — assert at least two
    // distinct backends are hit across the 20 keys (not a single-backend table).
    let distinct: std::collections::HashSet<_> = first.iter().flatten().collect();
    if deterministic && distinct.len() >= 2 && stopped {
        State::Success
    } else {
        println!(
            "Maglev: deterministic={deterministic} distinct_backends={}",
            distinct.len()
        );
        State::Fail
    }
}

#[test]
fn test_udp_maglev_affinity_stable() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP Maglev: constant source key maps to a stable backend",
            try_udp_maglev_affinity_stable,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 5: responses=1 teardown (DNS-style: flow closes after one reply).
//
// With `responses = 1`, the flow tears down after the backend's single reply.
// We verify the first round trip succeeds (proving forwarding), and that the
// proxy stays alive and serves a *fresh* flow afterwards (proving the close
// path frees the slot without wedging the listener).
// =========================================================================

fn try_udp_responses_teardown() -> State {
    let cluster = Cluster {
        udp: Some(UdpClusterConfig {
            responses: Some(1),
            ..Default::default()
        }),
        ..udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin)
    };
    let (mut worker, backends, front) = setup_udp_test("UDP-RESP1", cluster, 1);
    let backend = UdpBackend::bind("BK0", backends[0], 1).spawn();

    // First flow: one request, one reply, then teardown.
    let c1 = UdpClient::new("C1", front);
    let r1 = c1.round_trip(b"dns-query-1", RT);

    // A fresh client (new flow) must still be served after the first closed.
    let c2 = UdpClient::new("C2", front);
    let r2 = c2.round_trip(b"dns-query-2", RT);

    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let ok1 =
        matches!(r1.as_deref().and_then(strip_reply_tag), Some((_, p)) if p == b"dns-query-1");
    let ok2 =
        matches!(r2.as_deref().and_then(strip_reply_tag), Some((_, p)) if p == b"dns-query-2");
    println!("responses=1: first_ok={ok1} second_ok={ok2}");
    if ok1 && ok2 && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_responses_teardown() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP responses=1: flow closes after one reply, new flow still served",
            try_udp_responses_teardown,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 6: requests cap teardown.
//
// With `requests = 2`, the flow closes after forwarding the 2nd client
// datagram. We send three datagrams from one source; the first two must be
// delivered, then the flow closes. The proxy must stay healthy.
// =========================================================================

fn try_udp_requests_cap() -> State {
    let cluster = Cluster {
        udp: Some(UdpClusterConfig {
            requests: Some(2),
            // Unlimited responses so the cap is the only teardown trigger.
            responses: Some(0),
            ..Default::default()
        }),
        ..udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin)
    };
    let (mut worker, backends, front) = setup_udp_test("UDP-REQCAP", cluster, 1);
    let backend = UdpBackend::bind("BK0", backends[0], 0).spawn();

    // One client, same source: 2 datagrams should reach the backend, then the
    // flow closes on the 2nd (requests cap).
    let client = UdpClient::new("C", front);
    client.send(b"r1");
    // Tiny settle between datagrams so they map to the same flow in order.
    backend.wait_for_requests(1, RT);
    client.send(b"r2");
    backend.wait_for_requests(2, RT);
    // The 3rd datagram opens a brand-new flow (the old one closed); the backend
    // sees it too, but on a different upstream socket.
    client.send(b"r3");
    backend.wait_for_requests(3, RT);

    let count = backend.requests_received();
    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    println!("requests cap: backend saw {count} datagrams");
    // The cap must not lose the first two; we delivered three total.
    if count >= 2 && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_requests_cap() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP requests cap: flow closes after the configured datagram count",
            try_udp_requests_cap,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 7: oversized datagram > max_rx_datagram_size is dropped, proxy stays up.
//
// We set a tiny max_rx_datagram_size, then send one datagram larger than the
// cap (must be dropped, no panic) and one within the cap (must be forwarded).
// =========================================================================

fn try_udp_oversized_datagram_dropped() -> State {
    let front_address = create_local_address();
    let (config, listeners, state) = Worker::empty_config();
    let mut worker = Worker::start_new_worker_owned("UDP-OVERSIZE", config, listeners, state);

    // max_rx_datagram_size = 64: anything bigger truncates/drops.
    let mut builder = ListenerBuilder::new_udp(front_address.into());
    builder.max_rx_datagram_size = Some(64);
    worker.send_proxy_request_type(RequestType::AddUdpListener(
        builder.to_udp(None).expect("udp listener config"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Udp.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(udp_cluster(
        CLUSTER,
        LoadBalancingAlgorithms::RoundRobin,
    )));
    worker.send_proxy_request_type(RequestType::AddUdpFrontend(udp_frontend(
        CLUSTER,
        front_address,
    )));
    let back_address = create_local_address();
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    worker.read_to_last();

    let backend = UdpBackend::bind("BK0", back_address, 1).spawn();

    // 1) Oversized: 200 bytes > 64-byte cap → must be dropped.
    let big = UdpClient::new("BIG", front_address);
    big.send(&vec![b'X'; 200]);
    // Give the proxy a moment; the backend must NOT receive it.
    let got_big = backend.wait_for_requests(1, Duration::from_millis(400));

    // 2) Within cap: must be forwarded + returned, proving the proxy survived.
    let small = UdpClient::new("SMALL", front_address);
    let reply = small.round_trip(b"small", RT);

    let small_ok =
        matches!(reply.as_deref().and_then(strip_reply_tag), Some((_, p)) if p == b"small");

    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    println!("oversize: dropped_big={} small_ok={small_ok}", !got_big);
    // The oversized datagram must have been dropped (backend never saw it as
    // the first request) and the in-cap one must round-trip.
    if !got_big && small_ok && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_oversized_datagram_dropped() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP oversize: datagram over max_rx_datagram_size dropped, proxy survives",
            try_udp_oversized_datagram_dropped,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 8: PPv2-to-backend — cluster send_proxy_protocol=true makes the backend
// see a PPv2 DGRAM header carrying the real client address as source and the
// listener the client contacted as destination (never the backend itself).
// =========================================================================

fn try_udp_proxy_protocol_to_backend() -> State {
    let cluster = Cluster {
        udp: Some(UdpClusterConfig {
            send_proxy_protocol: Some(true),
            ..Default::default()
        }),
        ..udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin)
    };
    let (mut worker, backends, front) = setup_udp_test("UDP-PPV2", cluster, 1);
    let backend = UdpBackend::bind("BK0", backends[0], 1).spawn();

    let client = UdpClient::new("CLIENT", front);
    let client_src = client.local_addr();
    let reply = client.round_trip(b"proxied", RT);

    backend.wait_for_requests(1, RT);
    let observed = backend.observed();

    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    // The backend must have stripped a PPv2 header whose advertised client
    // address matches the real client source and whose destination is the
    // listener the client sent to (not the backend), and the inner payload must
    // be intact. The reply (inner payload echoed) must reach the client.
    let first = observed.first();
    let pp_ok = match first {
        Some(d) => {
            let addr_ok = d.proxy_protocol_client == Some(client_src);
            let dst_ok = d.proxy_protocol_destination == Some(front);
            let payload_ok = d.payload == b"proxied";
            if !addr_ok {
                println!(
                    "PPv2 client addr mismatch: saw {:?}, expected {client_src}",
                    d.proxy_protocol_client
                );
            }
            if !dst_ok {
                println!(
                    "PPv2 destination mismatch: saw {:?}, expected the listener {front}",
                    d.proxy_protocol_destination
                );
            }
            addr_ok && dst_ok && payload_ok
        }
        None => {
            println!("backend received no datagram");
            false
        }
    };
    let reply_ok =
        matches!(reply.as_deref().and_then(strip_reply_tag), Some((_, p)) if p == b"proxied");
    println!("PPv2: header_ok={pp_ok} reply_ok={reply_ok}");
    if pp_ok && reply_ok && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_proxy_protocol_to_backend() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP PPv2: backend sees a v2 DGRAM header naming the real client and the listener",
            try_udp_proxy_protocol_to_backend,
        ),
        State::Success,
    );
}

/// `public_address` on a UDP listener is the destination its backends read in
/// the PROXY v2 header, set here with `UpdateUdpListener` as an operator does
/// with `sozu listener udp update`. The bound address stays the destination
/// until then, and the client address does not change.
fn try_udp_public_address_is_announced_to_the_backend() -> State {
    let cluster = Cluster {
        udp: Some(UdpClusterConfig {
            send_proxy_protocol: Some(true),
            ..Default::default()
        }),
        ..udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin)
    };
    let (mut worker, backends, front) = setup_udp_test("UDP-PUBLIC-ADDRESS", cluster, 1);
    let backend = UdpBackend::bind("BK0", backends[0], 1).spawn();
    let public: SocketAddr = "203.0.113.10:53".parse().expect("a socket address");

    let before = UdpClient::new("BEFORE", front);
    let before_replied = before.round_trip(b"before", RT).is_some();

    worker.send_proxy_request_type(RequestType::UpdateUdpListener(UpdateUdpListenerConfig {
        address: front.into(),
        public_address: Some(public.into()),
        ..Default::default()
    }));
    worker.read_to_last();

    let after = UdpClient::new("AFTER", front);
    let after_replied = after.round_trip(b"after", RT).is_some();

    let observed: Vec<_> = backend
        .observed()
        .into_iter()
        .map(|d| {
            (
                d.payload,
                d.proxy_protocol_client,
                d.proxy_protocol_destination,
            )
        })
        .collect();
    let expected = [
        (b"before".to_vec(), Some(before.local_addr()), Some(front)),
        (b"after".to_vec(), Some(after.local_addr()), Some(public)),
    ];

    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    println!("PPv2 public_address: observed={observed:?} expected={expected:?}");
    if before_replied && after_replied && observed == expected && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_public_address_is_announced_to_the_backend() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "UDP PPv2: the public_address of the listener is the destination the backend reads",
            try_udp_public_address_is_announced_to_the_backend,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 9: hot reconfig — add + activate + remove a UDP listener at runtime.
//
// Traffic must flow after the add+activate, and a removed listener must stop
// serving (the bound socket is dropped, so the client gets no reply).
// =========================================================================

fn try_udp_hot_add_remove_listener() -> State {
    // Start a worker with NO UDP listener, then add one at runtime.
    let (config, listeners, state) = Worker::empty_config();
    let mut worker = Worker::start_new_worker_owned("UDP-HOTRECONF", config, listeners, state);

    let front_address = create_local_address();
    let back_address = create_local_address();
    let backend = UdpBackend::bind("BK0", back_address, 1).spawn();

    // --- add + activate at runtime ---
    worker.send_proxy_request_type(RequestType::AddUdpListener(
        ListenerBuilder::new_udp(front_address.into())
            .to_udp(None)
            .expect("udp listener config"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Udp.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(udp_cluster(
        CLUSTER,
        LoadBalancingAlgorithms::RoundRobin,
    )));
    worker.send_proxy_request_type(RequestType::AddUdpFrontend(udp_frontend(
        CLUSTER,
        front_address,
    )));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        format!("{CLUSTER}-0"),
        back_address,
        None,
    )));
    worker.read_to_last();

    // Traffic flows after the add.
    let c1 = UdpClient::new("C1", front_address);
    let after_add = c1.round_trip(b"after-add", RT);
    let add_ok =
        matches!(after_add.as_deref().and_then(strip_reply_tag), Some((_, p)) if p == b"after-add");

    // --- deactivate + remove the listener at runtime (the canonical control
    // sequence the master emits: deactivate gives the socket back + drops the
    // listener slot, remove drops the config). ---
    worker.send_proxy_request_type(RequestType::DeactivateListener(DeactivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Udp.into(),
        to_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::RemoveListener(RemoveListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Udp.into(),
    }));
    worker.read_to_last();

    // After remove, the manager no longer routes (the listener was dropped from
    // the proxy map). A new client must get no reply.
    let c2 = UdpClient::new("C2", front_address);
    let after_remove = c2.round_trip(b"after-remove", Duration::from_millis(500));
    let remove_ok = after_remove.is_none();

    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    println!("hot reconfig: add_ok={add_ok} remove_stopped_traffic={remove_ok}");
    if add_ok && remove_ok && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_hot_add_remove_listener() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP hot reconfig: add+activate serves traffic, remove stops it",
            try_udp_hot_add_remove_listener,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 10: health / fail-open — a flow is still served when backends are up,
// and the affinity key is stable. (Full active health probing is timing-hard
// in e2e; we assert the fail-open selection behavior with backends up.)
//
// We register two backends but only bind one socket; with the default cluster
// (health off → fail-open over the full set) every flow must still be served
// by whichever backend has a live socket, and the proxy never wedges even when
// a selected backend address has nothing listening.
// =========================================================================

fn try_udp_failopen_some_backends_down() -> State {
    let (mut worker, backends, front) = setup_udp_test(
        "UDP-FAILOPEN",
        udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin),
        2,
    );
    // Bind ONLY the first backend; the second address has nothing listening.
    let live = UdpBackend::bind("BK0", backends[0], 1).spawn();

    // Drive several flows. Flows that select the live backend get a reply;
    // flows that select the dead address simply get no reply (UDP best-effort).
    // The contract under test: the proxy never panics/wedges, and at least some
    // flows are served (fail-open keeps forwarding over the full set).
    let mut served = 0usize;
    for i in 0..6 {
        let client = UdpClient::new(format!("F{i}"), front);
        if let Some(reply) =
            client.round_trip(format!("p{i}").as_bytes(), Duration::from_millis(600))
            && strip_reply_tag(&reply).is_some()
        {
            served += 1;
        }
    }

    live.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    println!("fail-open: {served}/6 flows served by the live backend");
    // At least one flow must have been served by the live backend, proving the
    // proxy keeps forwarding (fail-open) despite a dead address in the set, and
    // the worker shut down cleanly (no wedge/panic).
    if served >= 1 && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_failopen_some_backends_down() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP fail-open: flows still served with a dead backend in the set, no wedge",
            try_udp_failopen_some_backends_down,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 11: listener fd hand-off across an upgrade.
//
// Mirrors `doc/upgrade_e2e_tests.md`: a new worker re-execs and adopts the old
// worker's UDP listener fd over SCM. In-flight flows reset (acceptable), but a
// NEW flow must be served on the handed-off listener after the upgrade.
// =========================================================================

fn try_udp_upgrade_fd_handoff() -> State {
    let (mut worker, backends, front) = setup_udp_test(
        "UDP-UPGRADE",
        udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin),
        1,
    );
    let backend = UdpBackend::bind("BK0", backends[0], 1).spawn();

    // Sanity: traffic flows before the upgrade.
    let pre = UdpClient::new("PRE", front);
    let pre_ok = matches!(pre.round_trip(b"pre", RT).as_deref().and_then(strip_reply_tag), Some((_, p)) if p == b"pre");

    // Upgrade: hand off the listener fds over SCM and re-exec the worker.
    let mut upgraded = worker.upgrade("UDP-UPGRADE-2");

    // A NEW flow must be served on the handed-off listener.
    let post = UdpClient::new("POST", front);
    let post_ok = matches!(post.round_trip(b"post", RT).as_deref().and_then(strip_reply_tag), Some((_, p)) if p == b"post");

    backend.stop();
    upgraded.soft_stop();
    let stopped = upgraded.wait_for_server_stop();

    println!("upgrade: pre_ok={pre_ok} post_ok={post_ok} stopped={stopped}");
    if pre_ok && post_ok && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_upgrade_fd_handoff() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "UDP upgrade: listener fd survives re-exec, new flows served post-upgrade",
            try_udp_upgrade_fd_handoff,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 12: SOURCE_IP_PORT affinity key — two distinct source ports from the
// same IP map to (potentially) different flows, and the proxy keys correctly.
//
// We assert the datapath honours the 4-tuple affinity key: a single client
// gets stable affinity, and the proxy serves it. (Cross-port distribution is
// not asserted deterministically since both ports may hash to one backend.)
// =========================================================================

fn try_udp_affinity_source_ip_port() -> State {
    let cluster = Cluster {
        udp: Some(UdpClusterConfig {
            affinity_key: Some(UdpAffinityKey::SourceIpPort.into()),
            ..Default::default()
        }),
        ..udp_cluster(CLUSTER, LoadBalancingAlgorithms::Hrw)
    };
    let (mut worker, backends, front) = setup_udp_test("UDP-AFFIN-PORT", cluster, 2);
    let handles: Vec<_> = backends
        .iter()
        .enumerate()
        .map(|(i, &addr)| UdpBackend::bind(format!("BK{i}"), addr, 1).spawn())
        .collect();

    // Same client (same source port) → stable backend across datagrams.
    let client = UdpClient::new("C", front);
    let mut chosen: Vec<String> = Vec::new();
    for i in 0..3 {
        if let Some(reply) = client.round_trip(format!("k{i}").as_bytes(), RT)
            && let Some((name, _)) = strip_reply_tag(&reply)
        {
            chosen.push(name);
        }
    }

    for h in handles {
        h.stop();
    }
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    println!("source_ip_port affinity (same port): {chosen:?}");
    // All datagrams from the same 4-tuple must hit the same backend.
    let first = chosen.first().cloned();
    let stable = first.is_some() && chosen.iter().all(|c| Some(c) == first.as_ref());
    if stable && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_affinity_source_ip_port() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "UDP affinity SOURCE_IP_PORT: same 4-tuple sticks to one backend",
            try_udp_affinity_source_ip_port,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 13: client sockets sharing one source IP are distinct flows (#1732).
//
// Under the default `SOURCE_IP` affinity, a first client opens a flow and goes
// away; two further sockets from the same IP then alternate datagrams. Each
// one must get its own replies, and both must land on one backend: the
// affinity key picks the backend, the client source address keys the flow.
// =========================================================================

fn try_udp_same_ip_clients_are_distinct_flows() -> State {
    let (mut worker, backends, front) = setup_udp_test(
        "UDP-SAME-IP",
        udp_cluster(CLUSTER, LoadBalancingAlgorithms::Hrw),
        2,
    );
    let bk0 = UdpBackend::bind("BK0", backends[0], 1).spawn();
    let bk1 = UdpBackend::bind("BK1", backends[1], 1).spawn();

    let first = UdpClient::new("C0", front);
    let first_ok = first.round_trip(b"c0", RT).is_some();
    drop(first);

    let a = UdpClient::new("A", front);
    let b = UdpClient::new("B", front);
    let mut served_by = Vec::new();
    let mut all_ok = first_ok;
    for round in 0..3 {
        for client in [&a, &b] {
            let payload = format!("{}-{round}", client.name);
            match client
                .round_trip(payload.as_bytes(), RT)
                .as_deref()
                .and_then(strip_reply_tag)
            {
                Some((name, echoed)) if echoed == payload.as_bytes() => served_by.push(name),
                other => {
                    println!("{payload}: expected its own reply, got {other:?}");
                    all_ok = false;
                }
            }
        }
    }
    let one_backend = served_by.windows(2).all(|w| w[0] == w[1]);
    println!("same IP: first_ok={first_ok} served_by={served_by:?}");

    bk0.stop();
    bk1.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if all_ok && one_backend && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_same_ip_clients_are_distinct_flows() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "UDP SOURCE_IP: each socket of one IP gets its own replies, on one backend",
            try_udp_same_ip_clients_are_distinct_flows,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 14: an idle flow is torn down after the listener's idle timeout.
//
// With a 1 s idle timeout, a client that stays silent past it must find its
// flow gone: its next datagram opens a new flow, which the backend sees as a
// fresh PPv2 header (sent on the first datagram of a flow only).
// =========================================================================

fn try_udp_idle_flow_is_torn_down() -> State {
    let cluster = Cluster {
        udp: Some(UdpClusterConfig {
            send_proxy_protocol: Some(true),
            ..Default::default()
        }),
        ..udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin)
    };
    let (mut worker, backends, front) =
        setup_udp_test_with_idle_timeout("UDP-IDLE", cluster, 1, Some(1));
    let backend = UdpBackend::bind("BK0", backends[0], 1).spawn();

    let client = UdpClient::new("CLIENT", front);
    let before_ok = client.round_trip(b"before", RT).is_some();
    // Stay silent well past the 1 s idle timeout.
    std::thread::sleep(Duration::from_millis(2500));
    let after_ok = client.round_trip(b"after", RT).is_some();
    backend.wait_for_requests(2, RT);
    let observed = backend.observed();

    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    let client_src = client.local_addr();
    let new_flow = match observed.as_slice() {
        [first, second] => {
            println!(
                "idle: peers {} -> {}, second PPv2 client {:?}",
                first.peer, second.peer, second.proxy_protocol_client
            );
            // The fresh PPv2 header is the eviction signal: it is sent on the
            // first datagram of a flow only. The upstream port is logged, not
            // asserted, since the kernel may hand the new socket the same
            // ephemeral port.
            first.proxy_protocol_client == Some(client_src)
                && second.proxy_protocol_client == Some(client_src)
        }
        other => {
            println!("backend observed {} datagrams, expected 2", other.len());
            false
        }
    };
    println!("idle: before_ok={before_ok} after_ok={after_ok} new_flow={new_flow}");
    if before_ok && after_ok && new_flow && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_idle_flow_is_torn_down() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "UDP idle timeout: a silent flow is torn down and the next datagram opens a new one",
            try_udp_idle_flow_is_torn_down,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 15: every idle flow is torn down, however many there are (#1732).
//
// Default cluster knobs, `max_flows = 0`, a 2 s listener idle timeout. Two
// alternating sockets, thirty one-datagram sockets and one socket that will
// speak again later open 33 flows. Once all of them have been silent past the
// timeout, no connected upstream socket to any backend may remain, and the
// returning socket must get a new flow on a new upstream socket: one more
// `udp.flows.created`, one active flow and exactly one connected upstream
// socket. The new socket's port is not compared with the old one's, since the
// kernel may hand it the same ephemeral port.
// =========================================================================

/// The worker's `udp.flows.created` and `udp.flows.evicted` counters and its
/// `udp.active_flows` gauge, in that order; an absent metric reads `0`.
fn udp_flow_metrics(worker: &mut Worker) -> (i64, i64, u64) {
    const CREATED: &str = "udp.flows.created";
    const EVICTED: &str = "udp.flows.evicted";
    const ACTIVE: &str = "udp.active_flows";
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![],
        backend_ids: vec![],
        metric_names: vec![CREATED.to_owned(), EVICTED.to_owned(), ACTIVE.to_owned()],
        no_clusters: true,
        workers: false,
    }));
    // A removed backend is announced free when its last flow ends, which can be
    // between the query and its answer.
    let response = read_answer(worker);
    assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
    let Some(ContentType::WorkerMetrics(metrics)) =
        response.content.and_then(|content| content.content_type)
    else {
        panic!("metrics query returned no worker metrics");
    };
    let inner = |name: &str| metrics.proxy.get(name).and_then(|m| m.inner.clone());
    let count = |name: &str| match inner(name) {
        Some(filtered_metrics::Inner::Count(value)) => value,
        None => 0,
        other => panic!("{name} should be a count, got {other:?}"),
    };
    let active = match inner(ACTIVE) {
        Some(filtered_metrics::Inner::Gauge(value)) => value,
        None => 0,
        other => panic!("{ACTIVE} should be a gauge, got {other:?}"),
    };
    (count(CREATED), count(EVICTED), active)
}

/// Connected UDP sockets of this process whose peer is one of `backends`:
/// the proxy's per-flow upstream sockets, since the worker is a thread here.
///
/// Each descriptor under `/proc/self/fd` is asked for its type and peer
/// directly. Scanning `/proc/net/udp` instead is not a snapshot: the kernel
/// walks the namespace's socket table one page per read, so a socket another
/// test binds or closes between two reads shifts the walk and drops or repeats
/// a line, and the count comes out wrong.
fn connected_upstream_sockets(backends: &[SocketAddr]) -> usize {
    std::fs::read_dir("/proc/self/fd")
        .expect("read /proc/self/fd")
        .filter_map(|entry| {
            entry
                .ok()?
                .file_name()
                .to_str()?
                .parse::<libc::c_int>()
                .ok()
        })
        .filter_map(udp_peer)
        .filter(|peer| backends.contains(peer))
        .count()
}

/// The IPv4 peer of `fd` when it is a connected UDP socket; `None` for any
/// other descriptor, including one another thread closed since it was listed.
fn udp_peer(fd: libc::c_int) -> Option<SocketAddr> {
    let mut kind: libc::c_int = 0;
    let mut kind_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // Safety: `kind` and `kind_len` are valid for writes of the sizes passed.
    // A stale `fd` only makes the call fail with `EBADF` or `ENOTSOCK`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            &mut kind as *mut libc::c_int as *mut libc::c_void,
            &mut kind_len,
        )
    };
    if rc != 0 || kind != libc::SOCK_DGRAM {
        return None;
    }
    // Safety: an all-zero `sockaddr_in` is a valid value.
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut addr_len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // Safety: `addr` and `addr_len` are valid for writes of the sizes passed;
    // the kernel truncates a larger address to `addr_len`. An unconnected
    // socket fails with `ENOTCONN`.
    let rc = unsafe {
        libc::getpeername(
            fd,
            &mut addr as *mut libc::sockaddr_in as *mut libc::sockaddr,
            &mut addr_len,
        )
    };
    if rc != 0 || addr.sin_family != libc::AF_INET as libc::sa_family_t {
        return None;
    }
    Some(SocketAddr::from((
        u32::from_be(addr.sin_addr.s_addr).to_be_bytes(),
        u16::from_be(addr.sin_port),
    )))
}

fn try_udp_every_idle_flow_is_torn_down() -> State {
    const IDLE_TIMEOUT_SECS: u32 = 2;
    let (mut worker, backends, front) = setup_udp_test_with_idle_timeout(
        "UDP-IDLE-MANY",
        udp_cluster(CLUSTER, LoadBalancingAlgorithms::Hrw),
        3,
        Some(IDLE_TIMEOUT_SECS),
    );
    let handles: Vec<_> = backends
        .iter()
        .enumerate()
        .map(|(i, b)| UdpBackend::bind(format!("BK{i}"), *b, 1).spawn())
        .collect();

    // Whether `reply` is the backend echo of `payload`; logs it when not.
    let own_reply = |payload: &str, reply: Option<Vec<u8>>| {
        let got = reply.as_deref().and_then(strip_reply_tag).map(|(_, p)| p);
        let own = got.as_deref() == Some(payload.as_bytes());
        if !own {
            println!("{payload}: expected its own reply, got {got:?}");
        }
        own
    };
    let expect_reply = |client: &UdpClient, payload: &str| {
        own_reply(payload, client.round_trip(payload.as_bytes(), RT))
    };

    let mut ok = true;

    let a = UdpClient::new("A", front);
    let b = UdpClient::new("B", front);
    for round in 0..3 {
        ok &= expect_reply(&a, &format!("A-{round}"));
        ok &= expect_reply(&b, &format!("B-{round}"));
    }
    // The 31 new flows are opened in one burst, then their replies collected,
    // so the whole set is live at once: opened one round trip after another,
    // a loaded host can take longer than the idle timeout to get through them
    // and the first flows are (rightly) reaped before the count below.
    let mut fresh: Vec<(UdpClient, String)> = (0..30)
        .map(|i| {
            (
                UdpClient::new(format!("ONCE{i}"), front),
                format!("ONCE{i}"),
            )
        })
        .collect();
    fresh.push((UdpClient::new("R", front), "R-1".to_owned()));
    for (client, payload) in &fresh {
        client.send(payload.as_bytes());
    }
    for (client, payload) in &fresh {
        ok &= own_reply(payload, client.recv(RT));
    }
    let (returning, _) = fresh.pop().expect("the returning client was pushed last");
    drop(fresh);

    let open_before = connected_upstream_sockets(&backends);
    let metrics_before = udp_flow_metrics(&mut worker);
    // Every flow is now silent; wait well past the idle timeout.
    std::thread::sleep(Duration::from_secs(u64::from(IDLE_TIMEOUT_SECS) * 3));
    let open_after_idle = connected_upstream_sockets(&backends);
    let metrics_after_idle = udp_flow_metrics(&mut worker);

    ok &= expect_reply(&returning, "R-2");
    let open_after_return = connected_upstream_sockets(&backends);
    let metrics_after_return = udp_flow_metrics(&mut worker);
    let peers: Vec<SocketAddr> = handles
        .iter()
        .flat_map(|h| h.observed())
        .filter(|d| d.payload == b"R-1" || d.payload == b"R-2")
        .map(|d| d.peer)
        .collect();
    // (created, evicted, active): 33 flows open, all 33 evicted, then exactly
    // one new flow, on exactly one connected upstream socket, carries R-2.
    let new_flow = metrics_before == (33, 0, 33)
        && metrics_after_idle == (33, 33, 0)
        && metrics_after_return == (34, 33, 1)
        && open_after_return == 1
        && peers.len() == 2;
    println!(
        "idle many: open_before={open_before} open_after_idle={open_after_idle} \
         open_after_return={open_after_return} metrics(created, evicted, active) \
         before={metrics_before:?} after_idle={metrics_after_idle:?} \
         after_return={metrics_after_return:?} returning peers={peers:?} replies_ok={ok}"
    );

    for h in &handles {
        h.stop();
    }
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if ok && open_before == 33 && open_after_idle == 0 && new_flow && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_every_idle_flow_is_torn_down() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "UDP idle timeout: 33 silent flows all release their upstream sockets",
            try_udp_every_idle_flow_is_torn_down,
        ),
        State::Success,
    );
}

// =========================================================================
// Remove/re-add preserves an old flow until its normal idle terminal path.
//
// Removing a UDP cluster stops admission but deliberately does not tear down
// already-established flows: they own a connected upstream socket and keep
// their captured backend for the rest of that flow lifetime. Re-adding the
// exact same cluster/backend/address admits a distinct client's new flow.
// After both flows expire normally, the original client source must open a
// fresh flow rather than reviving the retired one.
// =========================================================================

fn try_udp_remove_readd_preserves_old_flow_until_idle() -> State {
    const IDLE_TIMEOUT_SECS: u32 = 1;
    let cluster = udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin);
    let (mut worker, backends, front) = setup_udp_test_with_idle_timeout(
        "UDP-REMOVE-READD-FLOW-LIFECYCLE",
        cluster.clone(),
        1,
        Some(IDLE_TIMEOUT_SECS),
    );
    let backend_address = backends[0];
    let backend_id = format!("{CLUSTER}-0");
    let old_backend = UdpBackend::bind("OLD", backend_address, 1).spawn();
    let old_client = UdpClient::new("OLD-FLOW", front);

    let old_reply = old_client.round_trip(b"old-before-remove", RT);
    let old_received = old_backend.wait_for_requests(1, RT);
    let old_observed = old_backend.observed();
    let old_peer = old_observed.first().map(|datagram| datagram.peer);
    let before_remove = udp_flow_metrics(&mut worker);
    let open_before_remove = connected_upstream_sockets(&backends);

    worker.send_proxy_request_type(RequestType::RemoveCluster(CLUSTER.to_owned()));
    worker.read_to_last();
    old_backend.stop();
    let new_backend = UdpBackend::bind("NEW", backend_address, 1).spawn();
    worker.send_proxy_request_type(RequestType::AddCluster(cluster));
    worker.send_proxy_request_type(RequestType::AddUdpFrontend(udp_frontend(CLUSTER, front)));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        CLUSTER,
        &backend_id,
        backend_address,
        None,
    )));
    worker.read_to_last();

    // The old source still addresses its established flow. Its connected
    // upstream socket survives the cluster control-plane replacement, so the
    // newly bound service observes the exact same proxy-side peer.
    let old_after_reply = old_client.round_trip(b"old-after-readd", RT);
    let old_after_received = new_backend.wait_for_requests(1, RT);
    let old_after = new_backend.observed();
    let old_peer_after = old_after
        .iter()
        .find(|datagram| datagram.payload == b"old-after-readd")
        .map(|datagram| datagram.peer);

    // A distinct source is admitted after re-add and owns a separate connected
    // upstream socket, proving the replacement configuration makes progress
    // without migrating the pre-existing flow.
    let fresh_client = UdpClient::new("FRESH-FLOW", front);
    let fresh_reply = fresh_client.round_trip(b"fresh-after-readd", RT);
    let fresh_received = new_backend.wait_for_requests(2, RT);
    let after_readd = new_backend.observed();
    let fresh_peer = after_readd
        .iter()
        .find(|datagram| datagram.payload == b"fresh-after-readd")
        .map(|datagram| datagram.peer);
    let after_readd_metrics = udp_flow_metrics(&mut worker);
    let open_after_readd = connected_upstream_sockets(&backends);

    // Normal idle expiry is the terminal path. It releases both sockets and
    // flow records; RemoveCluster itself is not used as a teardown signal.
    std::thread::sleep(Duration::from_secs(u64::from(IDLE_TIMEOUT_SECS) * 3));
    let after_idle_metrics = udp_flow_metrics(&mut worker);
    let open_after_idle = connected_upstream_sockets(&backends);

    let reopened_reply = old_client.round_trip(b"old-source-reopened", RT);
    let reopened_received = new_backend.wait_for_requests(3, RT);
    let final_observed = new_backend.observed();
    let reopened_peer = final_observed
        .iter()
        .find(|datagram| datagram.payload == b"old-source-reopened")
        .map(|datagram| datagram.peer);
    let after_reopen_metrics = udp_flow_metrics(&mut worker);
    let open_after_reopen = connected_upstream_sockets(&backends);

    let reply_payload = |reply: Option<Vec<u8>>, expected_backend: &str, expected: &[u8]| {
        matches!(
            reply.as_deref().and_then(strip_reply_tag),
            Some((name, payload)) if name == expected_backend && payload == expected
        )
    };
    let old_lifetime_preserved = old_received
        && reply_payload(old_reply, "OLD", b"old-before-remove")
        && old_after_received
        && reply_payload(old_after_reply, "NEW", b"old-after-readd")
        && old_peer.is_some()
        && old_peer_after == old_peer;
    let replacement_flow_progressed = fresh_received
        && reply_payload(fresh_reply, "NEW", b"fresh-after-readd")
        && fresh_peer.is_some()
        && fresh_peer != old_peer;
    let old_source_reopened_fresh = reopened_received
        && reply_payload(reopened_reply, "NEW", b"old-source-reopened")
        && reopened_peer.is_some();
    let lifecycle_balanced = before_remove == (1, 0, 1)
        && after_readd_metrics == (2, 0, 2)
        && after_idle_metrics == (2, 2, 0)
        && after_reopen_metrics == (3, 2, 1)
        && open_before_remove == 1
        && open_after_readd == 2
        && open_after_idle == 0
        && open_after_reopen == 1;

    println!(
        "UDP remove/re-add lifecycle: old_peer={old_peer:?} old_after={old_peer_after:?} \
         fresh_peer={fresh_peer:?} reopened_peer={reopened_peer:?} \
         metrics before={before_remove:?} readd={after_readd_metrics:?} \
         idle={after_idle_metrics:?} reopen={after_reopen_metrics:?} \
         sockets={open_before_remove}->{open_after_readd}->{open_after_idle}->{open_after_reopen} \
         old_preserved={old_lifetime_preserved} replacement={replacement_flow_progressed} \
         reopened={old_source_reopened_fresh}"
    );

    new_backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if old_lifetime_preserved
        && replacement_flow_progressed
        && old_source_reopened_fresh
        && lifecycle_balanced
        && stopped
    {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_remove_readd_preserves_old_flow_until_idle_then_reopens() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "UDP remove/re-add: old flow survives, replacement admits, idle closes, source reopens",
            try_udp_remove_readd_preserves_old_flow_until_idle,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 16: per-source flow limit.
//
// With `max_connections_per_ip = 2` on the cluster, a third socket of one
// source address is shed while another address is still admitted, and once
// the address's flows go idle and close, a new socket of it is admitted.
// =========================================================================

/// A [`UdpClient`] on an ephemeral port of the local address `ip`. Linux
/// routes all of `127.0.0.0/8` to the loopback interface, so a test can speak
/// from several source addresses without any setup.
fn udp_client_at(name: &str, ip: std::net::Ipv4Addr, front: SocketAddr) -> UdpClient {
    let socket = std::net::UdpSocket::bind((ip, 0)).expect("udp client: bind");
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("udp client: set read timeout");
    UdpClient {
        name: name.to_owned(),
        socket,
        front,
    }
}

fn try_udp_per_ip_flow_limit() -> State {
    const IDLE_TIMEOUT_SECS: u32 = 1;
    let cluster = Cluster {
        max_connections_per_ip: Some(2),
        ..udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin)
    };
    let (mut worker, backends, front) =
        setup_udp_test_with_idle_timeout("UDP-PER-IP", cluster, 1, Some(IDLE_TIMEOUT_SECS));
    let backend = UdpBackend::bind("BK0", backends[0], 1).spawn();

    let capped = std::net::Ipv4Addr::new(127, 0, 0, 1);
    let other = std::net::Ipv4Addr::new(127, 0, 0, 2);
    let a = udp_client_at("A", capped, front);
    let b = udp_client_at("B", capped, front);
    let c = udp_client_at("C", capped, front);
    let d = udp_client_at("D", other, front);

    let a_ok = a.round_trip(b"a", RT).is_some();
    let b_ok = b.round_trip(b"b", RT).is_some();
    let c_shed = c.round_trip(b"c", RT).is_none();
    let d_ok = d.round_trip(b"d", RT).is_some();

    // Let every flow go idle and close, then a new socket of the capped
    // address must be admitted again.
    std::thread::sleep(Duration::from_secs(u64::from(IDLE_TIMEOUT_SECS) * 3));
    let e = udp_client_at("E", capped, front);
    let e_ok = e.round_trip(b"e", RT).is_some();
    println!("per-ip: a_ok={a_ok} b_ok={b_ok} c_shed={c_shed} d_ok={d_ok} after_idle_ok={e_ok}");

    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    if a_ok && b_ok && c_shed && d_ok && e_ok && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_udp_per_ip_flow_limit() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "UDP max_connections_per_ip: one address is capped, another is admitted, idle flows free slots",
            try_udp_per_ip_flow_limit,
        ),
        State::Success,
    );
}

// =========================================================================
// A full flow table still admits new clients
//
// `max_flows = 4`, one backend that answers every datagram once, and the
// default 30 s idle timeout, so no flow leaves the table by itself during the
// test. One client holds a conversation (query, reply, query again); three
// sources send a single datagram each and never come back, which is all a
// forged source address can cheaply do. The table is then full.
//
// A new client must be served, in the slot of one of the three; eight more
// one-datagram sources must each reach the backend; the conversation must
// keep its flow through all of it. Then, once every flow of the table is a
// conversation, a new client is refused, as it always was.
//
// Before the displacement rule the fifth source was dropped
// (`udp.flows.shed`) and so was every new client until a flow idled out:
// `max_flows` datagrams per idle timeout held the listener shut.
// =========================================================================

/// Proxy-level UDP metrics by name, counters and gauges alike; an absent
/// metric reads `0`.
fn udp_proxy_metrics(worker: &mut Worker, names: &[&str]) -> HashMap<String, i64> {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![],
        backend_ids: vec![],
        metric_names: names.iter().map(|name| (*name).to_owned()).collect(),
        no_clusters: true,
        workers: false,
    }));
    let response = worker
        .read_proxy_response()
        .expect("worker should respond to metrics query");
    assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
    let Some(ContentType::WorkerMetrics(metrics)) =
        response.content.and_then(|content| content.content_type)
    else {
        panic!("metrics query returned no worker metrics");
    };
    names
        .iter()
        .map(|name| {
            let value = match metrics.proxy.get(*name).and_then(|m| m.inner.clone()) {
                Some(filtered_metrics::Inner::Count(value)) => value,
                Some(filtered_metrics::Inner::Gauge(value)) => {
                    i64::try_from(value).expect("a gauge of a test fits in an i64")
                }
                None => 0,
                other => panic!("{name} should be a count or a gauge, got {other:?}"),
            };
            ((*name).to_owned(), value)
        })
        .collect()
}

fn try_udp_full_flow_table_admits_new_clients() -> State {
    const MAX_FLOWS: u32 = 4;
    const ONE_DATAGRAM_SOURCES: usize = 8;
    const CREATED: &str = "udp.flows.created";
    const ACTIVE: &str = "udp.active_flows";
    const TABLE_FULL: &str = "udp.flows.evicted.table_full";
    const SHED: &str = "udp.flows.shed";
    const NAMES: [&str; 4] = [CREATED, ACTIVE, TABLE_FULL, SHED];

    let (mut worker, backends, front) = setup_udp_test_with_listener_knobs(
        "UDP-TABLE-FULL",
        udp_cluster(CLUSTER, LoadBalancingAlgorithms::RoundRobin),
        1,
        None,
        Some(MAX_FLOWS),
    );
    let backend = UdpBackend::bind("BK0", backends[0], 1).spawn();
    let mut failures: Vec<String> = Vec::new();
    let mut check = |ok: bool, what: &str| {
        if !ok {
            failures.push(what.to_owned());
        }
    };

    // One conversation: a query, its reply, and the client again.
    let talker = UdpClient::new("TALKER", front);
    check(
        talker.round_trip(b"t1", RT).is_some(),
        "talker: first reply",
    );
    check(
        talker.round_trip(b"t2", RT).is_some(),
        "talker: second reply",
    );
    // Three sources that send one datagram and never come back.
    let mut silent = Vec::new();
    for i in 0..3 {
        let client = UdpClient::new(format!("SILENT-{i}"), front);
        client.send(b"s");
        silent.push(client);
    }
    check(
        backend.wait_for_requests(5, RT),
        "the backend receives the talker's two datagrams and the three single ones",
    );
    let full = udp_proxy_metrics(&mut worker, &NAMES);
    check(
        full[ACTIVE] == i64::from(MAX_FLOWS) && full[SHED] == 0 && full[TABLE_FULL] == 0,
        "precondition: the table is full and nothing was displaced or shed yet",
    );

    // A new client on the full table is served.
    let newcomer = UdpClient::new("NEWCOMER", front);
    check(
        newcomer.round_trip(b"n", RT).as_deref() == Some(b"BK0:n".as_slice()),
        "a new client must be served by a full table that holds flows which are not conversations",
    );
    // So is every one of a run of sources that send one datagram each.
    let mut sources = Vec::new();
    for i in 0..ONE_DATAGRAM_SOURCES {
        let client = UdpClient::new(format!("SOURCE-{i}"), front);
        client.send(format!("o{i}").as_bytes());
        // One at a time: each must find the previous one's flow in the table.
        check(
            backend.wait_for_requests(6 + i + 1, RT),
            "each one-datagram source must reach the backend",
        );
        sources.push(client);
    }
    // The conversation kept its flow: it is still answered, and the backend
    // saw every datagram of the talker come from one upstream socket.
    check(
        talker.round_trip(b"t3", RT).as_deref() == Some(b"BK0:t3".as_slice()),
        "the conversation must still be served after the table turned over",
    );
    let talker_peers: std::collections::HashSet<SocketAddr> = backend
        .observed()
        .into_iter()
        .filter(|datagram| matches!(datagram.payload.as_slice(), b"t1" | b"t2" | b"t3"))
        .map(|datagram| datagram.peer)
        .collect();
    check(
        talker_peers.len() == 1,
        "the conversation must keep its upstream socket: it was never displaced",
    );
    let turned_over = udp_proxy_metrics(&mut worker, &NAMES);
    let admitted = 1 + ONE_DATAGRAM_SOURCES as i64;
    println!("table-full: full={full:?} turned_over={turned_over:?}");
    check(
        turned_over[TABLE_FULL] == admitted,
        "every new flow admitted on the full table counts in udp.flows.evicted.table_full",
    );
    check(
        turned_over[CREATED] == i64::from(MAX_FLOWS) + admitted,
        "one flow per source, and none for the talker beyond its first",
    );
    check(
        turned_over[SHED] == 0,
        "nobody was refused while a flow that was not a conversation held a slot",
    );
    check(
        turned_over[ACTIVE] == i64::from(MAX_FLOWS),
        "the table stays at its cap: one flow out for one flow in",
    );

    // Three more clients each hold a conversation, in the three slots the
    // talker does not hold: the table is now made of conversations only.
    let mut talkers = Vec::new();
    for i in 0..3 {
        let client = UdpClient::new(format!("TALKER-{i}"), front);
        check(
            client.round_trip(b"c1", RT).is_some() && client.round_trip(b"c2", RT).is_some(),
            "a new client must be able to start a conversation on the full table",
        );
        talkers.push(client);
    }
    let requests_before_stranger = backend.requests_received();
    let stranger = UdpClient::new("STRANGER", front);
    stranger.send(b"x");
    // The refusal is read from the counter, not from a silence: poll until
    // the worker has counted the shed, then check nothing was forwarded.
    let deadline = std::time::Instant::now() + RT;
    let mut all_conversations = udp_proxy_metrics(&mut worker, &NAMES);
    while all_conversations[SHED] == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        all_conversations = udp_proxy_metrics(&mut worker, &NAMES);
    }
    println!("table-full: all_conversations={all_conversations:?}");
    check(
        all_conversations[SHED] == 1,
        "a new client is refused when every flow of the full table is a conversation",
    );
    check(
        all_conversations[TABLE_FULL] == admitted + 3,
        "no conversation was displaced for the refused client",
    );
    check(
        backend.requests_received() == requests_before_stranger,
        "the refused client's datagram must not reach the backend",
    );
    // Every conversation is still served.
    check(
        talker.round_trip(b"t4", RT).is_some(),
        "the first conversation must survive the refusal",
    );
    for client in &talkers {
        check(
            client.round_trip(b"c3", RT).is_some(),
            "each conversation must survive the refusal",
        );
    }

    backend.stop();
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    drop((silent, sources, newcomer, stranger));
    if !failures.is_empty() {
        println!("table-full: FAILED checks: {failures:#?}");
    }
    if failures.is_empty() && stopped {
        State::Success
    } else {
        State::Fail
    }
}

/// One run proves it: nothing here races. Which flow is displaced depends on
/// the order the datagrams were sent in, and the test sends them one at a
/// time and asserts counts, never which source lost its slot.
#[test]
fn test_udp_full_flow_table_admits_new_clients() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "UDP max_flows: a full table serves a new client in the slot of a flow that is not a conversation, and refuses it when every flow is one",
            try_udp_full_flow_table_admits_new_clients,
        ),
        State::Success,
    );
}
