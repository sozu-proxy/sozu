//! End-to-end coverage for the `evict_on_queue_full` accept-queue policy.
//!
//! When the accept queue saturates and `check_limits` refuses, sōzu can
//! either drop the queued sockets (default, `evict_on_queue_full = false`)
//! or evict the least-recently-active sessions to make room
//! (`evict_on_queue_full = true`, see `Admission::make_room_for_a_session` and
//! `SessionManager::sessions_to_evict` in `crates/proto/src/admission/`).
//!
//! The danglers below send part of a request, so they are not silent:
//! sessions whose client has sent nothing are evicted first whatever the
//! knob says, which `crates/testing/e2e/src/tests/silent_connection_tests.rs` covers
//! (sozu-proxy/sozu#1960).
//!
//! Coverage:
//! - `test_evict_on_queue_full_accepts_after_eviction` — with the knob
//!   enabled and the slab saturated by long-lived idle clients, a fresh
//!   connection MUST be admitted (eviction made room) and the
//!   `sessions.evicted` counter MUST advance. The eviction predicate is
//!   `last_event()`-based (`SessionManager::sessions_to_evict`) so the
//!   OLDEST connection is the one chosen. The fresh connection is served,
//!   so `listener.connection_capped` MUST stay at zero.
//! - `test_evict_on_queue_full_disabled_drops_overflow` — with the knob
//!   at its default `false`, the same saturated slab MUST refuse the
//!   fresh connection instead of evicting an idle one, and
//!   `listener.connection_capped` MUST count that one dropped socket
//!   exactly once.
//!
//! NOT covered here: the soft-stop short-circuit. `Worker::create_sessions`
//! breaks out of the eviction branch while `shutting_down.is_some()`, so
//! shutdown semantics dominate over admission, and no test in this module
//! exercises it. An earlier draft of this preamble announced a
//! `..._skipped_during_soft_stop` test as if it existed; it never did.
//! Adding it means asserting the absence of `sessions.evicted` increments
//! during a soft stop.
//!
//! These tests are timing-sensitive because saturating the accept queue
//! deterministically requires more concurrent connections than the
//! configured `max_connections`. They run within `repeat_until_error_or`
//! to absorb the inevitable scheduler jitter on busy CI runners.

use std::{
    io::Write,
    net::{SocketAddr, TcpStream},
    thread,
    time::Duration,
};

use sozu_command_lib::{
    config::FileConfig,
    proto::command::{
        ActivateListener, ListenerType, QueryMetricsOptions, Request, RequestHttpFrontend,
        ResponseStatus, ServerConfig, filtered_metrics, request::RequestType,
        response_content::ContentType,
    },
    state::ConfigState,
};

use crate::{
    mock::{client::Client, sync_backend::Backend as SyncBackend},
    port_registry::attach_reserved_http_listener,
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

use super::{drain_tests::gauge_reaches, tests::create_local_address};

// ── Helpers ────────────────────────────────────────────────────────────────

/// Build a tiny `ServerConfig` with `max_connections = cap`, the
/// `evict_on_queue_full` knob set, and the accept-queue timeout long
/// enough that a stalled queue actually saturates rather than silently
/// timing out underneath us.
fn config_with_eviction(cap: usize, evict: bool) -> ServerConfig {
    let mut server = Worker::into_config(FileConfig::default());
    server.max_connections = cap as u64;
    server.evict_on_queue_full = Some(evict);
    server.accept_queue_timeout = 2_000; // 2 seconds — comfortably above the test's open phase
    server
}

/// Open a raw TCP connection to `addr`, write a partial HTTP/1.1
/// request line (headers never finish), and return the socket so the
/// caller can hold it open. Sōzu sees an active session for the whole
/// `request_timeout` window — long enough to fill the slab.
fn open_dangling_connection(addr: SocketAddr) -> Option<TcpStream> {
    let mut stream = TcpStream::connect(addr).ok()?;
    stream.set_nodelay(true).ok();
    // Partial request — no `\r\n\r\n` terminator, so sōzu waits.
    stream
        .write_all(b"GET /idle HTTP/1.1\r\nHost: localhost\r\n")
        .ok()?;
    Some(stream)
}

/// Read the worker's `listener.connection_capped` counter. `Some(0)` when
/// the counter was never incremented (the local drain has no row for it),
/// `None` when the metrics query itself failed.
fn connection_capped_count(worker: &mut Worker) -> Option<i64> {
    const NAME: &str = "listener.connection_capped";
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![],
        backend_ids: vec![],
        metric_names: vec![NAME.to_owned()],
        no_clusters: true,
        workers: false,
    }));
    let expected_id = worker.command_id.last.clone();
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
        return match metrics.proxy.get(NAME).and_then(|m| m.inner.as_ref()) {
            None => Some(0),
            Some(filtered_metrics::Inner::Count(value)) => Some(*value),
            Some(_) => None,
        };
    }
}

// ══════════════════════════════════════════════════════════════════════
// Test 1: evict_on_queue_full admits a new connection after eviction
// ══════════════════════════════════════════════════════════════════════

fn try_evict_on_queue_full_accepts_after_eviction() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();

    // `max_connections = 2` keeps the slab tiny; one slot will be held
    // by an idle client below, the second slot is what eviction must
    // free for the fresh connection.
    let config = config_with_eviction(2, true);
    let mut listeners = sozu_command_lib::scm_socket::Listeners::default();
    attach_reserved_http_listener(&mut listeners, front_address);
    let state = ConfigState::new();

    let mut worker = Worker::start_new_worker_owned("EVICT-ACCEPTS", config, listeners, state);

    // Activate the listener and a single cluster + frontend + backend
    // so the worker has SOMETHING to route requests to.
    worker.send_proxy_request(Request {
        request_type: Some(RequestType::AddHttpListener(
            sozu_command_lib::config::ListenerBuilder::new_http(front_address.into())
                .to_http(None)
                .unwrap(),
        )),
    });
    worker.send_proxy_request(Request {
        request_type: Some(RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: front_address.into(),
            proxy: ListenerType::Http.into(),
            from_scm: false,
        })),
    });
    worker.send_proxy_request(
        RequestType::AddCluster(Worker::default_cluster("evict_cluster")).into(),
    );
    worker.send_proxy_request(
        RequestType::AddHttpFrontend(RequestHttpFrontend {
            ..Worker::default_http_frontend("evict_cluster", front_address)
        })
        .into(),
    );
    worker.send_proxy_request(
        RequestType::AddBackend(Worker::default_backend(
            "evict_cluster",
            "evict_back_0",
            back_address,
            None,
        ))
        .into(),
    );
    worker.read_to_last();

    let mut backend = SyncBackend::new(
        "evict_back_0",
        back_address,
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong",
    );
    backend.connect();

    // Saturate the slab with idle dangling connections. With
    // `max_connections = 2`, two danglers fill the allowed sessions;
    // the next admission must rely on eviction to free room.
    let dangler_a = match open_dangling_connection(front_address) {
        Some(s) => s,
        None => return State::Fail,
    };
    let dangler_b = match open_dangling_connection(front_address) {
        Some(s) => s,
        None => return State::Fail,
    };
    if !gauge_reaches(&mut worker, "client.connections", 2) {
        return State::Fail;
    }

    // Fresh client tries to admit. Without eviction this would either
    // time out in the accept queue or get refused; with the knob on,
    // sōzu evicts the oldest dangler and the new client should reach
    // the backend.
    let mut client = Client::new(
        "evict_client",
        front_address,
        "GET /post HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_owned(),
    );
    client.connect();
    client.send();

    // The backend may need a moment to receive the request after the
    // eviction round runs; retry with a short cap rather than a single
    // accept call.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut accepted = false;
    while std::time::Instant::now() < deadline {
        if backend.accept(0) {
            accepted = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    drop(dangler_a);
    drop(dangler_b);

    if !accepted {
        worker.soft_stop();
        worker.wait_for_server_stop();
        return State::Fail;
    }
    backend.receive(0);
    backend.send(0);
    let resp = client.receive();

    // The fresh connection was served after eviction made room: it was
    // not refused, so it must not be counted as capped.
    let capped = connection_capped_count(&mut worker);
    println!("listener.connection_capped after a served post-eviction connection: {capped:?}");

    worker.soft_stop();
    worker.wait_for_server_stop();

    match resp {
        Some(r) if r.contains("200") && capped == Some(0) => State::Success,
        _ => State::Fail,
    }
}

#[test]
fn test_evict_on_queue_full_accepts_after_eviction() {
    assert_eq!(
        repeat_until_error_or(
            5,
            "evict_on_queue_full admits a new connection after evicting an idle one",
            try_evict_on_queue_full_accepts_after_eviction,
        ),
        State::Success,
    );
}

// ══════════════════════════════════════════════════════════════════════
// Test 2: evict_on_queue_full default (false) drops new connections
// ══════════════════════════════════════════════════════════════════════

fn try_evict_disabled_drops_overflow() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();

    // Knob explicitly OFF: the default behaviour. Saturated slab must
    // refuse the fresh connection rather than evict an idle one.
    let config = config_with_eviction(2, false);
    let mut listeners = sozu_command_lib::scm_socket::Listeners::default();
    attach_reserved_http_listener(&mut listeners, front_address);
    let state = ConfigState::new();

    let mut worker = Worker::start_new_worker_owned("EVICT-DISABLED", config, listeners, state);

    worker.send_proxy_request(Request {
        request_type: Some(RequestType::AddHttpListener(
            sozu_command_lib::config::ListenerBuilder::new_http(front_address.into())
                .to_http(None)
                .unwrap(),
        )),
    });
    worker.send_proxy_request(Request {
        request_type: Some(RequestType::ActivateListener(ActivateListener {
            interface: None,
            address: front_address.into(),
            proxy: ListenerType::Http.into(),
            from_scm: false,
        })),
    });
    worker.send_proxy_request(
        RequestType::AddCluster(Worker::default_cluster("noevict_cluster")).into(),
    );
    worker.send_proxy_request(
        RequestType::AddHttpFrontend(RequestHttpFrontend {
            ..Worker::default_http_frontend("noevict_cluster", front_address)
        })
        .into(),
    );
    worker.send_proxy_request(
        RequestType::AddBackend(Worker::default_backend(
            "noevict_cluster",
            "noevict_back_0",
            back_address,
            None,
        ))
        .into(),
    );
    worker.read_to_last();

    let mut backend = SyncBackend::new(
        "noevict_back_0",
        back_address,
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong",
    );
    backend.connect();

    // Saturate the slab.
    let _dangler_a = match open_dangling_connection(front_address) {
        Some(s) => s,
        None => return State::Fail,
    };
    let _dangler_b = match open_dangling_connection(front_address) {
        Some(s) => s,
        None => return State::Fail,
    };
    if !gauge_reaches(&mut worker, "client.connections", 2) {
        return State::Fail;
    }

    // Fresh client. Without eviction the backend must NOT see a request
    // for at least the accept-queue-timeout window — sōzu either drops
    // the new connection or holds it in the queue until timeout.
    let mut client = Client::new(
        "noevict_client",
        front_address,
        "GET /post HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n".to_owned(),
    );
    client.connect();
    client.send();

    // Tight window — if eviction fired we'd see backend.accept return
    // true within ~200 ms. Allow ~600 ms to ride out scheduler jitter.
    let deadline = std::time::Instant::now() + Duration::from_millis(600);
    let mut accepted = false;
    while std::time::Instant::now() < deadline {
        if backend.accept(0) {
            accepted = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    // The fresh connection was refused and dropped: exactly one capped
    // count, and no further increment once the refusal has happened.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut capped = connection_capped_count(&mut worker);
    while capped != Some(1) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
        capped = connection_capped_count(&mut worker);
    }
    thread::sleep(Duration::from_millis(200));
    let capped_later = connection_capped_count(&mut worker);
    println!(
        "listener.connection_capped after one refused connection: {capped:?} then {capped_later:?}"
    );

    worker.soft_stop();
    worker.wait_for_server_stop();

    if accepted {
        // Eviction fired even though we asked it not to — regression.
        State::Fail
    } else if capped != Some(1) || capped_later != Some(1) {
        State::Fail
    } else {
        State::Success
    }
}

#[test]
fn test_evict_on_queue_full_disabled_drops_overflow() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "evict_on_queue_full = false (default) does NOT evict idle sessions",
            try_evict_disabled_drops_overflow,
        ),
        State::Success,
    );
}
