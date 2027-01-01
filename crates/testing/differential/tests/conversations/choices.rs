//! Which backend a request goes to, and what comes of one that goes away:
//! `531-http-backends.toml`.

use sozu_command_lib::proto::command::request::RequestType;
use sozu_differential::{
    Conversation,
    conversation::{Other, Step, Who, backend, backend_is_removed, client, http, http2},
};

use crate::{TO_THE_OTHER_HOST, answers, asks, exchange, is_told, ok, still_serves};

fn tries_once(order: &mut RequestType) {
    if let RequestType::AddCluster(its) = order {
        its.max_connection_attempts = Some(1);
    }
}

pub fn all() -> Vec<Conversation> {
    let stream = |number| client(0).on(number);
    // The answer on `backend` comes to the stream `number`.
    let is_answered = |number, backend: Who, words: &'static str| {
        vec![
            backend.sends(format!("{}{words}", ok(words.len()))),
            stream(number).hears_head("HTTP/2 200"),
            stream(number).hears(words),
            stream(number).hears_the_end(),
        ]
    };
    let refused = |number| -> Vec<Step> {
        [
            vec![client(number).sends(TO_THE_OTHER_HOST)],
            is_told(client(number), "HTTP/1.1 503 Service Unavailable\r\n"),
        ]
        .concat()
    };
    vec![
        http2(
            "streams_over_two_backends",
            [
                vec![
                    stream(1).asks("GET /"),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                    stream(3).asks("GET /"),
                    backend(1).hears_head("GET / HTTP/1.1\r\n"),
                ],
                is_answered(3, backend(1), "second"),
                is_answered(1, backend(0), "first"),
            ]
            .concat(),
        )
        .beside(&[Other::Serves])
        .is_logged(&["to BACKEND 0 (served/other-1)", "to BACKEND (served/only)"]),
        // Each request is a turn of `ROUND_ROBIN`, and takes the connection that rests there.
        http(
            "requests_of_one_client_over_two_backends",
            (0..6)
                .flat_map(|n| exchange(client(0), backend(n % 2)))
                .collect(),
        )
        .beside(&[Other::Serves])
        .ends_with_counts(&[
            ("backend.pool.hit", 4),
            ("backend.pool.miss", 2),
            // Both were at rest when the conversation ended.
            ("backend.pool.evicted.ordered", 2),
        ]),
        http(
            "removed_backend_whose_connection_rests",
            [
                exchange(client(0), backend(0)),
                vec![backend_is_removed()],
                asks(client(0), backend(1)),
                vec![backend(0).hears_the_end()],
                answers(backend(1), client(0)),
            ]
            .concat(),
        )
        .beside(&[Other::Serves])
        .ends_with_counts(&[
            ("backend.pool.evicted", 2),
            ("backend.pool.evicted.removed", 1),
            ("backend.pool.evicted.ordered", 1),
        ])
        .is_logged(&["to BACKEND (served/only)", "to BACKEND 0 (served/other-1)"]),
        // Its answer was on its way.
        http(
            "removed_backend_that_still_answers",
            [
                asks(client(0), backend(0)),
                vec![backend_is_removed()],
                answers(backend(0), client(0)),
                exchange(client(0), backend(1)),
            ]
            .concat(),
        )
        .beside(&[Other::Serves])
        .is_logged(&["to BACKEND (served/only)", "to BACKEND 0 (served/other-1)"]),
        http(
            "backend_that_refuses_every_request",
            [refused(0), refused(1), refused(2), still_serves(0)].concat(),
        )
        .where_the_worker(tries_once)
        .is_logged(&[
            "to NOBODY (refused-0/only): GET refused-0 / 503",
            "GET refused-0 / 503",
            "GET refused-0 / 503",
            "GET served / 200",
        ])
        .ends_with_counts(&[
            ("refused-0 backend.connections.error", 1),
            ("refused-0 backend.connect.retries_exhausted", 1),
            ("refused-0 http.503.errors", 3),
            ("refused-0 http.errors", 0),
            ("http.errors", 0),
        ]),
        http(
            "next_request_once_its_backend_stopped",
            [
                exchange(client(0), backend(0)),
                vec![backend(0).ends(), backend(0).hears_the_end()],
                exchange(client(0), backend(1)),
            ]
            .concat(),
        )
        .beside(&[Other::Serves])
        .is_logged(&["to BACKEND (served/only)", "to BACKEND 0 (served/other-1)"]),
        // The turn of the second request is the one of a backend that refuses it.
        http(
            "request_that_a_refusal_sends_elsewhere",
            [
                exchange(client(0), backend(0)),
                vec![backend(0).ends(), backend(0).hears_the_end()],
                exchange(client(0), backend(1)),
            ]
            .concat(),
        )
        .beside(&[Other::Refuses])
        .is_logged(&["to BACKEND (served/only)", "to BACKEND (served/only)"])
        .ends_with_counts(&[("served backend.connections.error", 1)]),
    ]
}
