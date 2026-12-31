//! What a flow of datagrams is, and how its backends are probed: `36-udp.toml`, and the lines
//! about UDP of `32-health.toml`.

use std::time::Duration;

use sozu_command_lib::proto::command::{
    ActivateListener, Cluster, DeactivateListener, ListenerType, UdpClusterConfig, UdpHealthConfig,
    UdpHealthMode, request::RequestType,
};
use sozu_differential::{
    Conversation,
    conversation::{
        Step, Who, backend, client, counts, nobody_comes_for, order, probe, tells, udp, wait,
    },
};
use sozu_lib::metrics::names::udp as names;

use crate::{
    A_MOMENT, SECOND,
    backends::{BACK, NOBODY_LEFT, OUT, RECOVERED},
};

/// The largest datagram of the listener that has such a limit.
const LARGEST: usize = 100;

/// `client` says `word`, which `backend` hears.
fn says(client: Who, backend: Who, word: &'static str) -> Vec<Step> {
    vec![client.sends(word), backend.hears(word)]
}

/// The same, and `backend` answers.
fn exchange(client: Who, backend: Who, word: &'static str) -> Vec<Step> {
    let answer = format!("you said {word}");
    [
        says(client, backend, word),
        vec![backend.sends(answer.clone()), client.hears(answer)],
    ]
    .concat()
}

pub fn all() -> Vec<Conversation> {
    let probes = probes().into_iter();
    // The next one comes once its interval is over.
    let probes = probes.map(Conversation::waits_for_a_deadline).collect();
    [flows(), limits(), headers(), losses(), probes].concat()
}

fn flows() -> Vec<Conversation> {
    vec![
        // Two ports of one address.
        udp(
            "datagrams_of_two_clients",
            [
                says(client(0), backend(0), "one"),
                says(client(1), backend(0), "two"),
                vec![backend(0).sends("for two"), client(1).hears("for two")],
                exchange(client(0), backend(0), "three"),
                vec![
                    client(1).hears_nothing_for(A_MOMENT),
                    counts(&[
                        (names::FLOWS_CREATED, 2),
                        (names::DATAGRAMS_IN, 3),
                        (names::DATAGRAMS_OUT, 2),
                    ]),
                ],
            ]
            .concat(),
        ),
        // It lasts two seconds behind its client, and three behind its backend.
        udp(
            "flow_that_ends_when_nothing_happens",
            [
                says(client(0), backend(0), "one"),
                vec![wait(SECOND)],
                exchange(client(0), backend(0), "two"),
                vec![wait(5 * SECOND / 2)],
                says(client(0), backend(0), "three"),
                vec![
                    counts(&[(names::FLOWS_CREATED, 1), (names::ACTIVE_FLOWS, 1)]),
                    wait(5 * SECOND / 2),
                    counts(&[(names::FLOWS_EVICTED, 1), (names::ACTIVE_FLOWS, 0)]),
                ],
                exchange(client(0), backend(0), "four"),
                vec![counts(&[(names::FLOWS_CREATED, 2)])],
            ]
            .concat(),
        )
        .within(2, 3, 10),
        udp(
            "flow_that_ends_at_its_answer",
            [
                exchange(client(0), backend(0), "one"),
                vec![counts(&[(names::FLOWS_EVICTED, 1)])],
                exchange(client(0), backend(0), "two"),
                vec![counts(&[
                    (names::FLOWS_CREATED, 2),
                    (names::FLOWS_EVICTED, 2),
                ])],
            ]
            .concat(),
        )
        .where_the_worker(|order| of_the_cluster(order, |its| its.responses = Some(1))),
        udp(
            "flow_that_ends_at_its_second_request",
            [
                exchange(client(0), backend(0), "one"),
                says(client(0), backend(0), "two"),
                vec![
                    counts(&[(names::FLOWS_EVICTED, 1)]),
                    // Nobody is there any more to hear it.
                    backend(0).sends("too late"),
                    client(0).hears_nothing_for(A_MOMENT),
                ],
                exchange(client(0), backend(0), "three"),
                vec![counts(&[
                    (names::FLOWS_CREATED, 2),
                    (names::ACTIVE_FLOWS, 1),
                ])],
            ]
            .concat(),
        )
        .where_the_worker(|order| of_the_cluster(order, |its| its.requests = Some(2))),
        udp(
            "listener_of_datagrams_that_stops_and_listens_again",
            [
                exchange(client(0), backend(0), "one"),
                vec![
                    order(|front| {
                        RequestType::DeactivateListener(DeactivateListener {
                            address: front,
                            proxy: ListenerType::Udp.into(),
                            ..Default::default()
                        })
                    }),
                    counts(&[(names::ACTIVE_FLOWS, 0)]),
                    client(0).sends("nobody listens"),
                    backend(0).hears_nothing_for(A_MOMENT),
                    order(|front| {
                        RequestType::ActivateListener(ActivateListener {
                            address: front,
                            proxy: ListenerType::Udp.into(),
                            ..Default::default()
                        })
                    }),
                ],
                exchange(client(0), backend(0), "two"),
                vec![counts(&[
                    (names::FLOWS_CREATED, 2),
                    (names::DATAGRAMS_IN, 2),
                ])],
            ]
            .concat(),
        ),
    ]
}

/// Change what the cluster says of its flows.
fn of_the_cluster(order: &mut RequestType, change: fn(&mut UdpClusterConfig)) {
    if let RequestType::AddCluster(cluster) = order {
        cluster.udp.as_mut().map(change);
    }
}

fn has_room_for_one(order: &mut RequestType) {
    if let RequestType::AddUdpListener(listener) = order {
        listener.max_flows = 1;
    }
}

fn limits() -> Vec<Conversation> {
    vec![
        // The first one never got an answer.
        udp(
            "full_table_of_datagrams_that_makes_room",
            [
                says(client(0), backend(0), "one"),
                exchange(client(2), backend(0), "two"),
                vec![counts(&[
                    (names::FLOWS_CREATED, 2),
                    (names::FLOWS_EVICTED_TABLE_FULL, 1),
                    (names::DROPPED_SHED, 0),
                ])],
            ]
            .concat(),
        )
        .where_the_worker(has_room_for_one),
        // The client spoke behind an answer, so its flow stays.
        udp(
            "full_table_of_datagrams_that_keeps_a_conversation",
            [
                exchange(client(0), backend(0), "one"),
                exchange(client(0), backend(0), "two"),
                vec![
                    client(2).sends("no room"),
                    backend(0).hears_nothing_for(A_MOMENT),
                ],
                exchange(client(0), backend(0), "three"),
                vec![counts(&[
                    (names::FLOWS_CREATED, 1),
                    (names::FLOWS_EVICTED_TABLE_FULL, 0),
                    (names::DROPPED_SHED, 1),
                ])],
            ]
            .concat(),
        )
        .where_the_worker(has_room_for_one),
        udp(
            "source_that_has_all_its_flows",
            [
                exchange(client(0), backend(0), "one"),
                vec![
                    client(1).sends("one too many"),
                    backend(0).hears_nothing_for(A_MOMENT),
                ],
                exchange(client(2), backend(0), "two"),
                vec![counts(&[
                    (names::FLOWS_CREATED, 2),
                    (names::FLOWS_SHED_SOURCE_LIMIT, 1),
                ])],
            ]
            .concat(),
        )
        .where_the_worker(|order| {
            if let RequestType::AddCluster(cluster) = order {
                cluster.max_connections_per_ip = Some(1);
            }
        }),
        udp(
            "network_that_has_all_its_flows",
            [
                exchange(client(0), backend(0), "one"),
                vec![
                    client(2).sends("one too many"),
                    backend(0).hears_nothing_for(A_MOMENT),
                ],
                exchange(client(4), backend(0), "two"),
                vec![counts(&[
                    (names::FLOWS_CREATED, 2),
                    (names::FLOWS_SHED_SOURCE_LIMIT, 1),
                ])],
            ]
            .concat(),
        )
        .where_the_worker_has(|config| config.subnet_ipv4_prefix = Some(28))
        .where_the_worker(|order| {
            if let RequestType::AddCluster(cluster) = order {
                cluster.max_connections_per_subnet = Some(1);
            }
        }),
    ]
}

fn headers() -> Vec<Conversation> {
    let presents = |client: Who, word: &'static str| {
        vec![
            client.sends(word),
            backend(0).hears_a_proxy_header(),
            backend(0).hears(word),
        ]
    };
    vec![
        udp(
            "header_before_the_first_datagram",
            [
                presents(client(0), "one"),
                exchange(client(0), backend(0), "two"),
                presents(client(2), "three"),
                says(client(2), backend(0), "four"),
            ]
            .concat(),
        )
        .where_the_worker(|order| {
            of_the_cluster(order, |its| its.send_proxy_protocol = Some(true))
        }),
        udp(
            "header_before_every_datagram",
            [
                presents(client(0), "one"),
                presents(client(2), "two"),
                presents(client(0), "three"),
            ]
            .concat(),
        )
        .where_the_worker(|order| {
            of_the_cluster(order, |its| {
                its.send_proxy_protocol = Some(true);
                its.proxy_protocol_every_datagram = Some(true);
            });
        }),
    ]
}

fn losses() -> Vec<Conversation> {
    vec![
        udp(
            "datagrams_that_the_worker_drops",
            [
                vec![
                    client(0).sends(""),
                    client(0).sends("x".repeat(LARGEST + 1)),
                ],
                says(client(0), backend(0), "one"),
                vec![
                    backend(0).sends("y".repeat(LARGEST + 1)),
                    backend(0).sends("short"),
                    client(0).hears("short"),
                    counts(&[
                        (names::DATAGRAMS_IN, 1),
                        (names::DATAGRAMS_OUT, 1),
                        (names::DROPPED_INVALID, 1),
                        (names::DROPPED_TRUNCATED, 2),
                        (names::DATAGRAMS_DROPPED, 3),
                    ]),
                ],
            ]
            .concat(),
        )
        .where_the_worker(|order| {
            if let RequestType::AddUdpListener(listener) = order {
                listener.max_rx_datagram_size = LARGEST as u32;
            }
        }),
        udp(
            "backend_of_datagrams_that_comes_back",
            [
                exchange(client(0), backend(0), "one"),
                vec![
                    backend(0).ends(),
                    client(0).sends("nobody listens"),
                    counts(&[(names::DATAGRAMS_IN, 2)]),
                    // The refusal comes back.
                    wait(A_MOMENT),
                    backend(0).connects(),
                ],
                exchange(client(0), backend(0), "two"),
                vec![counts(&[
                    (names::FLOWS_CREATED, 1),
                    (names::DATAGRAMS_IN, 3),
                ])],
            ]
            .concat(),
        ),
    ]
}

/// One probe is enough to know, and there are two seconds between two of them.
fn check(mode: UdpHealthMode) -> UdpHealthConfig {
    UdpHealthConfig {
        mode: Some(mode.into()),
        rise: Some(1),
        fall: Some(1),
        udp_probe_payload: Some(b"are you there".to_vec()),
        probe_interval_seconds: Some(2),
        probe_timeout_seconds: Some(1),
        ..Default::default()
    }
}

/// The cluster serves nobody once its backend is out.
fn is_checked(health: UdpHealthConfig) -> RequestType {
    RequestType::AddCluster(Cluster {
        cluster_id: "datagrams".to_owned(),
        fail_open: Some(false),
        udp: Some(UdpClusterConfig {
            health: Some(health),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// The word of `client` goes nowhere, and it is the `number`th one.
fn is_not_served(client: Who, number: i64) -> Vec<Step> {
    vec![
        client.sends("anybody"),
        counts(&[(names::DROPPED_NO_BACKEND, number)]),
    ]
}

fn probes() -> Vec<Conversation> {
    let is_probed = || backend(0).hears("are you there");
    vec![
        udp(
            "probe_by_a_datagram",
            [
                vec![
                    order(|_| is_checked(check(UdpHealthMode::UdpProbe))),
                    is_probed(),
                    // Any answer will do.
                    backend(0).sends("no"),
                ],
                exchange(client(0), backend(0), "one"),
                // This one gets none.
                vec![is_probed(), tells(&[OUT, NOBODY_LEFT])],
                is_not_served(client(2), 1),
                vec![
                    is_probed(),
                    backend(0).sends("yes"),
                    tells(&[BACK, RECOVERED]),
                ],
                exchange(client(2), backend(0), "two"),
                vec![
                    counts(&[(names::BACKEND_HEALTH, 2)]),
                    nobody_comes_for(A_MOMENT),
                ],
            ]
            .concat(),
        ),
        // The backend hears no datagram that a client did not send.
        udp(
            "probe_over_tcp_beside_datagrams",
            [
                vec![
                    order(|_| is_checked(check(UdpHealthMode::TcpProbe))),
                    probe(0).hears_a_close(),
                ],
                exchange(client(0), backend(0), "one"),
                vec![
                    // Nobody listens there.
                    order(|_| {
                        is_checked(UdpHealthConfig {
                            tcp_port: Some(1),
                            ..check(UdpHealthMode::TcpProbe)
                        })
                    }),
                    tells(&[OUT, NOBODY_LEFT]),
                ],
                is_not_served(client(2), 1),
                // A flow keeps its backend.
                exchange(client(0), backend(0), "two"),
                vec![
                    order(|_| is_checked(check(UdpHealthMode::TcpProbe))),
                    probe(1).hears_a_close(),
                    tells(&[BACK, RECOVERED]),
                ],
                exchange(client(2), backend(0), "three"),
            ]
            .concat(),
        ),
        // A port that is none, and no time at all: the one of the backend, and a second.
        udp(
            "probe_of_datagrams_whose_values_are_unusable",
            vec![
                order(|_| {
                    is_checked(UdpHealthConfig {
                        tcp_port: Some(70_000),
                        probe_interval_seconds: Some(0),
                        probe_timeout_seconds: Some(0),
                        ..check(UdpHealthMode::TcpProbe)
                    })
                }),
                probe(0).hears_a_close(),
                nobody_comes_for(Duration::from_millis(900)),
                probe(1).hears_a_close(),
                tells(&[]),
            ],
        ),
    ]
}
