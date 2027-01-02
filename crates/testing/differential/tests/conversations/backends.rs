//! What a worker makes of its backends: `31-load-balancing.toml` and `32-health.toml`.
//!
//! A probe is a connection like any other, so in these cases it is the next backend. Two
//! probes are far enough from each other for what a client does meanwhile.

use sozu_command_lib::proto::command::{
    AddBackend, EventKind, HealthCheckConfig, LoadBalancingParams, ObserveMode, OnError,
    SetHealthCheck, request::RequestType,
};
use sozu_differential::{
    Conversation,
    conversation::{
        Step, Who, backend, backend_is_removed, client, http, nobody_comes_for, order,
        order_about_the_backend, soft_stop, tells, wait,
    },
};

use crate::{GET, SECOND, answers, asks, exchange, is_told, ok};

/// Frames of HTTP/2: empty settings, then a head on the stream 1 that ends it, with the
/// status 200 and 500 of the static table (RFC 7541, appendix A).
const SETTINGS: &[u8] = b"\0\0\0\x04\0\0\0\0\0";
const FINE: &[u8] = b"\0\0\x01\x01\x05\0\0\0\x01\x88";
const UNAVAILABLE: &[u8] = b"\0\0\x01\x01\x05\0\0\0\x01\x8e";

/// How many seconds there are between two probes, or up to a fifth more.
const INTERVAL: u32 = 4;

/// The check of these conversations: one probe is enough to know.
fn check() -> HealthCheckConfig {
    HealthCheckConfig {
        uri: "/health".to_owned(),
        interval: INTERVAL,
        timeout: 3,
        healthy_threshold: 1,
        unhealthy_threshold: 1,
        ..Default::default()
    }
}

fn has(check: HealthCheckConfig) -> RequestType {
    RequestType::SetHealthCheck(SetHealthCheck {
        cluster_id: "served".to_owned(),
        config: check,
    })
}

/// The cluster has no check any more, so no probe comes.
fn forgets() -> Step {
    order(|_| RequestType::RemoveHealthCheck("served".to_owned()))
}

/// The next probe, which `status` answers.
fn is_probed(number: usize, status: &'static str) -> Vec<Step> {
    vec![
        backend(number).hears_head("GET /health HTTP/1.1\r\n"),
        backend(number).sends(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n")),
        backend(number).hears_a_close(),
    ]
}

/// The cluster `served` serves nobody once its backend is out.
fn that_fails_closed(order: &mut RequestType) {
    if let RequestType::AddCluster(cluster) = order {
        cluster.fail_open = Some(false);
    }
}

/// Its backend is out once two of its answers in a row are errors, until its check passes.
fn that_counts_errors(order: &mut RequestType) {
    that_fails_closed(order);
    if let RequestType::AddCluster(cluster) = order
        && cluster.cluster_id == "served"
    {
        cluster.health_check = Some(check());
        cluster.error_limit = Some(2);
        cluster.on_error = Some(OnError::MarkDown.into());
        cluster.observe = Some(ObserveMode::Layer7.into());
    }
}

/// `client` hears that `backend` cannot answer.
fn hears_an_error(client: Who, backend: Who) -> Vec<Step> {
    let error = "HTTP/1.1 500 Internal Server Error\r\n";
    vec![
        backend.sends(format!("{error}Content-Length: 0\r\n\r\n")),
        client.hears_head(error),
    ]
}

/// No backend serves `client`.
fn is_not_served(client: Who) -> Vec<Step> {
    [
        vec![client.sends(GET)],
        is_told(client, "HTTP/1.1 503 Service Unavailable\r\n"),
    ]
    .concat()
}

/// What the worker tells of a backend that its probes take out or bring back, then of a cluster
/// that has no other.
pub const OUT: EventKind = EventKind::HealthCheckUnhealthy;
pub const BACK: EventKind = EventKind::HealthCheckHealthy;
pub const NOBODY_LEFT: EventKind = EventKind::NoAvailableBackends;
pub const RECOVERED: EventKind = EventKind::ClusterRecovered;

pub fn all() -> Vec<Conversation> {
    let probes = probes().into_iter();
    let probes = probes.map(Conversation::waits_for_a_deadline);
    without_a_check().into_iter().chain(probes).collect()
}

fn without_a_check() -> Vec<Conversation> {
    vec![
        http(
            "backend_that_is_removed_and_comes_back",
            [
                exchange(client(0), backend(0)),
                vec![backend_is_removed()],
                is_not_served(client(1)),
                vec![order_about_the_backend(|address| {
                    RequestType::AddBackend(AddBackend {
                        cluster_id: "served".to_owned(),
                        backend_id: "another".to_owned(),
                        address,
                        load_balancing_parameters: Some(LoadBalancingParams::default()),
                        ..Default::default()
                    })
                })],
                exchange(client(2), backend(1)),
            ]
            .concat(),
        ),
        // Who is full is not out: the worker says nothing of it. A connection at rest counts,
        // and serves the next client.
        http(
            "backend_that_is_full",
            [
                asks(client(0), backend(0)),
                is_not_served(client(1)),
                answers(backend(0), client(0)),
                vec![client(0).ends(), client(0).hears_the_end(), tells(&[])],
                exchange(client(2), backend(0)),
            ]
            .concat(),
        )
        .where_the_worker(|order| {
            if let RequestType::AddBackend(backend) = order {
                backend.max_connections = Some(1);
            }
        }),
        // The second one finds the delay of the first, and the third does not.
        http(
            "backend_that_refuses_and_is_left_aside",
            [0, 1, 2]
                .map(|number| {
                    [
                        vec![
                            wait(number as u32 / 2 * 5 * SECOND),
                            client(number).sends("GET / HTTP/1.1\r\nHost: refused-0\r\n\r\n"),
                        ],
                        is_told(client(number), "HTTP/1.1 503 Service Unavailable\r\n"),
                    ]
                    .concat()
                })
                .concat(),
        ),
    ]
}

/// The next probe comes once its interval is over.
fn probes() -> Vec<Conversation> {
    vec![
        http(
            "cluster_that_serves_with_all_its_backends_out",
            [
                vec![order(|_| has(check()))],
                is_probed(0, "500 Of some kind"),
                vec![tells(&[OUT, NOBODY_LEFT])],
                exchange(client(0), backend(1)),
                is_probed(2, "200 Fine"),
                vec![tells(&[BACK, RECOVERED]), forgets()],
            ]
            .concat(),
        ),
        http(
            "cluster_that_serves_nobody_with_all_its_backends_out",
            [
                vec![order(|_| has(check()))],
                is_probed(0, "500 Of some kind"),
                vec![tells(&[OUT, NOBODY_LEFT])],
                is_not_served(client(0)),
                is_probed(1, "200 Fine"),
                vec![tells(&[BACK, RECOVERED])],
                exchange(client(1), backend(2)),
                vec![forgets()],
            ]
            .concat(),
        )
        .where_the_worker(that_fails_closed),
        http(
            "probes_that_say_it_twice",
            [
                vec![order(|_| {
                    has(HealthCheckConfig {
                        interval: 1,
                        healthy_threshold: 2,
                        unhealthy_threshold: 2,
                        ..check()
                    })
                })],
                is_probed(0, "500 Of some kind"),
                is_probed(1, "200 Fine"),
                is_probed(2, "500 Of some kind"),
                vec![tells(&[])],
                is_probed(3, "500 Of some kind"),
                vec![tells(&[OUT, NOBODY_LEFT])],
                is_probed(4, "200 Fine"),
                is_probed(5, "200 Fine"),
                vec![tells(&[BACK, RECOVERED]), forgets()],
            ]
            .concat(),
        ),
        http(
            "probe_whose_answer_comes_in_pieces",
            [vec![
                order(|_| has(check())),
                backend(0).hears_head_with(
                    "GET /health HTTP/1.1\r\n",
                    &["Connection: close"],
                    &["User-Agent"],
                ),
                backend(0).sends_by(5, "HTTP/1.1 200 OK\r\n"),
                backend(0).hears_a_close(),
                tells(&[]),
                // The second one ends in the middle.
                backend(1).hears_head("GET /health HTTP/1.1\r\n"),
                backend(1).sends("HTTP/1.1 2"),
                backend(1).ends(),
                backend(1).hears_a_close(),
                tells(&[OUT, NOBODY_LEFT]),
                forgets(),
                tells(&[RECOVERED]),
            ]]
            .concat(),
        ),
        http(
            "probe_over_http2",
            vec![
                order(|_| has(check())),
                // The preface, the settings, and what it asks for.
                backend(0).hears(&b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0"[..]),
                backend(0).hears_something(),
                backend(0).sends([SETTINGS, UNAVAILABLE].concat()),
                backend(0).hears_a_close(),
                tells(&[OUT, NOBODY_LEFT]),
                backend(1).hears_something(),
                backend(1).sends_by(3, [SETTINGS, FINE].concat()),
                backend(1).hears_a_close(),
                tells(&[BACK, RECOVERED]),
                forgets(),
            ],
        )
        .where_the_worker(|order| {
            if let RequestType::AddCluster(cluster) = order {
                cluster.http2 = Some(true);
            }
        }),
        http(
            "check_that_is_removed_while_its_backend_is_out",
            [
                vec![order(|_| has(check()))],
                is_probed(0, "500 Of some kind"),
                vec![tells(&[OUT, NOBODY_LEFT])],
                is_not_served(client(0)),
                vec![forgets(), tells(&[RECOVERED])],
                exchange(client(1), backend(1)),
                vec![nobody_comes_for(6 * SECOND)],
            ]
            .concat(),
        )
        .where_the_worker(that_fails_closed),
        // The probe in flight ends as it began: one failure is enough.
        http(
            "check_that_changes_under_a_probe",
            [vec![
                order(|_| has(check())),
                backend(0).hears_head("GET /health HTTP/1.1\r\n"),
                order(|_| {
                    has(HealthCheckConfig {
                        uri: "/other".to_owned(),
                        unhealthy_threshold: 3,
                        healthy_threshold: 1,
                        ..check()
                    })
                }),
                backend(0).sends("HTTP/1.1 500 Of some kind\r\nContent-Length: 0\r\n\r\n"),
                backend(0).hears_a_close(),
                tells(&[OUT, NOBODY_LEFT]),
                backend(1).hears_head("GET /other HTTP/1.1\r\n"),
                backend(1).sends(ok(0)),
                backend(1).hears_a_close(),
                tells(&[BACK, RECOVERED]),
                forgets(),
            ]]
            .concat(),
        ),
        http(
            "probe_that_nobody_answers",
            vec![
                order(|_| has(check())),
                backend(0).hears_head("GET /health HTTP/1.1\r\n"),
                backend(0).hears_nothing_for(2 * SECOND),
                backend(0).hears_a_close(),
                tells(&[OUT, NOBODY_LEFT]),
                forgets(),
                tells(&[RECOVERED]),
            ],
        ),
        // The next one waits for its end.
        http(
            "probe_that_is_longer_than_an_interval",
            [
                vec![
                    order(|_| {
                        has(HealthCheckConfig {
                            interval: 1,
                            timeout: 8,
                            ..check()
                        })
                    }),
                    backend(0).hears_head("GET /health HTTP/1.1\r\n"),
                    nobody_comes_for(4 * SECOND),
                    backend(0).sends(ok(0)),
                    backend(0).hears_a_close(),
                ],
                is_probed(1, "200 Fine"),
                vec![forgets(), tells(&[])],
            ]
            .concat(),
        ),
        http(
            "errors_that_take_a_backend_out",
            [
                is_probed(0, "200 Fine"),
                asks(client(0), backend(1)),
                hears_an_error(client(0), backend(1)),
                asks(client(0), backend(1)),
                hears_an_error(client(0), backend(1)),
                vec![tells(&[EventKind::BackendDown])],
                is_not_served(client(1)),
                vec![tells(&[NOBODY_LEFT])],
                is_probed(2, "200 Fine"),
                vec![tells(&[EventKind::BackendUp, RECOVERED])],
                // On the connection that was at rest meanwhile.
                exchange(client(2), backend(1)),
                vec![forgets()],
            ]
            .concat(),
        )
        .where_the_worker(that_counts_errors),
        // It has a client to serve, by a backend that is well, and does not wait for a probe.
        http(
            "worker_that_stops_and_still_probes",
            [
                vec![order(|_| has(check()))],
                is_probed(0, "200 Fine"),
                asks(client(0), backend(1)),
                vec![soft_stop(
                    [
                        is_probed(2, "200 Fine"),
                        vec![backend(3).hears_head("GET /health HTTP/1.1\r\n")],
                        answers(backend(1), client(0)),
                    ]
                    .concat(),
                )],
            ]
            .concat(),
        ),
    ]
}
