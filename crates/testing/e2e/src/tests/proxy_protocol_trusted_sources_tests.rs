//! End-to-end coverage for `proxy_protocol_trusted_sources`.
//!
//! A PROXY protocol header is not authenticated. A listener with
//! `expect_proxy = true` reads one from whoever connects and reports the
//! client address it carries: in the access log, in `X-Real-IP` and the
//! forwarding headers, in the per-address limits, and to the backend. Any
//! peer that can reach the listener can therefore pick the address it is
//! taken for. The PROXY protocol specification asks the receiver to filter:
//! "The receiver SHOULD ensure proper access filtering so that only trusted
//! proxies are allowed to use this protocol".
//!
//! `proxy_protocol_trusted_sources` is that filter. These tests run a real
//! worker and play two peers from one host: every `127.0.0.0/8` address is
//! local on Linux, so a client bound to `127.0.0.2` is the trusted load
//! balancer and one bound to `127.0.0.1` is anyone else. Both send the SAME
//! header, claiming to be `10.0.0.42`, so what differs is only who sent it.
//!
//! The worker setups mirror `proxy_protocol_local_tests`.
//!
//! ## Test list
//! 1. [`test_expect_proxy_http_listener_serves_only_its_trusted_sources`] —
//!    the unlisted peer is closed before a request is read and counted; the
//!    listed one is served with the address its header carries
//! 2. [`test_trusted_sources_patch_applies_to_the_next_connections`] — the
//!    list set, then cleared, at runtime by `UpdateHttpListener`; a session
//!    already open is left alone
//! 3. [`test_expect_proxy_tcp_listener_serves_only_its_trusted_sources`] —
//!    the same on a TCP listener whose cluster expects the header

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::{FileConfig, ListenerBuilder},
    proto::command::{
        ActivateListener, Cluster, ListenerType, ProxyProtocolConfig, ProxyProtocolTrustedSources,
        QueryMetricsOptions, RequestTcpFrontend, ResponseStatus, UpdateHttpListenerConfig,
        filtered_metrics, request::RequestType, response_content::ContentType,
    },
    scm_socket::Listeners,
    state::ConfigState,
};
use sozu_lib::protocol::proxy_protocol::header::{Command, HeaderV2};

use crate::{
    http_utils::http_ok_response,
    mock::sync_backend::Backend as SyncBackend,
    port_registry::{attach_reserved_http_listener, attach_reserved_tcp_listener},
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

use super::tests::create_local_address;

/// The peer the listeners under test list: the trusted load balancer.
const LISTED: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
/// A peer they do not list: anyone else who can reach the listener.
const UNLISTED: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);
/// The client address both peers claim in their PROXY protocol header.
const CLAIMED: &str = "10.0.0.42:12345";
/// The counter of connections closed for coming from an unlisted peer.
const UNTRUSTED_SOURCE: &str = "proxy_protocol.untrusted_source";

/// How long to wait for something that must happen.
const ARRIVAL: Duration = Duration::from_secs(5);
/// How long to wait for something that must NOT happen: a refused
/// connection reaching the backend.
const ABSENCE: Duration = Duration::from_millis(500);

/// A PROXY v2 header claiming [`CLAIMED`] as the client address.
fn claimed_header(front_address: SocketAddr) -> Vec<u8> {
    let source: SocketAddr = CLAIMED.parse().expect("CLAIMED is a socket address");
    HeaderV2::new(Command::Proxy, source, front_address).into_bytes()
}

/// A blocking client connected to `front_address` from the loopback address
/// `source`. `std` cannot bind a TCP socket before it connects it, so the
/// connection is made with tokio's `TcpSocket` and handed back as a `std`
/// stream.
fn connect_from(source: Ipv4Addr, front_address: SocketAddr) -> Option<TcpStream> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .ok()?;
    let stream = runtime
        .block_on(async {
            let socket = tokio::net::TcpSocket::new_v4()?;
            socket.bind(SocketAddr::from((source, 0)))?;
            socket.connect(front_address).await
        })
        .ok()?;
    let stream = stream.into_std().ok()?;
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(ABSENCE)).ok()?;
    stream.set_write_timeout(Some(ARRIVAL)).ok()?;
    Some(stream)
}

/// Connect from `source`, then write the claimed header and `payload`. The
/// writes may fail on a connection the worker already closed: that is one of
/// the outcomes under test, so the stream is returned either way and the
/// caller reads the verdict from it.
fn connect_and_send(
    source: Ipv4Addr,
    front_address: SocketAddr,
    payload: &[u8],
) -> Option<TcpStream> {
    let mut stream = connect_from(source, front_address)?;
    let _ = stream
        .write_all(&claimed_header(front_address))
        .and_then(|()| stream.write_all(payload));
    Some(stream)
}

/// What the worker did with a connection.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// It answered with these bytes.
    Answered(Vec<u8>),
    /// It closed the connection, or reset it, without a byte.
    Closed,
    /// Neither within [`ARRIVAL`]: the connection is open and silent.
    Silent,
}

/// Read the worker's verdict on `stream`: its first bytes, or its close.
fn verdict(stream: &mut TcpStream) -> Verdict {
    let deadline = Instant::now() + ARRIVAL;
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return Verdict::Closed,
            Ok(n) => return Verdict::Answered(buf[..n].to_vec()),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                return Verdict::Closed;
            }
            Err(_) if Instant::now() >= deadline => return Verdict::Silent,
            Err(_) => continue,
        }
    }
}

/// Poll `backend.accept(client_id)` until it succeeds or `deadline` elapses.
/// Each `accept()` blocks up to `EVENT_BUDGET`, so this waits without spinning.
fn accept_within(backend: &mut SyncBackend, client_id: usize, deadline: Duration) -> bool {
    let started = Instant::now();
    loop {
        if backend.accept(client_id) {
            return true;
        }
        if started.elapsed() >= deadline {
            return false;
        }
    }
}

/// The worker's `proxy_protocol.untrusted_source`, `0` when it was never
/// incremented, `None` when the query failed.
fn untrusted_source_count(worker: &mut Worker) -> Option<i64> {
    worker.send_proxy_request_type(RequestType::QueryMetrics(QueryMetricsOptions {
        list: false,
        cluster_ids: vec![],
        backend_ids: vec![],
        metric_names: vec![UNTRUSTED_SOURCE.to_owned()],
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
        return match metrics
            .proxy
            .get(UNTRUSTED_SOURCE)
            .and_then(|m| m.inner.as_ref())
        {
            Some(filtered_metrics::Inner::Count(value)) => Some(*value),
            None => Some(0),
            Some(_) => None,
        };
    }
}

/// Send `patch` and report whether the worker acknowledged it.
fn patch_trusted_sources(
    worker: &mut Worker,
    front_address: SocketAddr,
    sources: &[Ipv4Addr],
) -> bool {
    worker.send_proxy_request_type(RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
        address: front_address.into(),
        proxy_protocol_trusted_sources: Some(ProxyProtocolTrustedSources {
            sources: sources.iter().map(Ipv4Addr::to_string).collect(),
        }),
        ..Default::default()
    }));
    let expected_id = worker.command_id.last.to_owned();
    loop {
        let Some(response) = worker.read_proxy_response() else {
            return false;
        };
        if response.id == expected_id {
            return response.status == ResponseStatus::Ok as i32;
        }
    }
}

/// A worker with one HTTP listener at `front_address` (`expect_proxy`,
/// `send_x_real_ip`, and `trusted_sources`), one cluster and one backend at
/// `back_address`.
fn http_worker(
    name: &str,
    front_address: SocketAddr,
    back_address: SocketAddr,
    trusted_sources: &[Ipv4Addr],
) -> Worker {
    let (config, mut listeners, state) = Worker::empty_config();
    attach_reserved_http_listener(&mut listeners, front_address);
    let mut worker = Worker::start_new_worker_owned(name, config, listeners, state);

    let http_listener = {
        let mut builder = ListenerBuilder::new_http(front_address.into());
        builder.with_expect_proxy(true);
        builder.with_send_x_real_ip(true);
        builder.with_proxy_protocol_trusted_sources(Some(
            trusted_sources.iter().map(Ipv4Addr::to_string).collect(),
        ));
        builder
            .to_http(None)
            .expect("could not build the http listener config")
    };
    worker.send_proxy_request_type(RequestType::AddHttpListener(http_listener));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Http.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Worker::default_cluster(
        "cluster_0",
    )));
    worker.send_proxy_request_type(RequestType::AddHttpFrontend(Worker::default_http_frontend(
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

const REQUEST: &[u8] = b"GET /api HTTP/1.1\r\nHost: localhost\r\n\r\n";

/// One HTTP exchange attempt from `source`: connect, send the claimed header
/// and a request, serve it from the backend if it gets there. Returns the
/// worker's verdict, the request the backend read (`None` if the connection
/// never reached it), and the client stream, still open when it was served.
fn http_attempt(
    source: Ipv4Addr,
    front_address: SocketAddr,
    backend: &mut SyncBackend,
    client_id: usize,
    expect_served: bool,
) -> Option<(Verdict, Option<String>, TcpStream)> {
    let mut stream = connect_and_send(source, front_address, REQUEST)?;
    let wait = if expect_served { ARRIVAL } else { ABSENCE };
    let backend_saw = if accept_within(backend, client_id, wait) {
        let request = backend.receive(client_id).unwrap_or_default();
        backend.send(client_id);
        Some(request.to_lowercase())
    } else {
        None
    };
    Some((verdict(&mut stream), backend_saw, stream))
}

/// Whether an attempt was refused at accept: closed without a byte, and the
/// backend never saw it.
fn refused(attempt: &(Verdict, Option<String>, TcpStream)) -> bool {
    attempt.0 == Verdict::Closed && attempt.1.is_none()
}

/// Whether an attempt was served with the claimed address: a 200, and the
/// backend read `X-Real-IP: 10.0.0.42`.
fn served_as_claimed(attempt: &(Verdict, Option<String>, TcpStream)) -> bool {
    matches!(&attempt.0, Verdict::Answered(bytes) if bytes.starts_with(b"HTTP/1.1 200"))
        && attempt
            .1
            .as_deref()
            .is_some_and(|request| request.contains("x-real-ip: 10.0.0.42"))
}

// =========================================================================
// Test 1: an HTTP listener that lists its sources serves only them
// =========================================================================

/// To SEE THIS RED: drop the `proxy_sources.admits(&peer)` branch of
/// `ListenSockets::accept` (`crates/proto/src/listen_socket.rs`). The unlisted peer is then
/// served, the backend reads `X-Real-IP: 10.0.0.42` from a connection that
/// `127.0.0.1` opened, and `unlisted_refused` is false.
fn try_expect_proxy_http_listener_serves_only_its_trusted_sources() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("PP-TRUSTED-HTTP", front_address, back_address, &[LISTED]);
    let mut backend = SyncBackend::new("BACKEND_0", back_address, http_ok_response("pong"));
    backend.connect();

    let Some(unlisted) = http_attempt(UNLISTED, front_address, &mut backend, 0, false) else {
        println!("PP-TRUSTED-HTTP: could not open the unlisted connection");
        return State::Fail;
    };
    let unlisted_refused = refused(&unlisted);
    println!(
        "PP-TRUSTED-HTTP: unlisted verdict={:?} reached_backend={}",
        unlisted.0,
        unlisted.1.is_some()
    );

    // The backend slot the refused attempt did not use is still free.
    let Some(listed) = http_attempt(LISTED, front_address, &mut backend, 0, true) else {
        println!("PP-TRUSTED-HTTP: could not open the listed connection");
        return State::Fail;
    };
    let listed_served = served_as_claimed(&listed);
    println!(
        "PP-TRUSTED-HTTP: listed served_as_claimed={listed_served} backend_saw={:?}",
        listed.1
    );

    // A second refusal: the counter follows each one.
    let Some(again) = http_attempt(UNLISTED, front_address, &mut backend, 1, false) else {
        println!("PP-TRUSTED-HTTP: could not open the second unlisted connection");
        return State::Fail;
    };
    let again_refused = refused(&again);
    let counted = untrusted_source_count(&mut worker);
    println!("PP-TRUSTED-HTTP: again_refused={again_refused} counted={counted:?}");

    drop((unlisted, listed, again));
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    if unlisted_refused && listed_served && again_refused && counted == Some(2) && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_expect_proxy_http_listener_serves_only_its_trusted_sources() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "PROXY trusted sources: an HTTP listener closes an unlisted peer at accept and serves the listed one",
            try_expect_proxy_http_listener_serves_only_its_trusted_sources,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 2: the list is set, then cleared, at runtime
//
// The listener starts without a list, which is the behaviour every listener
// had before the key existed: the unlisted peer is served under the address
// it claims. That first exchange is the finding itself, and it is kept as
// the control that the two patches are what changes the outcome.
// =========================================================================

/// To SEE THIS RED: drop the `self.proxy_sources = ...` commit of
/// `HttpListener::update_config` (`crates/proto/src/http.rs`). The worker then
/// acknowledges the patch and goes on serving the unlisted peer, and
/// `refused_once_listed` is false.
fn try_trusted_sources_patch_applies_to_the_next_connections() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();
    let mut worker = http_worker("PP-TRUSTED-PATCH", front_address, back_address, &[]);
    let mut backend = SyncBackend::new("BACKEND_0", back_address, http_ok_response("pong"));
    backend.connect();

    // No list: any peer is believed.
    let Some(mut before) = http_attempt(UNLISTED, front_address, &mut backend, 0, true) else {
        println!("PP-TRUSTED-PATCH: could not open the first connection");
        return State::Fail;
    };
    let believed_without_a_list = served_as_claimed(&before);

    let listed_ok = patch_trusted_sources(&mut worker, front_address, &[LISTED]);

    // The session opened before the patch is left alone: a second request on
    // it is still served.
    let kept_alive = before.2.write_all(REQUEST).is_ok()
        && backend
            .receive(0)
            .is_some_and(|request| request.to_lowercase().contains("x-real-ip: 10.0.0.42"))
        && backend.send(0).is_some()
        && matches!(verdict(&mut before.2), Verdict::Answered(bytes) if bytes.starts_with(b"HTTP/1.1 200"));

    let Some(unlisted) = http_attempt(UNLISTED, front_address, &mut backend, 1, false) else {
        println!("PP-TRUSTED-PATCH: could not open the unlisted connection");
        return State::Fail;
    };
    let refused_once_listed = refused(&unlisted);
    let Some(listed) = http_attempt(LISTED, front_address, &mut backend, 1, true) else {
        println!("PP-TRUSTED-PATCH: could not open the listed connection");
        return State::Fail;
    };
    let listed_served = served_as_claimed(&listed);

    // An empty list is a value: any peer may send the header again.
    let cleared_ok = patch_trusted_sources(&mut worker, front_address, &[]);
    let Some(after) = http_attempt(UNLISTED, front_address, &mut backend, 2, true) else {
        println!("PP-TRUSTED-PATCH: could not open the last connection");
        return State::Fail;
    };
    let believed_once_cleared = served_as_claimed(&after);
    println!(
        "PP-TRUSTED-PATCH: believed_without_a_list={believed_without_a_list} listed_ok={listed_ok} \
         kept_alive={kept_alive} refused_once_listed={refused_once_listed} \
         listed_served={listed_served} cleared_ok={cleared_ok} \
         believed_once_cleared={believed_once_cleared}"
    );

    drop((before, unlisted, listed, after));
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    if believed_without_a_list
        && listed_ok
        && kept_alive
        && refused_once_listed
        && listed_served
        && cleared_ok
        && believed_once_cleared
        && stopped
    {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_trusted_sources_patch_applies_to_the_next_connections() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "PROXY trusted sources: a runtime patch sets and clears the list for the next connections",
            try_trusted_sources_patch_applies_to_the_next_connections,
        ),
        State::Success,
    );
}

// =========================================================================
// Test 3: a TCP listener that lists its sources serves only them
//
// On a TCP listener the header is read by the state the cluster's
// `proxy_protocol` selects (`ExpectHeader` here). The refusal is the
// listener's, at accept, before any of those states exists.
// =========================================================================

/// To SEE THIS RED: drop the `listener.proxy_sources.admits(&peer)` branch
/// of `TcpProxy::accept` (`crates/proto/src/tcp.rs`). The unlisted peer's payload
/// then reaches the backend and `unlisted_refused` is false.
fn try_expect_proxy_tcp_listener_serves_only_its_trusted_sources() -> State {
    let front_address = create_local_address();
    let back_address = create_local_address();

    let config = Worker::into_config(FileConfig::default());
    let mut listeners = Listeners::default();
    attach_reserved_tcp_listener(&mut listeners, front_address);
    let mut worker =
        Worker::start_new_worker_owned("PP-TRUSTED-TCP", config, listeners, ConfigState::new());

    worker.send_proxy_request_type(RequestType::AddTcpListener(
        ListenerBuilder::new_tcp(front_address.into())
            .with_expect_proxy(true)
            .with_proxy_protocol_trusted_sources(Some(vec![LISTED.to_string()]))
            .to_tcp(None)
            .expect("could not build the tcp listener config"),
    ));
    worker.send_proxy_request_type(RequestType::ActivateListener(ActivateListener {
        interface: None,
        address: front_address.into(),
        proxy: ListenerType::Tcp.into(),
        from_scm: false,
    }));
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        cluster_id: "pp_trusted_tcp".to_owned(),
        proxy_protocol: Some(ProxyProtocolConfig::ExpectHeader as i32),
        ..Default::default()
    }));
    worker.send_proxy_request_type(RequestType::AddTcpFrontend(RequestTcpFrontend {
        cluster_id: "pp_trusted_tcp".to_owned(),
        address: front_address.into(),
        ..Default::default()
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        "pp_trusted_tcp",
        "pp_trusted_tcp-0",
        back_address,
        None,
    )));
    worker.read_to_last();

    let mut backend = SyncBackend::new("PP-TRUSTED-BACK", back_address, "PONG\n".to_owned());
    backend.connect();

    let Some(mut unlisted) = connect_and_send(UNLISTED, front_address, b"hello-unlisted") else {
        println!("PP-TRUSTED-TCP: could not open the unlisted connection");
        return State::Fail;
    };
    let unlisted_reached_backend = accept_within(&mut backend, 0, ABSENCE);
    let unlisted_verdict = verdict(&mut unlisted);
    let unlisted_refused = !unlisted_reached_backend && unlisted_verdict == Verdict::Closed;
    println!(
        "PP-TRUSTED-TCP: unlisted verdict={unlisted_verdict:?} reached_backend={unlisted_reached_backend}"
    );

    let Some(mut listed) = connect_and_send(LISTED, front_address, b"hello-listed") else {
        println!("PP-TRUSTED-TCP: could not open the listed connection");
        return State::Fail;
    };
    let listed_reached_backend = accept_within(&mut backend, 0, ARRIVAL);
    let backend_read = backend.receive(0).unwrap_or_default();
    backend.send(0);
    let listed_verdict = verdict(&mut listed);
    let listed_served = listed_reached_backend
        && backend_read == "hello-listed"
        && matches!(&listed_verdict, Verdict::Answered(bytes) if bytes.starts_with(b"PONG"));
    println!("PP-TRUSTED-TCP: listed verdict={listed_verdict:?} backend_read={backend_read:?}");

    let counted = untrusted_source_count(&mut worker);
    println!("PP-TRUSTED-TCP: counted={counted:?}");

    drop((unlisted, listed));
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();

    if unlisted_refused && listed_served && counted == Some(1) && stopped {
        State::Success
    } else {
        State::Fail
    }
}

#[test]
fn test_expect_proxy_tcp_listener_serves_only_its_trusted_sources() {
    assert_eq!(
        repeat_until_error_or(
            3,
            "PROXY trusted sources: a TCP listener closes an unlisted peer at accept and serves the listed one",
            try_expect_proxy_tcp_listener_serves_only_its_trusted_sources,
        ),
        State::Success,
    );
}
