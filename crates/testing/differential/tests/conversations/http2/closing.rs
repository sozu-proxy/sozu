//! How a connection ends without losing an exchange.

use sozu_command_lib::proto::command::{CloseSessions, ServerConfig, request::RequestType};
use sozu_differential::{
    Conversation,
    conversation::{Step, backend, both, client, http2, https2, order, soft_stop, speech, wait},
};
use sozu_sim::{
    http2::{END_STREAM, Frame, HEADERS},
    peer::http2::Settings,
};

use super::{
    ANY_STREAM, NO_ERROR, PROTOCOL_ERROR, answers, asks, data, exchange, listener,
    messages::PIECES, writes,
};
use crate::{A_MOMENT, SECOND, ok};

/// What fits in the first window of a stream.
const SOME: usize = 60_000;

/// A field that a client needs a few hundred milliseconds for, a byte at a time.
const LONG: &str = "a value that a client sends in a few dozen small frames, a byte at a time";

/// The sessions that have a backend of `served` end.
fn closes_sessions() -> Step {
    order(|_| {
        RequestType::CloseSessions(CloseSessions {
            cluster_id: "served".to_owned(),
            ..Default::default()
        })
    })
}

pub fn all() -> Vec<Conversation> {
    [clients(), stops(), vec![burst()]].concat()
}

/// Two requests of two clients over HTTP/1.1, then the connection of one over HTTP/2 and its
/// first stream: the second stream finds none.
fn holds_seven_buffers(config: &mut ServerConfig) {
    (config.min_buffers, config.max_buffers) = (1, 7);
}

/// A client whose connection is open asks for three things in one write, once the worker stops.
/// Idle connections hold the buffers of the last two. The worker closes them as it reads the
/// second one, and refuses nothing. Nobody has the last two hosts, so each of them costs the
/// client a page, and no connection that the two runtimes could open in another order. The
/// first one goes on the connection at rest that served the idle clients.
fn burst() -> Conversation {
    let idle = |n: usize| crate::exchange(client(n), backend(0));
    let is_told = |stream: u32| {
        let its = client(2).on(stream);
        vec![its.hears_head("HTTP/2 404"), its.hears_a_page()]
    };
    let its = client(2).on(1);
    http2(
        "burst_of_requests_behind_idle_connections_when_the_worker_stops",
        [
            idle(0),
            idle(1),
            vec![
                client(2).is_read(),
                soft_stop(
                    [
                        vec![
                            wait(A_MOMENT),
                            client(2).asks_at_once(&[(1, "served"), (3, "nobody"), (5, "nobody")]),
                        ],
                        is_told(3),
                        is_told(5),
                        vec![
                            client(0).hears_the_end(),
                            client(1).hears_the_end(),
                            backend(0).hears_head("GET / HTTP/1.1"),
                            backend(0).sends(ok(4) + "fine"),
                            its.hears_head("HTTP/2 200"),
                            its.hears("fine"),
                            its.hears_the_end(),
                            client(2).hears_go_away(ANY_STREAM, NO_ERROR),
                            client(2).hears_go_away(5, NO_ERROR),
                            client(2).hears_the_end(),
                            backend(0).hears_a_close(),
                        ],
                    ]
                    .concat(),
                ),
            ],
        ]
        .concat(),
    )
    .where_the_worker_has(holds_seven_buffers)
    .waits_for_a_deadline()
    // What comes behind the first request in another turn finds a connection that drains.
    .where_a_write_arrives_whole()
}

fn clients() -> Vec<Conversation> {
    let (its, theirs) = (client(0).on(1), backend(0).on(1));
    vec![
        https2(
            "client_goes_away_behind_its_answer",
            [
                exchange(its, theirs),
                vec![
                    client(0).goes_away(0, NO_ERROR),
                    client(0).hears_go_away(1, NO_ERROR),
                    // The worker waits for the end of its side, which does not come.
                    client(0).hears_the_end(),
                ],
                exchange(client(1).on(1), backend(0).on(3)),
            ]
            .concat(),
        )
        .waits_for_a_deadline()
        .served_in_http2(),
        // It has the whole answer first.
        https2(
            "client_goes_away_before_its_answer",
            [
                asks(its, theirs),
                vec![client(0).goes_away(0, NO_ERROR), client(0).is_read()],
                answers(theirs, its, &speech(SOME)),
                vec![client(0).hears_the_end(), client(0).ends()],
                exchange(client(1).on(1), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "client_goes_away_with_an_error",
            [
                asks(its, theirs),
                vec![
                    theirs.answers_with("200", &[], false),
                    theirs.sends("half"),
                    its.hears_head("HTTP/2 200"),
                    its.hears("half"),
                    client(0).goes_away(0, PROTOCOL_ERROR),
                    client(0).is_read(),
                    client(0).resets(),
                    backend(0).hears_anything(),
                ],
            ]
            .concat(),
        )
        .served_in_http2(),
        // It only ended its side.
        http2(
            "client_ends_behind_its_request_in_http2",
            [
                asks(its, theirs),
                vec![client(0).is_read(), client(0).ends(), wait(A_MOMENT)],
                answers(theirs, its, &speech(SOME)),
                vec![client(0).hears_the_end()],
                exchange(client(1).on(1), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
        https2(
            "client_leaves_inside_its_upload",
            [
                vec![
                    its.asks_with("POST /", &[], false),
                    its.sends("half"),
                    theirs.hears_head("POST /"),
                    theirs.hears("half"),
                    client(0).is_read(),
                    backend(0).is_read(),
                    client(0).ends(),
                    client(0).hears_a_close(),
                    backend(0).hears_anything(),
                ],
                exchange(client(1).on(1), backend(1).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // Nothing of its request is left to serve.
        http2(
            "client_leaves_behind_an_early_answer",
            vec![
                its.asks_with("POST /", &[], false),
                its.sends("half"),
                theirs.hears_head("POST /"),
                theirs.hears("half"),
                theirs.answers("413"),
                its.hears_head("HTTP/2 413"),
                its.hears_the_end(),
                client(0).ends(),
                client(0).hears_a_close(),
                backend(0).hears_a_close(),
            ],
        )
        .served_in_http2(),
        https2(
            "client_resets_its_connection",
            [
                asks(its, theirs),
                asks(client(0).on(3), backend(0).on(3)),
                vec![
                    theirs.answers_with("200", &[], false),
                    its.hears_head("HTTP/2 200"),
                    client(0).is_read(),
                    client(0).resets(),
                    backend(0).hears_anything(),
                ],
                exchange(client(1).on(1), backend(1).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // The worker reads what comes behind its GOAWAY, or a reset would take it away.
        http2(
            "mistake_of_a_client_that_ended_its_side",
            vec![
                client(0).is_read(),
                writes(client(0), data(0, 0, b"lost")),
                client(0).ends(),
                client(0).hears_go_away(0, PROTOCOL_ERROR),
                client(0).hears_the_end(),
            ],
        ),
    ]
}

fn stops() -> Vec<Conversation> {
    let (its, theirs) = (client(0).on(1), backend(0).on(1));
    vec![
        https2(
            "idle_connection_in_http2_when_the_worker_stops",
            [
                exchange(its, theirs),
                vec![soft_stop(vec![
                    client(0).hears_go_away(ANY_STREAM, NO_ERROR),
                    client(0).hears_go_away(1, NO_ERROR),
                    client(0).hears_the_end(),
                    backend(0).hears_a_close(),
                ])],
            ]
            .concat(),
        )
        .waits_for_a_deadline()
        .served_in_http2(),
        https2(
            "answer_in_http2_once_the_worker_stops",
            [
                asks(its, theirs),
                vec![soft_stop(
                    [
                        vec![
                            client(0).hears_go_away(ANY_STREAM, NO_ERROR),
                            client(0).hears_nothing_for(A_MOMENT),
                        ],
                        answers(theirs, its, b"fine"),
                        vec![
                            client(0).hears_go_away(1, NO_ERROR),
                            client(0).hears_the_end(),
                            backend(0).hears_a_close(),
                        ],
                    ]
                    .concat(),
                )],
            ]
            .concat(),
        )
        .waits_for_a_deadline()
        .served_in_http2(),
        // It said nothing but its settings, and the worker waits two seconds for its request.
        https2(
            "first_request_in_http2_once_the_worker_stops",
            vec![
                client(0).is_read(),
                soft_stop(
                    [
                        vec![client(0).hears_nothing_for(SECOND / 2)],
                        asks(its, theirs),
                        vec![client(0).hears_go_away(ANY_STREAM, NO_ERROR)],
                        answers(theirs, its, b"fine"),
                        vec![
                            client(0).hears_go_away(1, NO_ERROR),
                            client(0).hears_the_end(),
                            backend(0).hears_a_close(),
                        ],
                    ]
                    .concat(),
                ),
            ],
        )
        .waits_for_a_deadline()
        .served_in_http2(),
        // Five seconds is the deadline that holds without a setting.
        http2(
            "backend_that_never_answers_when_the_worker_stops",
            [
                asks(its, theirs),
                vec![soft_stop(vec![
                    client(0).hears_go_away(ANY_STREAM, NO_ERROR),
                    client(0).hears_nothing_for(4 * SECOND),
                    client(0).hears_go_away(1, NO_ERROR),
                    client(0).hears_a_close(),
                    backend(0).hears_anything(),
                ])],
            ]
            .concat(),
        )
        .waits_for_a_deadline()
        .served_in_http2(),
        // The same without the stop of the worker.
        http2(
            "answer_behind_an_order_to_close",
            [
                asks(its, theirs),
                vec![
                    client(0).is_read(),
                    closes_sessions(),
                    client(0).hears_go_away(ANY_STREAM, NO_ERROR),
                ],
                answers(theirs, its, b"fine"),
                vec![
                    client(0).hears_go_away(1, NO_ERROR),
                    client(0).hears_the_end(),
                    client(0).ends(),
                    backend(0).hears_a_close(),
                ],
                exchange(client(1).on(1), backend(1).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "silent_backend_behind_an_order_to_close",
            [
                asks(its, theirs),
                vec![
                    client(0).is_read(),
                    closes_sessions(),
                    client(0).hears_go_away(ANY_STREAM, NO_ERROR),
                    client(0).hears_nothing_for(4 * SECOND),
                    client(0).hears_go_away(1, NO_ERROR),
                    client(0).hears_a_close(),
                    backend(0).hears_anything(),
                ],
                exchange(client(1).on(1), backend(1).on(1)),
            ]
            .concat(),
        )
        .waits_for_a_deadline()
        .served_in_http2(),
        // The head takes a few frames more than what the client has said by then.
        http2(
            "head_in_pieces_when_the_worker_stops",
            vec![
                client(0).speaks(Settings::default(), PIECES),
                client(0).is_read(),
                client(0).dribbles(1),
                both(
                    [
                        vec![
                            its.asks_with("GET /", &[("x-long", LONG)], true),
                            theirs.hears_head("GET /"),
                            theirs.hears_the_end(),
                        ],
                        answers(theirs, its, b"fine"),
                        vec![
                            client(0).hears_go_away(ANY_STREAM, NO_ERROR),
                            client(0).hears_go_away(1, NO_ERROR),
                            client(0).hears_the_end(),
                            backend(0).hears_a_close(),
                        ],
                    ]
                    .concat(),
                    // Behind the first frame, whose nine first bytes take as many milliseconds. The
                    // whole head takes more than two hundred.
                    vec![wait(3 * A_MOMENT), soft_stop(Vec::new())],
                ),
            ],
        )
        .waits_for_a_deadline()
        .served_in_http2(),
        // Its stream is not one that the worker looked at.
        http2(
            "head_that_never_ends_when_the_worker_stops",
            vec![
                client(0).is_read(),
                writes(
                    client(0),
                    Frame {
                        kind: HEADERS,
                        flags: END_STREAM,
                        stream: 1,
                        payload: b"\x82\x86".into(),
                    },
                ),
                wait(A_MOMENT),
                soft_stop(vec![
                    client(0).hears_go_away(ANY_STREAM, NO_ERROR),
                    client(0).hears_nothing_for(4 * SECOND),
                    client(0).hears_go_away(0, NO_ERROR),
                    client(0).hears_a_close(),
                ]),
            ],
        )
        .waits_for_a_deadline(),
        // The deadline of the drain starts with the stop, not with the GOAWAY of the client.
        http2(
            "client_that_went_away_when_the_worker_stops",
            [
                asks(its, theirs),
                vec![
                    client(0).goes_away(0, NO_ERROR),
                    client(0).is_read(),
                    wait(2 * SECOND),
                    soft_stop(vec![
                        client(0).hears_nothing_for(4 * SECOND),
                        client(0).hears_go_away(1, NO_ERROR),
                        client(0).hears_a_close(),
                        backend(0).hears_anything(),
                    ]),
                ],
            ]
            .concat(),
        )
        .waits_for_a_deadline()
        .served_in_http2(),
        // Without a deadline, the worker waits for the backend.
        http2(
            "worker_that_stops_without_a_deadline",
            [
                asks(its, theirs),
                vec![soft_stop(
                    [
                        vec![
                            client(0).hears_go_away(ANY_STREAM, NO_ERROR),
                            client(0).hears_nothing_for(6 * SECOND),
                        ],
                        answers(theirs, its, b"fine"),
                        vec![
                            client(0).hears_go_away(1, NO_ERROR),
                            client(0).hears_the_end(),
                            client(0).ends(),
                            backend(0).hears_a_close(),
                        ],
                    ]
                    .concat(),
                )],
            ]
            .concat(),
        )
        .served_in_http2()
        .where_the_worker(|order| {
            listener!(order, its => its.h2_graceful_shutdown_deadline_seconds = Some(0));
        }),
    ]
}
