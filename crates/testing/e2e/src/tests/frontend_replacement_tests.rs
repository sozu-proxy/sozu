//! End-to-end coverage for the orders that replace an HTTP or HTTPS frontend in place
//! (`ReplaceHttpFrontend` and `ReplaceHttpsFrontend`, sozu-proxy/sozu#2181).
//!
//! Without them a frontend changes by a removal and an add, two orders, and a request that
//! comes between the two is answered by the next rule that matches, an open one included.
//!
//! A worker applies one order between two passes of its event loop, so nothing here can
//! observe the middle of a replacement. What the router and the proxies do inside it is
//! covered by the unit tests of `crates/proto/src/router/mod.rs`, `crates/proto/src/http.rs` and
//! `crates/proto/src/https.rs`. These tests hold what a client sees after each answer of the
//! worker, which is also the only thing they wait for.
//!
//! ## Test list
//! 1. [`test_an_http_replacement_never_opens_a_protected_path`]
//! 2. [`test_an_https_replacement_never_opens_a_protected_path`]
//! 3. [`test_an_http_replacement_applies_to_an_open_connection`]
//! 4. [`test_an_https_replacement_applies_to_an_open_connection`]
//! 5. [`test_a_replacement_applies_to_the_next_stream_of_an_http2_connection`]
//! 6. [`test_an_http_replacement_lets_a_response_end`]
//! 7. [`test_an_https_replacement_lets_a_response_end`]
//! 8. [`test_an_http_replacement_is_replayed_in_its_place`]
//! 9. [`test_an_https_replacement_is_replayed_in_its_place`]
//! 10. [`test_an_http_replacement_applies_a_303_and_a_307`]
//! 11. [`test_an_https_replacement_applies_a_303_and_a_307`]

use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use http_body_util::BodyExt;
use hyper_util::client::legacy::connect::HttpInfo;
use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        Cluster, ListenerType, PathRule, RedirectPolicy, ReplaceHttpFrontend, RequestHttpFrontend,
        ResponseStatus, RulePosition, request::RequestType,
    },
};

use super::{
    listener_update_tests::raw_h1_tls_connection,
    state_replay_rule_order_tests::{
        CLUSTER, authorization, front, http_worker_with, https_listener, https_worker_with,
        protected_cluster, remove_and_add_back,
    },
    tests::create_local_address,
};
use crate::{
    http_utils::http_ok_response,
    mock::{
        EVENT_BUDGET, aggregator::SimpleAggregator, async_backend::BackendHandle as AsyncBackend,
        https_client::build_h2_client, retry_interrupted, sync_backend::Backend as SyncBackend,
    },
    sozu::worker::Worker,
    tests::{State, repeat_until_error_or},
};

/// The cluster that a replacement moves a route to, beside [`CLUSTER`].
pub(super) const NEW_CLUSTER: &str = "frontend_replacement_new_cluster";

/// The bodies of the backends of [`CLUSTER`] and [`NEW_CLUSTER`].
pub(super) const OLD_BODY: &str = "from-the-old-backend";
pub(super) const NEW_BODY: &str = "from-the-new-backend";
/// The end of the answers that Sōzu writes itself.
const DEFAULT_ANSWER_END: &str = "</html>";

pub(super) const DEADLINE: Duration = Duration::from_secs(5);

/// An active listener of `proxy` with `frontends`, and the two clusters. The rules are on
/// `localhost`, the name of the certificate.
pub(super) fn start_worker(
    proxy: ListenerType,
    front_address: SocketAddr,
    old_backend: SocketAddr,
    new_backend: SocketAddr,
    frontends: &[RequestHttpFrontend],
) -> Worker {
    let with = match proxy {
        ListenerType::Https => https_worker_with,
        _ => http_worker_with,
    };
    let mut worker = with("REPLACEMENT", front_address, old_backend, frontends);
    worker.send_proxy_request_type(RequestType::AddCluster(Cluster {
        cluster_id: NEW_CLUSTER.to_owned(),
        ..protected_cluster()
    }));
    worker.send_proxy_request_type(RequestType::AddBackend(Worker::default_backend(
        NEW_CLUSTER,
        format!("{NEW_CLUSTER}-0"),
        new_backend,
        None,
    )));
    worker.read_to_last();
    worker
}

pub(super) fn start_backend(address: SocketAddr, body: &str) -> AsyncBackend<SimpleAggregator> {
    AsyncBackend::spawn_detached_backend(
        body,
        address,
        SimpleAggregator::default(),
        AsyncBackend::http_handler(body),
    )
}

/// A frontend of [`CLUSTER`] in `PRE`, where the first rule that matches answers.
pub(super) fn pre(front_address: SocketAddr, path: &str, protected: bool) -> RequestHttpFrontend {
    front(
        front_address,
        "localhost",
        PathRule::prefix(path),
        RulePosition::Pre,
        protected,
    )
}

/// The order that puts `frontend` in place of the one of `current` that has its route key.
fn replacement(proxy: ListenerType, frontend: RequestHttpFrontend, current: &str) -> RequestType {
    let replace = ReplaceHttpFrontend {
        frontend,
        current_cluster_id: Some(current.to_owned()),
    };
    match proxy {
        ListenerType::Https => RequestType::ReplaceHttpsFrontend(replace),
        _ => RequestType::ReplaceHttpFrontend(replace),
    }
}

/// Send `order` and wait for the answer of the worker, which the events that it publishes
/// can precede: a removed backend whose last connection closes is one. `true` when it is `Ok`.
pub(super) fn accepted(worker: &mut Worker, order: RequestType) -> bool {
    worker.send_proxy_request_type(order);
    std::iter::from_fn(|| worker.read_proxy_response())
        .find(|response| response.status != ResponseStatus::Processing as i32)
        .is_some_and(|response| response.status == ResponseStatus::Ok as i32)
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// One HTTP/1.1 connection, over TLS on an HTTPS listener. It never connects again.
pub(super) struct Connection(Box<dyn Stream>);

impl Connection {
    pub(super) fn open(proxy: ListenerType, front_address: SocketAddr) -> Self {
        if proxy == ListenerType::Https {
            return Self(Box::new(raw_h1_tls_connection(front_address)));
        }
        let stream = TcpStream::connect(front_address).expect("could not connect");
        stream
            .set_read_timeout(Some(EVENT_BUDGET))
            .expect("could not set read timeout");
        Self(Box::new(stream))
    }

    fn send(&mut self, path: &str, credentials: bool) {
        let authorization = if credentials {
            format!("Authorization: {}\r\n", authorization())
        } else {
            String::new()
        };
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{authorization}\r\n");
        // A connection that Sōzu closed shows in the answer, which is then empty.
        if let Err(error) = self.0.write_all(request.as_bytes()) {
            println!("REPLACEMENT: could not send GET {path}: {error}");
        }
    }

    /// What arrives up to one of `ends`, the end of the connection or [`DEADLINE`].
    fn read_until(&mut self, ends: &[&str]) -> String {
        let started = Instant::now();
        let mut received = Vec::new();
        let mut buffer = [0; 4096];
        while started.elapsed() < DEADLINE
            && !ends.iter().any(|end| received.ends_with(end.as_bytes()))
        {
            match retry_interrupted(|| self.0.read(&mut buffer)) {
                Ok(0) => break,
                Ok(read) => received.extend_from_slice(&buffer[..read]),
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => break,
            }
        }
        let received = String::from_utf8(received).expect("a readable answer");
        println!("REPLACEMENT: received {received:?}");
        received
    }

    /// The whole answer to one request.
    pub(super) fn get(&mut self, path: &str, credentials: bool) -> String {
        self.send(path, credentials);
        self.read_until(&[OLD_BODY, NEW_BODY, DEFAULT_ANSWER_END])
    }
}

fn is_refused(answer: &str) -> bool {
    answer.starts_with("HTTP/1.1 401 ")
}

fn is_served_by(answer: &str, body: &str) -> bool {
    answer.starts_with("HTTP/1.1 200 ") && answer.ends_with(body)
}

/// Stop everything. `true` when the worker left.
pub(super) fn stop<const N: usize>(
    mut worker: Worker,
    backends: [&mut AsyncBackend<SimpleAggregator>; N],
) -> bool {
    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    for backend in backends {
        backend.stop_and_get_aggregator();
    }
    stopped
}

pub(super) fn verdict(success: bool) -> State {
    if success { State::Success } else { State::Fail }
}

/// A protected `/admin`, above an open `/` in `PRE`, is replaced three times: moved to the
/// other cluster, given a priority, moved back. `/admin` without credentials is asked for
/// after each answer of the worker and must be refused each time.
///
/// To SEE THIS RED: send the removal and the add in place of each replacement, the removal
/// naming the cluster that holds the route. `/admin` is served by the open rule between the
/// two. Or make `replace_rule` (`crates/proto/src/router/mod.rs`) put the rule last whatever
/// its priority: the first replacement puts it behind the open one.
fn try_a_replacement_never_opens_a_protected_path(proxy: ListenerType) -> State {
    let front_address = create_local_address();
    let (old_address, new_address) = (create_local_address(), create_local_address());
    let admin = pre(front_address, "/admin", true);
    let mut worker = start_worker(
        proxy,
        front_address,
        old_address,
        new_address,
        &[admin.to_owned(), pre(front_address, "/", false)],
    );
    let mut old = start_backend(old_address, OLD_BODY);
    let mut new = start_backend(new_address, NEW_BODY);
    let get = |path, credentials| Connection::open(proxy, front_address).get(path, credentials);

    // Premise: the open rule answers beside the protected one.
    let mut success = is_refused(&get("/admin", false)) && is_served_by(&get("/", false), OLD_BODY);

    let moved = RequestHttpFrontend {
        cluster_id: Some(NEW_CLUSTER.to_owned()),
        ..admin.to_owned()
    };
    let raised = RequestHttpFrontend {
        priority: Some(10),
        ..moved.to_owned()
    };
    let moved_back = RequestHttpFrontend {
        priority: Some(10),
        ..admin
    };
    for (step, frontend, current, body) in [
        ("moved", moved, CLUSTER, NEW_BODY),
        ("raised", raised, NEW_CLUSTER, NEW_BODY),
        ("moved back", moved_back, NEW_CLUSTER, OLD_BODY),
    ] {
        let ok = accepted(&mut worker, replacement(proxy, frontend, current));
        let refused = is_refused(&get("/admin", false));
        let served = is_served_by(&get("/admin", true), body);
        println!(
            "REPLACEMENT {proxy:?} {step}: accepted={ok} /admin refused={refused}, with credentials from {body}={served}"
        );
        success &= ok && refused && served;
    }

    verdict(stop(worker, [&mut old, &mut new]) && success)
}

#[test]
fn test_an_http_replacement_never_opens_a_protected_path() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: a protected HTTP path stays protected after each order",
            || try_a_replacement_never_opens_a_protected_path(ListenerType::Http),
        ),
        State::Success,
    );
}

#[test]
fn test_an_https_replacement_never_opens_a_protected_path() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: a protected HTTPS path stays protected after each order",
            || try_a_replacement_never_opens_a_protected_path(ListenerType::Https),
        ),
        State::Success,
    );
}

/// `required_auth` applies to the next request of a connection that was served without
/// credentials.
///
/// To SEE THIS RED: in `HttpProxy::replace_http_frontend` (`crates/proto/src/http.rs`) and
/// `HttpsProxy::replace_https_frontend` (`crates/proto/src/https.rs`), drop the call of
/// `Router::commit_replacement`. The second request is served.
fn try_a_replacement_applies_to_an_open_connection(proxy: ListenerType) -> State {
    let front_address = create_local_address();
    let (old_address, new_address) = (create_local_address(), create_local_address());
    let mut worker = start_worker(
        proxy,
        front_address,
        old_address,
        new_address,
        &[pre(front_address, "/", false)],
    );
    let mut backend = start_backend(old_address, OLD_BODY);

    let mut connection = Connection::open(proxy, front_address);
    let before = is_served_by(&connection.get("/", false), OLD_BODY);
    let protected = pre(front_address, "/", true);
    let ok = accepted(&mut worker, replacement(proxy, protected, CLUSTER));
    let after = is_refused(&connection.get("/", false));

    let stopped = stop(worker, [&mut backend]);
    println!(
        "REPLACEMENT {proxy:?}: served before={before} accepted={ok} refused after={after} stopped={stopped}"
    );
    verdict(before && ok && after && stopped)
}

#[test]
fn test_an_http_replacement_applies_to_an_open_connection() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: the next request of an open HTTP connection gets the new frontend",
            || try_a_replacement_applies_to_an_open_connection(ListenerType::Http),
        ),
        State::Success,
    );
}

#[test]
fn test_an_https_replacement_applies_to_an_open_connection() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: the next request of an open HTTPS connection gets the new frontend",
            || try_a_replacement_applies_to_an_open_connection(ListenerType::Https),
        ),
        State::Success,
    );
}

/// As [`try_a_replacement_applies_to_an_open_connection`], for two streams of one HTTP/2
/// connection, which the local address of the client identifies.
///
/// To SEE THIS RED: the change of `HttpsProxy::replace_https_frontend` given there.
fn try_a_replacement_applies_to_the_next_stream() -> State {
    let front_address = create_local_address();
    let (old_address, new_address) = (create_local_address(), create_local_address());
    let mut worker = start_worker(
        ListenerType::Https,
        front_address,
        old_address,
        new_address,
        &[pre(front_address, "/", false)],
    );
    let mut backend = start_backend(old_address, OLD_BODY);

    // One runtime for both requests: it keeps the connection of the client open.
    let runtime = tokio::runtime::Runtime::new().expect("could not create a runtime");
    let client = build_h2_client();
    let get = || {
        let request = hyper::Request::get(format!("https://localhost:{}/", front_address.port()))
            .body(String::new())
            .expect("the request must build");
        let exchange = async {
            let response = client.request(request).await.ok()?;
            let connection = response.extensions().get::<HttpInfo>()?.local_addr();
            let status = response.status().as_u16();
            response.into_body().collect().await.ok()?;
            Some((status, connection))
        };
        runtime
            .block_on(async { tokio::time::timeout(DEADLINE, exchange).await })
            .ok()
            .flatten()
    };

    let before = get();
    let protected = pre(front_address, "/", true);
    let ok = accepted(
        &mut worker,
        replacement(ListenerType::Https, protected, CLUSTER),
    );
    let after = get();
    drop(client);
    drop(runtime);

    let stopped = stop(worker, [&mut backend]);
    println!(
        "REPLACEMENT HTTP/2: before={before:?} accepted={ok} after={after:?} stopped={stopped}"
    );
    let on_one_connection = matches!(
        (before, after),
        (Some((200, first)), Some((401, second))) if first == second
    );
    verdict(on_one_connection && ok && stopped)
}

#[test]
fn test_a_replacement_applies_to_the_next_stream_of_an_http2_connection() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: the next stream of an open HTTP/2 connection gets the new frontend",
            try_a_replacement_applies_to_the_next_stream,
        ),
        State::Success,
    );
}

/// The route moves to another cluster while the old backend is in the middle of a response.
/// The response ends as that backend wrote it, and the next request of the connection goes
/// to the new one.
///
/// To SEE THIS RED: in `Worker::notify_proxys_inner` (`crates/proto/src/server.rs`), give the
/// tokens of the sessions of `current_cluster_id` to
/// `Worker::shut_down_sessions_by_frontend_tokens`. The second half of the response never
/// comes. With `Worker::close_sessions`, which lets the response end, the next request of
/// the connection is not answered.
fn try_a_replacement_lets_a_response_end(proxy: ListenerType) -> State {
    let front_address = create_local_address();
    let (old_address, new_address) = (create_local_address(), create_local_address());
    let open = pre(front_address, "/", false);
    let mut worker = start_worker(
        proxy,
        front_address,
        old_address,
        new_address,
        std::slice::from_ref(&open),
    );
    let whole = http_ok_response(OLD_BODY);
    let (first_half, second_half) = whole.split_at(whole.len() - OLD_BODY.len() / 2);
    let mut old = SyncBackend::new("OLD", old_address, first_half);
    old.connect();
    let mut new = start_backend(new_address, NEW_BODY);

    let mut connection = Connection::open(proxy, front_address);
    connection.send("/", false);
    let asked = old.accept(0) && old.receive(0).is_some();
    old.send(0);
    let sent_of_the_body = &OLD_BODY[..OLD_BODY.len() - OLD_BODY.len() / 2];
    let started = connection.read_until(&[sent_of_the_body]);
    let streaming = started.starts_with("HTTP/1.1 200 ") && started.ends_with(sent_of_the_body);

    let moved = RequestHttpFrontend {
        cluster_id: Some(NEW_CLUSTER.to_owned()),
        ..open
    };
    let ok = accepted(&mut worker, replacement(proxy, moved, CLUSTER));

    old.set_response(second_half);
    old.send(0);
    let ended = connection.read_until(&[second_half]) == second_half;
    let moved = is_served_by(&connection.get("/", false), NEW_BODY);

    let stopped = stop(worker, [&mut new]);
    println!(
        "REPLACEMENT {proxy:?}: asked={asked} streaming={streaming} accepted={ok} ended={ended} next request moved={moved} stopped={stopped}"
    );
    verdict(asked && streaming && ok && ended && moved && stopped)
}

#[test]
fn test_an_http_replacement_lets_a_response_end() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: an HTTP response in progress ends from the old backend",
            || try_a_replacement_lets_a_response_end(ListenerType::Http),
        ),
        State::Success,
    );
}

#[test]
fn test_an_https_replacement_lets_a_response_end() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: an HTTPS response in progress ends from the old backend",
            || try_a_replacement_lets_a_response_end(ListenerType::Https),
        ),
        State::Success,
    );
}

/// Two replacements whose place in `PRE` decides an answer. The running worker, the same one
/// with its listener removed and added back, and a worker built from the state must refuse
/// both paths without credentials.
///
/// - `/kept/admin` becomes protected with the priority it had, before the open `/kept`: it
///   keeps its place.
/// - The open `/lowered`, first and of priority 5, goes down to the priority of the
///   protected `/lowered/admin`: it goes last.
///
/// To SEE THIS RED: in `ConfigState::replace_frontend_in` (`crates/command/src/state.rs`),
/// record a new order whether the priority changes or not: `/kept/admin` is open once the
/// listener is back, and on the new worker. Never record one: `/lowered/admin` is.
fn try_a_replacement_is_replayed_in_its_place(proxy: ListenerType) -> State {
    let front_address = create_local_address();
    let (old_address, new_address) = (create_local_address(), create_local_address());
    let lowered = pre(front_address, "/lowered", false);
    let mut worker = start_worker(
        proxy,
        front_address,
        old_address,
        new_address,
        &[
            pre(front_address, "/kept/admin", false),
            pre(front_address, "/kept", false),
            RequestHttpFrontend {
                priority: Some(5),
                ..lowered.to_owned()
            },
            pre(front_address, "/lowered/admin", true),
        ],
    );
    let mut backend = start_backend(old_address, OLD_BODY);
    let refused = |phase: &str| {
        let refused = ["/kept/admin", "/lowered/admin"]
            .map(|path| is_refused(&Connection::open(proxy, front_address).get(path, false)));
        println!("REPLACEMENT {proxy:?} {phase}: [kept, lowered] refused={refused:?}");
        refused
    };

    let before = refused("before") == [false, false];
    let kept = pre(front_address, "/kept/admin", true);
    let ok = accepted(&mut worker, replacement(proxy, kept, CLUSTER))
        && accepted(&mut worker, replacement(proxy, lowered, CLUSTER));
    let live = refused("live") == [true, true];

    let listener = match proxy {
        ListenerType::Https => https_listener(front_address),
        _ => RequestType::AddHttpListener(
            ListenerBuilder::new_http(front_address.into())
                .to_http(None)
                .expect("could not build the http listener config"),
        ),
    };
    let added_back = remove_and_add_back(&mut worker, front_address, proxy, listener)
        && refused("listener added back") == [true, true];
    let upgraded = worker.upgrade("REPLACEMENT-UPGRADED");
    let after_upgrade = refused("upgraded") == [true, true];

    let stopped = worker.wait_for_server_stop() && stop(upgraded, [&mut backend]);
    println!(
        "REPLACEMENT {proxy:?}: before={before} accepted={ok} live={live} added_back={added_back} after_upgrade={after_upgrade} stopped={stopped}"
    );
    verdict(before && ok && live && added_back && after_upgrade && stopped)
}

#[test]
fn test_an_http_replacement_is_replayed_in_its_place() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: an HTTP listener added back and a new worker route like the running one",
            || try_a_replacement_is_replayed_in_its_place(ListenerType::Http),
        ),
        State::Success,
    );
}

#[test]
fn test_an_https_replacement_is_replayed_in_its_place() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: an HTTPS listener added back and a new worker route like the running one",
            || try_a_replacement_is_replayed_in_its_place(ListenerType::Https),
        ),
        State::Success,
    );
}

/// A frontend that forwards becomes a `SEE_OTHER` one, then a `TEMPORARY_REDIRECT` one. After
/// each answer of the worker, a request gets the 303 or the 307 with a `Location`, and none
/// reaches the backend (sozu-proxy/sozu#2010).
///
/// To SEE THIS RED: in `Router::route_from_request`
/// (`crates/proto/src/protocol/mux/router.rs`), give the `redirect_status` `None` to the two
/// policies, or the status of one to the other. Or drop the call of `Router::commit_replacement` in
/// `HttpProxy::replace_http_frontend` (`crates/proto/src/http.rs`) and
/// `HttpsProxy::replace_https_frontend` (`crates/proto/src/https.rs`).
fn try_a_replacement_applies_a_303_and_a_307(proxy: ListenerType) -> State {
    let front_address = create_local_address();
    let (old_address, new_address) = (create_local_address(), create_local_address());
    let open = pre(front_address, "/", false);
    let mut worker = start_worker(
        proxy,
        front_address,
        old_address,
        new_address,
        std::slice::from_ref(&open),
    );
    let mut backend = start_backend(old_address, OLD_BODY);
    let get = || Connection::open(proxy, front_address).get("/next", false);

    // Premise: the request is forwarded.
    let mut success = is_served_by(&get(), OLD_BODY);
    for (redirect, status) in [
        (RedirectPolicy::SeeOther, 303),
        (RedirectPolicy::TemporaryRedirect, 307),
    ] {
        let redirected = RequestHttpFrontend {
            redirect: Some(redirect.into()),
            ..open.to_owned()
        };
        let ok = accepted(&mut worker, replacement(proxy, redirected, CLUSTER));
        let answer = get();
        let is_status = answer.starts_with(&format!("HTTP/1.1 {status} "));
        let has_location = answer
            .lines()
            .any(|line| line.starts_with("Location: http") && line.ends_with("/next"));
        println!(
            "REPLACEMENT {proxy:?} {redirect:?}: accepted={ok} status={is_status} location={has_location}"
        );
        success &= ok && is_status && has_location;
    }

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let forwarded = backend
        .stop_and_get_aggregator()
        .map(|aggregator| aggregator.requests_received);
    println!("REPLACEMENT {proxy:?}: stopped={stopped} forwarded={forwarded:?}");
    verdict(success && stopped && forwarded == Some(1))
}

#[test]
fn test_an_http_replacement_applies_a_303_and_a_307() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: an HTTP frontend that forwarded redirects with 303, then 307",
            || try_a_replacement_applies_a_303_and_a_307(ListenerType::Http),
        ),
        State::Success,
    );
}

#[test]
fn test_an_https_replacement_applies_a_303_and_a_307() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "frontend replacement: an HTTPS frontend that forwarded redirects with 303, then 307",
            || try_a_replacement_applies_a_303_and_a_307(ListenerType::Https),
        ),
        State::Success,
    );
}
