//! End-to-end coverage for the frontends whose requests several clusters share by weight
//! (`RequestHttpFrontend.weighted_clusters`, sozu-proxy/sozu#2009).
//!
//! The draw of a worker is random, and how closely it follows the weights is held by the unit
//! tests of `crates/proto/src/router/weighted.rs`, which choose the numbers. These tests hold
//! what a client can be sure of: a weight of 0 gets no request, and each of two equal weights
//! gets one of [`REQUESTS`] requests, but for one run in 2^63.
//!
//! ## Test list
//! 1. [`test_the_requests_of_an_http_connection_are_shared`]
//! 2. [`test_the_requests_of_an_https_connection_are_shared`]
//! 3. [`test_the_streams_of_an_http2_connection_are_shared`]
//! 4. [`test_the_share_of_an_unavailable_cluster_goes_to_no_other`]

use std::{collections::BTreeSet, net::SocketAddr};

use http_body_util::BodyExt;
use hyper_util::client::legacy::connect::HttpInfo;
use sozu_command_lib::proto::command::{
    ListenerType, ReplaceHttpFrontend, RequestHttpFrontend, WeightedCluster, request::RequestType,
};

use super::{
    frontend_replacement_tests::{
        Connection, DEADLINE, NEW_BODY, NEW_CLUSTER, OLD_BODY, accepted, pre, start_backend,
        start_worker, stop, verdict,
    },
    state_replay_rule_order_tests::CLUSTER,
    tests::{create_local_address, create_unbound_local_address},
};
use crate::{
    mock::https_client::build_h2_client,
    tests::{State, repeat_until_error_or},
};

/// Two equal weights leave one of them out of this many draws once in 2^63.
const REQUESTS: usize = 64;

/// The open frontend `/`, whose requests `targets` share.
fn shared(front_address: SocketAddr, targets: &[WeightedCluster]) -> RequestHttpFrontend {
    RequestHttpFrontend {
        cluster_id: None,
        weighted_clusters: targets.to_owned(),
        ..pre(front_address, "/", false)
    }
}

/// [`CLUSTER`] and [`NEW_CLUSTER`] with these weights.
fn weights(old: u32, new: u32) -> [WeightedCluster; 2] {
    [
        WeightedCluster::new(CLUSTER, old),
        WeightedCluster::new(NEW_CLUSTER, new),
    ]
}

fn add(proxy: ListenerType, frontend: RequestHttpFrontend) -> RequestType {
    match proxy {
        ListenerType::Https => RequestType::add_https_frontend(frontend),
        _ => RequestType::add_http_frontend(frontend),
    }
}

/// The order that gives the frontend `/` to `targets`, whichever clusters have it.
fn share(
    proxy: ListenerType,
    front_address: SocketAddr,
    targets: &[WeightedCluster],
) -> RequestType {
    let replace = ReplaceHttpFrontend {
        frontend: shared(front_address, targets),
        current_cluster_id: None,
    };
    match proxy {
        ListenerType::Https => RequestType::replace_https_frontend(replace),
        _ => RequestType::replace_http_frontend(replace),
    }
}

/// What [`REQUESTS`] calls of `get` are answered: the status, and the body when a backend
/// wrote it. The first one that gets no answer is the last.
fn answers(mut get: impl FnMut() -> String) -> BTreeSet<String> {
    let mut answers = BTreeSet::new();
    for _ in 0..REQUESTS {
        let answer = get();
        let Some(status) = answer.split(' ').nth(1) else {
            answers.insert(format!("no answer: {answer:?}"));
            break;
        };
        let body = [OLD_BODY, NEW_BODY]
            .into_iter()
            .find(|body| answer.ends_with(body))
            .unwrap_or("Sōzu");
        answers.insert(format!("{status} {body}"));
    }
    answers
}

fn is_exactly(step: &str, answers: BTreeSet<String>, expected: &[String]) -> bool {
    println!("WEIGHTED {step}: {answers:?}");
    answers.iter().eq(expected)
}

/// One HTTP/1.1 connection, kept from the first request to the last. Its requests go to both
/// clusters, then to one alone, then to the other, as the weights change. A cluster that
/// shares the frontend, with a weight of 0 too, cannot be removed. One that no longer does
/// can, and a worker that is built from the state routes as the running one, which answers 503
/// to the share of a cluster that is not there.
///
/// To SEE THIS RED: in `Router::route_from_request` (`crates/proto/src/protocol/mux/router.rs`),
/// always draw 0. Or in `ConfigState::remove_cluster` (`crates/command/src/state.rs`), accept
/// the removal of a cluster that shares a frontend: the next request finds no route.
fn try_the_requests_of_a_connection_are_shared(proxy: ListenerType) -> State {
    let front_address = create_local_address();
    let (old_address, new_address) = (create_local_address(), create_local_address());
    let mut worker = start_worker(proxy, front_address, old_address, new_address, &[]);
    let mut old = start_backend(old_address, OLD_BODY);
    let mut new = start_backend(new_address, NEW_BODY);
    let from_old = format!("200 {OLD_BODY}");
    let from_new = format!("200 {NEW_BODY}");
    let from_both = [from_new.to_owned(), from_old.to_owned()];

    let mut success = accepted(
        &mut worker,
        add(proxy, shared(front_address, &weights(1, 1))),
    );
    let mut connection = Connection::open(proxy, front_address);
    for (old_weight, new_weight, expected) in [
        (1, 1, &from_both[..]),
        (3, 0, &from_both[1..]),
        (0, u32::MAX, &from_both[..1]),
    ] {
        let targets = weights(old_weight, new_weight);
        success &= accepted(&mut worker, share(proxy, front_address, &targets));
        success &= is_exactly(
            &format!("{proxy:?} {old_weight}/{new_weight}"),
            answers(|| connection.get("/", false)),
            expected,
        );
    }

    let removal = || RequestType::RemoveCluster(CLUSTER.to_owned());
    let refused = !accepted(&mut worker, removal());
    let alone = &weights(0, 1)[1..];
    success &= accepted(&mut worker, share(proxy, front_address, alone));
    let removed = accepted(&mut worker, removal());
    success &= is_exactly(
        &format!("{proxy:?} without {CLUSTER}"),
        answers(|| connection.get("/", false)),
        &from_both[..1],
    );

    success &= accepted(&mut worker, share(proxy, front_address, &weights(1, 1)));
    drop(connection);
    let upgraded = worker.upgrade("WEIGHTED-UPGRADED");
    success &= is_exactly(
        &format!("{proxy:?} upgraded"),
        answers(|| Connection::open(proxy, front_address).get("/", false)),
        &[from_new, "503 Sōzu".to_owned()],
    );

    let stopped = worker.wait_for_server_stop() && stop(upgraded, [&mut old, &mut new]);
    println!("WEIGHTED {proxy:?}: refused={refused} removed={removed} stopped={stopped}");
    verdict(success && refused && removed && stopped)
}

#[test]
fn test_the_requests_of_an_http_connection_are_shared() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "weighted clusters: each request of an HTTP connection goes to a cluster of its own",
            || try_the_requests_of_a_connection_are_shared(ListenerType::Http),
        ),
        State::Success,
    );
}

#[test]
fn test_the_requests_of_an_https_connection_are_shared() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "weighted clusters: each request of an HTTPS connection goes to a cluster of its own",
            || try_the_requests_of_a_connection_are_shared(ListenerType::Https),
        ),
        State::Success,
    );
}

/// The streams of one HTTP/2 connection, open at the same time, go to both clusters. The local
/// address of the client identifies the connection.
///
/// To SEE THIS RED: in `Router::route_from_request`
/// (`crates/proto/src/protocol/mux/router.rs`), always draw 0.
fn try_the_streams_of_an_http2_connection_are_shared() -> State {
    let front_address = create_local_address();
    let (old_address, new_address) = (create_local_address(), create_local_address());
    let proxy = ListenerType::Https;
    let mut worker = start_worker(proxy, front_address, old_address, new_address, &[]);
    let mut old = start_backend(old_address, OLD_BODY);
    let mut new = start_backend(new_address, NEW_BODY);
    let front = shared(front_address, &weights(1, 1));
    let ok = accepted(&mut worker, add(proxy, front));

    let runtime = tokio::runtime::Runtime::new().expect("could not create a runtime");
    let client = build_h2_client();
    let get = async || {
        let request = hyper::Request::get(format!("https://localhost:{}/", front_address.port()))
            .body(String::new())
            .expect("the request must build");
        let response = client.request(request).await.ok()?;
        let connection = response.extensions().get::<HttpInfo>()?.local_addr();
        let status = response.status().as_u16();
        let body = response.into_body().collect().await.ok()?.to_bytes();
        let body = String::from_utf8_lossy(&body);
        Some((connection, format!("{status} {body}")))
    };
    // The first one opens the connection of the others.
    let streams = runtime.block_on(async {
        let first = tokio::time::timeout(DEADLINE, get()).await.ok()?;
        let rest = (1..REQUESTS).map(|_| get());
        let rest = futures::future::join_all(rest);
        let mut streams = tokio::time::timeout(DEADLINE, rest).await.ok()?;
        streams.push(first);
        streams.into_iter().collect::<Option<Vec<_>>>()
    });
    drop(client);
    drop(runtime);

    let stopped = stop(worker, [&mut old, &mut new]);
    let (connections, answers): (BTreeSet<_>, BTreeSet<_>) =
        streams.unwrap_or_default().into_iter().unzip();
    println!("WEIGHTED HTTP/2: accepted={ok} connections={connections:?} stopped={stopped}");
    let expected = [NEW_BODY, OLD_BODY].map(|body| format!("200 {body}"));
    verdict(is_exactly("HTTP/2", answers, &expected) && connections.len() == 1 && ok && stopped)
}

#[test]
fn test_the_streams_of_an_http2_connection_are_shared() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "weighted clusters: each stream of an HTTP/2 connection goes to a cluster of its own",
            try_the_streams_of_an_http2_connection_are_shared,
        ),
        State::Success,
    );
}

/// Nothing listens on the backend of one of the two clusters. Its share is answered 503, after
/// retries that stay in that cluster: the other backend gets the requests that it answers, and
/// no other.
///
/// To SEE THIS RED: in `Router::plan_connect` (`crates/proto/src/protocol/mux/router.rs`),
/// route a retried request again: it draws the other cluster sooner or later.
fn try_the_share_of_an_unavailable_cluster_goes_to_no_other() -> State {
    let front_address = create_local_address();
    let (old_address, new_address) = (create_local_address(), create_unbound_local_address());
    let proxy = ListenerType::Http;
    let mut worker = start_worker(proxy, front_address, old_address, new_address, &[]);
    let mut old = start_backend(old_address, OLD_BODY);
    let front = shared(front_address, &weights(1, 1));
    let ok = accepted(&mut worker, add(proxy, front));

    let mut served = 0;
    let answers = answers(|| {
        let answer = Connection::open(proxy, front_address).get("/", false);
        served += usize::from(answer.starts_with("HTTP/1.1 200 "));
        answer
    });
    let expected = [format!("200 {OLD_BODY}"), "503 Sōzu".to_owned()];
    let shared = is_exactly("one cluster is down", answers, &expected);

    worker.soft_stop();
    let stopped = worker.wait_for_server_stop();
    let received = old
        .stop_and_get_aggregator()
        .map(|aggregator| aggregator.requests_received);
    println!("WEIGHTED: accepted={ok} served={served} received={received:?} stopped={stopped}");
    verdict(shared && ok && received == Some(served) && stopped)
}

#[test]
fn test_the_share_of_an_unavailable_cluster_goes_to_no_other() {
    assert_eq!(
        repeat_until_error_or(
            1,
            "weighted clusters: a cluster without an available backend keeps its share",
            try_the_share_of_an_unavailable_cluster_goes_to_no_other,
        ),
        State::Success,
    );
}
