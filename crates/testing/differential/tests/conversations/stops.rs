//! What a worker that stops does to its sessions: the end of `508-http1-timeouts.toml`.

use sozu_command_lib::proto::command::{
    UpdateHttpListenerConfig, UpdateTcpListenerConfig, request::RequestType,
};
use sozu_differential::{
    Conversation, Proxied,
    conversation::{
        Step, Who, backend, client, counts, hard_stop, http, https, order, soft_stop, tcp, wait,
    },
};
use sozu_sim::tls::Offer;

use crate::{
    A_MOMENT, GET, SECOND, answers, asks, exchange, is_told, listeners, ok, room, upgrades,
};

pub fn all() -> Vec<Conversation> {
    [drains(), requests(), slots()].concat()
}

/// Longer than any conversation.
fn drains_long(order: &mut RequestType) {
    drains_for(order, 60);
}

fn drains_briefly(order: &mut RequestType) {
    drains_for(order, 2);
}

fn never_drains(order: &mut RequestType) {
    drains_for(order, 0);
}

fn drains_for(order: &mut RequestType, seconds: u32) {
    match order {
        RequestType::AddTcpListener(its) => its.drain_timeout_seconds = Some(seconds),
        RequestType::AddHttpListener(its) => its.drain_timeout_seconds = Some(seconds),
        RequestType::AddHttpsListener(its) => its.drain_timeout_seconds = Some(seconds),
        _ => {}
    }
}

fn greets() -> Vec<Step> {
    vec![
        client(0).sends("hello"),
        backend(0).hears("hello"),
        backend(0).sends("good morning"),
        client(0).hears("good morning"),
    ]
}

/// The listener of TCP is told that its sessions may drain for a minute.
fn drains_a_minute() -> Step {
    order(|front| {
        RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
            address: front,
            drain_timeout_seconds: Some(60),
            ..Default::default()
        })
    })
}

fn drains() -> Vec<Conversation> {
    const TCP: &str = "server.drain.tcp_sessions";
    const WEBSOCKET: &str = "server.drain.websocket_sessions";
    // A session goes on, and a peer ends it.
    let goes_on = |gauge| {
        [
            vec![counts(&[(gauge, 1)]), wait(SECOND / 2)],
            greets(),
            vec![
                client(0).ends(),
                backend(0).hears_the_end(),
                client(0).hears_the_end(),
            ],
        ]
        .concat()
    };
    let until_the_deadline = || {
        [
            vec![client(0).hears_nothing_for(SECOND)],
            greets(),
            vec![client(0).hears_the_end(), backend(0).hears_the_end()],
        ]
        .concat()
    };
    let forwards_nothing = || {
        vec![
            client(0).sends("hello?"),
            backend(0).hears_no_byte_for(SECOND / 2),
        ]
    };
    let at_once = || vec![client(0).hears_the_end(), backend(0).hears_the_end()];
    let relay = |name, stops: Step| tcp(name, Proxied::Nowhere, [greets(), vec![stops]].concat());
    let tunnel = |name, stops: Step| http(name, [upgrades::tunnel(), vec![stops]].concat());
    vec![
        relay("tcp_session_that_drains", soft_stop(goes_on(TCP))).where_the_worker(drains_long),
        relay(
            "tcp_session_that_drains_too_long",
            soft_stop(until_the_deadline()),
        )
        .waits_for_a_deadline()
        .where_the_worker(drains_briefly),
        relay("tcp_session_that_does_not_drain", soft_stop(at_once()))
            .where_the_worker(never_drains),
        relay(
            "tcp_session_that_drains_when_its_listener_is_told",
            soft_stop(goes_on(TCP)),
        )
        .where_the_worker(never_drains)
        .after(drains_a_minute()),
        tunnel("tunnel_that_drains", soft_stop(goes_on(WEBSOCKET))).where_the_worker(drains_long),
        https(
            "tunnel_over_tls_that_drains",
            [upgrades::tunnel(), vec![soft_stop(goes_on(WEBSOCKET))]].concat(),
        )
        .where_the_worker(drains_long),
        tunnel(
            "tunnel_that_drains_too_long",
            soft_stop(until_the_deadline()),
        )
        .waits_for_a_deadline()
        .where_the_worker(drains_briefly),
        tunnel("tunnel_that_does_not_drain", soft_stop(at_once())),
        tunnel(
            "tunnel_that_drains_when_its_listener_is_told",
            soft_stop(goes_on(WEBSOCKET)),
        )
        .after(order(|front| {
            RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                address: front,
                drain_timeout_seconds: Some(60),
                ..Default::default()
            })
        })),
        // Its listener still does as it is told.
        relay(
            "tcp_session_that_drains_longer_than_it_had_to",
            soft_stop(
                [
                    vec![drains_a_minute(), client(0).hears_nothing_for(3 * SECOND)],
                    goes_on(TCP),
                ]
                .concat(),
            ),
        )
        .where_the_worker(drains_briefly),
        // But it never listens again.
        tunnel(
            "listener_that_goes_in_a_drain",
            soft_stop(
                [
                    vec![listeners::activates_in_vain(), listeners::removes()],
                    goes_on(WEBSOCKET),
                ]
                .concat(),
            ),
        )
        .where_the_worker(drains_long),
        relay(
            "hard_stop_in_a_drain",
            soft_stop([greets(), vec![hard_stop()], forwards_nothing()].concat()),
        )
        .where_the_worker(drains_long),
        tcp(
            "hard_stop",
            Proxied::Nowhere,
            [greets(), vec![hard_stop()], forwards_nothing()].concat(),
        ),
    ]
}

/// An HTTP/1 connection while its worker stops.
fn requests() -> Vec<Conversation> {
    const CLOSES: &[&str] = &["Connection: close"];
    let last_answer = || {
        vec![
            backend(0).sends(ok(4) + "fine"),
            client(0).hears_head_with("HTTP/1.1 200 OK\r\n", CLOSES, &[]),
            client(0).hears("fine"),
            client(0).hears_the_end(),
        ]
    };
    // The worker reads it on the turn behind the one that accepts it. Bytes that it did not read
    // would make a reset of the end.
    let begins = || {
        vec![
            client(0).sends(&GET[..20]),
            wait(A_MOMENT),
            counts(&[("listener.accepted.total", 1)]),
            counts(&[]),
        ]
    };
    let greets = || client(0).greets(Offer::to("served"));
    // It had a request, and waits for the next one.
    let idle = |name, stays: Vec<Step>| {
        let ends = vec![client(0).hears_the_end(), backend(0).hears_the_end()];
        let stops = soft_stop([stays, ends].concat());
        http(
            name,
            [exchange(client(0), backend(0)), vec![stops]].concat(),
        )
    };
    // Its time is not over yet.
    let stays = || vec![client(0).hears_nothing_for(SECOND)];
    vec![
        idle("idle_connection_when_the_worker_stops", stays()).waits_for_a_deadline(),
        idle("idle_connection_that_does_not_drain", vec![]).where_the_worker(never_drains),
        idle("idle_connection_that_drains", stays())
            .waits_for_a_deadline()
            .where_the_worker(drains_briefly),
        http(
            "request_on_an_idle_connection_that_drains",
            [
                exchange(client(0), backend(0)),
                vec![soft_stop(
                    [
                        vec![
                            counts(&[("server.drain.http1_sessions", 1)]),
                            wait(A_MOMENT),
                        ],
                        asks(client(0), backend(0)),
                        last_answer(),
                    ]
                    .concat(),
                )],
            ]
            .concat(),
        ),
        // Nobody has begun to serve it. The worker waits two seconds for the rest.
        http(
            "half_a_request_when_the_worker_stops",
            [
                begins(),
                vec![soft_stop(vec![
                    client(0).hears_nothing_for(SECOND / 2),
                    client(0).hears_the_end(),
                ])],
            ]
            .concat(),
        )
        .waits_for_a_deadline(),
        http(
            "request_that_ends_once_the_worker_stops",
            [
                begins(),
                vec![soft_stop(
                    [
                        vec![
                            client(0).hears_nothing_for(SECOND / 2),
                            client(0).sends(&GET[20..]),
                            backend(0).hears_head("GET / HTTP/1.1\r\n"),
                        ],
                        last_answer(),
                    ]
                    .concat(),
                )],
            ]
            .concat(),
        ),
        // The same for a client that has asked for nothing yet.
        https(
            "first_request_over_tls_once_the_worker_stops",
            vec![
                greets(),
                soft_stop(
                    [
                        vec![client(0).hears_nothing_for(SECOND / 2)],
                        asks(client(0), backend(0)),
                        last_answer(),
                    ]
                    .concat(),
                ),
            ],
        ),
        // This one had its two seconds before the stop.
        https(
            "client_that_went_quiet_when_the_worker_stops",
            vec![
                greets(),
                wait(3 * SECOND),
                soft_stop(vec![client(0).hears_the_end()]),
            ],
        ),
        http(
            "switch_once_the_worker_stops",
            vec![
                client(0).sends(upgrades::UPGRADE),
                backend(0).hears_head("GET /chat HTTP/1.1\r\n"),
                soft_stop(vec![
                    wait(A_MOMENT),
                    backend(0).sends(upgrades::SWITCHES),
                    client(0).hears_head_with(
                        "HTTP/1.1 101 Switching Protocols\r\n",
                        &["Connection: Upgrade"],
                        &[],
                    ),
                    client(0).hears_the_end(),
                ]),
            ],
        ),
        http(
            "answer_once_the_worker_stops",
            [
                asks(client(0), backend(0)),
                vec![soft_stop([vec![wait(A_MOMENT)], last_answer()].concat())],
            ]
            .concat(),
        ),
        http(
            "hints_once_the_worker_stops",
            [
                asks(client(0), backend(0)),
                vec![soft_stop(
                    [
                        vec![
                            wait(A_MOMENT),
                            backend(0).sends("HTTP/1.1 103 Early Hints\r\n\r\n"),
                            client(0).hears_head_with(
                                "HTTP/1.1 103 Early Hints\r\n",
                                &[],
                                &["connection"],
                            ),
                        ],
                        last_answer(),
                    ]
                    .concat(),
                )],
            ]
            .concat(),
        ),
        http(
            "request_pipelined_as_the_worker_stops",
            [
                asks(client(0), backend(0)),
                vec![
                    backend(0).sends(ok(8) + "fine"),
                    client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                    client(0).hears("fine"),
                    soft_stop(vec![
                        client(0).sends(GET),
                        wait(A_MOMENT),
                        backend(0).sends("fine"),
                        client(0).hears("fine"),
                        client(0).hears_a_close(),
                    ]),
                ],
            ]
            .concat(),
        )
        .where_the_worker(never_drains),
        http(
            "request_pipelined_as_the_worker_drains",
            [
                asks(client(0), backend(0)),
                vec![
                    backend(0).sends(ok(8) + "fine"),
                    client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                    client(0).hears("fine"),
                    soft_stop(
                        [
                            vec![
                                client(0).sends(GET),
                                wait(A_MOMENT),
                                backend(0).sends("fine"),
                                client(0).hears("fine"),
                                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                            ],
                            last_answer(),
                        ]
                        .concat(),
                    ),
                ],
            ]
            .concat(),
        ),
    ]
}

/// A connection that a soft stop leaves idle counts neither for `max_connections_per_ip` nor
/// for `max_connections_per_subnet`, as if it had been closed. Its next request counts again:
/// with one place, whoever asks first has it, and the other is told 429. A PROXY header says
/// that both clients are on the same address.
fn slots() -> Vec<Conversation> {
    let (begun, rest) = GET.split_at(20);
    let on_one_address = |request: &str| [room::comes_from(1), request.into()].concat();
    let stops_with = |behind: Vec<Step>| {
        [
            vec![
                client(0).sends(on_one_address(GET)),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
            ],
            answers(backend(0), client(0)),
            vec![
                client(1).sends(on_one_address(begun)),
                wait(A_MOMENT),
                soft_stop([vec![wait(A_MOMENT)], behind].concat()),
            ],
        ]
        .concat()
    };
    let asks_first = || {
        [
            vec![
                client(1).sends(rest),
                backend(1).hears_head("GET / HTTP/1.1\r\n"),
            ],
            answers(backend(1), client(1)),
            vec![
                client(1).hears_the_end(),
                backend(1).hears_the_end(),
                client(0).hears_the_end(),
                backend(0).hears_the_end(),
            ],
        ]
        .concat()
    };
    let has_the_only_place = |its: Step, by: Who, others: Step, other: Who| {
        [
            vec![its, by.hears_head("GET / HTTP/1.1\r\n"), others],
            is_told(other, "HTTP/1.1 429 "),
        ]
        .concat()
    };
    let lost = [
        has_the_only_place(
            client(1).sends(rest),
            backend(1),
            client(0).sends(GET),
            client(0),
        ),
        answers(backend(1), client(1)),
    ]
    .concat();
    let took_again = [
        has_the_only_place(
            client(0).sends(GET),
            backend(0),
            client(1).sends(rest),
            client(1),
        ),
        answers(backend(0), client(0)),
    ]
    .concat();
    let one_per_address = |order: &mut RequestType| {
        upgrades::expects_a_proxy_header(order);
        if let RequestType::AddCluster(cluster) = order {
            cluster.max_connections_per_ip = Some(1);
        }
    };
    let one_per_network = |order: &mut RequestType| {
        upgrades::expects_a_proxy_header(order);
        if let RequestType::AddCluster(cluster) = order {
            cluster.max_connections_per_subnet = Some(1);
        }
    };
    vec![
        http(
            "slot_of_an_address_when_the_worker_stops",
            stops_with(asks_first()),
        )
        .waits_for_a_deadline()
        .where_the_worker(one_per_address),
        http(
            "slot_of_a_network_when_the_worker_stops",
            stops_with(asks_first()),
        )
        .waits_for_a_deadline()
        .where_the_worker(one_per_network),
        http(
            "slot_of_an_address_that_an_idle_connection_lost",
            stops_with(lost),
        )
        .waits_for_a_deadline()
        .where_the_worker(one_per_address),
        http(
            "slot_of_an_address_that_an_idle_connection_took_again",
            stops_with(took_again),
        )
        .waits_for_a_deadline()
        .where_the_worker(one_per_address),
    ]
}
