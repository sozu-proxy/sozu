//! A cluster that compares its backends by request latency travels on its own verb.
//!
//! `Cluster.load_metric` keeps a number that a worker does not know, and that worker reads it
//! as `CONNECTIONS`, without a word. `RequestType::AddClusterWithRequestLatency` (`Request`
//! field 89) is a verb that such a worker cannot decode, so the order fails there instead.
//! These tests pin that with a copy, written by hand, of the previous schema, so no old binary
//! is needed.

use prost::Message;
use sozu_command_lib::{
    proto::command::{
        Cluster, LoadBalancingAlgorithms, LoadMetric, Request, WorkerRequest, request::RequestType,
    },
    state::ConfigState,
};

/// `LoadMetric` as the previous schema declared it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
enum OldLoadMetric {
    Connections = 0,
    Requests = 1,
    ConnectionTime = 2,
}

/// `Cluster` as the previous schema declared it, cut to what the tests read.
#[derive(Clone, PartialEq, prost::Message)]
struct OldCluster {
    #[prost(string, required, tag = "1")]
    cluster_id: String,
    #[prost(enumeration = "OldLoadMetric", optional, tag = "7")]
    load_metric: Option<i32>,
}

/// `Request` as the previous schema declared it, cut to `add_cluster`: nothing above 84 is
/// known.
#[derive(Clone, PartialEq, prost::Message)]
struct OldRequest {
    #[prost(oneof = "OldRequestType", tags = "13")]
    request_type: Option<OldRequestType>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum OldRequestType {
    #[prost(message, tag = "13")]
    AddCluster(OldCluster),
}

/// The metric by which a worker of the previous schema compares the backends of the cluster
/// that `request` adds, if it decodes one.
fn old_worker_compares(request: &Request) -> Option<OldLoadMetric> {
    let decoded = OldRequest::decode(request.encode_to_vec().as_slice())
        .expect("an unknown field must be skipped, not fail the decode");
    decoded
        .request_type
        .map(|OldRequestType::AddCluster(cluster)| cluster.load_metric())
}

fn cluster(metric: LoadMetric) -> Cluster {
    Cluster {
        cluster_id: "app".to_owned(),
        load_balancing: LoadBalancingAlgorithms::LeastLoaded as i32,
        load_metric: Some(metric as i32),
        ..Default::default()
    }
}

fn state_with(metric: LoadMetric) -> ConfigState {
    let mut state = ConfigState::new();
    state
        .dispatch(&RequestType::add_cluster(cluster(metric)).into())
        .expect("the cluster must be added");
    state
}

/// The orders that add the cluster of `state`: those of a replay, which a hot upgrade gives to
/// a new worker and a saved state holds, and those of a change from `before`.
fn orders_of(before: &ConfigState, state: &ConfigState) -> Vec<Request> {
    let replayed = state.produce_initial_state().requests.into_iter();
    let replayed = replayed.map(|WorkerRequest { content, .. }| content);
    let orders: Vec<_> = replayed.chain(before.diff(state)).collect();
    assert_eq!(orders.len(), 2, "one order replayed and one of the change");
    orders
}

/// Why the metric has a verb: on the historical one, an old worker compares connections.
#[test]
fn an_old_worker_reads_the_metric_it_does_not_know_as_connections() {
    let request = RequestType::AddCluster(cluster(LoadMetric::RequestLatency)).into();
    assert_eq!(
        old_worker_compares(&request),
        Some(OldLoadMetric::Connections)
    );
}

/// A worker of the previous schema never acts on such a cluster, whichever path made the
/// order, for a new cluster and for one that changes its metric.
#[test]
fn an_old_worker_never_acts_on_a_cluster_that_compares_latencies() {
    let state = state_with(LoadMetric::RequestLatency);
    for before in [ConfigState::new(), state_with(LoadMetric::ConnectionTime)] {
        for order in orders_of(&before, &state) {
            assert_eq!(old_worker_compares(&order), None, "{order:?}");
        }
    }
}

/// Every other metric stays on the verb that every version understands, also for a cluster
/// that leaves the new one.
#[test]
fn an_old_worker_still_gets_every_other_metric() {
    for (metric, old) in [
        (LoadMetric::Connections, OldLoadMetric::Connections),
        (LoadMetric::Requests, OldLoadMetric::Requests),
        (LoadMetric::ConnectionTime, OldLoadMetric::ConnectionTime),
    ] {
        for order in orders_of(&state_with(LoadMetric::RequestLatency), &state_with(metric)) {
            assert_eq!(old_worker_compares(&order), Some(old), "{order:?}");
        }
    }
}

/// `into_canonical`, which the main process applies to each order it sends to the workers,
/// moves the cluster that a client sent on the other verb, both ways.
#[test]
fn the_verb_follows_the_metric() {
    for (metric, is_guarded) in [
        (None, false),
        (Some(LoadMetric::Connections), false),
        (Some(LoadMetric::Requests), false),
        (Some(LoadMetric::ConnectionTime), false),
        (Some(LoadMetric::RequestLatency), true),
    ] {
        let mut its = cluster(LoadMetric::Connections);
        its.load_metric = metric.map(|metric| metric as i32);
        for order in [
            RequestType::add_cluster(its.to_owned()),
            RequestType::AddCluster(its.to_owned()).into_canonical(),
            RequestType::AddClusterWithRequestLatency(its.to_owned()).into_canonical(),
        ] {
            let expected = if is_guarded {
                RequestType::AddClusterWithRequestLatency(its.to_owned())
            } else {
                RequestType::AddCluster(its.to_owned())
            };
            assert_eq!(order, expected, "{metric:?}");
        }
    }
}

/// The new verb is field 89 on the wire, and the state it builds is the one that the
/// historical verb builds, which hashes and saves the same.
#[test]
fn the_verb_is_request_field_89_with_the_same_state() {
    let its = cluster(LoadMetric::RequestLatency);
    let guarded: Request = RequestType::AddClusterWithRequestLatency(its.to_owned()).into();
    // key of field 89, wire type 2 (length-delimited): (89 << 3) | 2 = 714
    assert_eq!(guarded.encode_to_vec()[..2], [0xCA, 0x05]);

    let mut by_new_verb = ConfigState::new();
    let mut by_old_verb = ConfigState::new();
    by_new_verb.dispatch(&guarded).unwrap();
    by_old_verb
        .dispatch(&RequestType::AddCluster(its.to_owned()).into())
        .unwrap();
    assert_eq!(by_new_verb.clusters, by_old_verb.clusters);
    assert_eq!(by_new_verb.clusters.get("app"), Some(&its));
    assert_eq!(by_new_verb.hash_state(), by_old_verb.hash_state());
}

/// An order of the new verb is one that changes the configuration, for every proxy: it is
/// recorded, and goes wherever the historical one goes.
#[test]
fn the_verb_goes_where_the_historical_one_goes() {
    let its = cluster(LoadMetric::RequestLatency);
    let guarded = RequestType::AddClusterWithRequestLatency(its.to_owned());
    let historical = RequestType::AddCluster(its);
    assert!(!guarded.is_runtime_only());
    assert_eq!(
        Request::from(guarded).get_destinations(),
        Request::from(historical).get_destinations()
    );
}
