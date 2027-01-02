//! Which connection a request takes, and which ones are kept: `507-http1-keep-alive.toml`.

use sozu_differential::{
    Conversation,
    conversation::{Step, backend, client, http, wait},
};

use crate::{A_MOMENT, GET, POST_CHUNKED, answers, asks, exchange, is_told, ok};

/// Its backend closed one connection at rest, and the order that ends the conversation
/// closes another one.
const HUNG_UP: &[(&str, i64)] = &[
    ("backend.pool.evicted", 2),
    ("backend.pool.evicted.hung_up", 1),
    ("backend.pool.evicted.ordered", 1),
];

pub fn all() -> Vec<Conversation> {
    [kept(), not_kept(), sent_again()].concat()
}

/// `backend(0)` has a request, answers `head` and `fine`, and the client hears `start`.
fn answered_with(head: &str, start: &'static str) -> Vec<Step> {
    [
        asks(client(0), backend(0)),
        vec![
            backend(0).sends(format!("{head}\r\n\r\nfine")),
            client(0).hears_head(start),
            client(0).hears("fine"),
        ],
    ]
    .concat()
}

fn kept() -> Vec<Conversation> {
    let twice = || exchange(client(0), backend(0));
    vec![
        http(
            "both_connections_are_kept",
            [twice(), twice(), twice()].concat(),
        )
        .ends_with_counts(&[
            ("backend.pool.hit", 2),
            ("backend.pool.miss", 1),
            // It waits for the next client, until the order that ends the conversation.
            ("backend.pool.evicted", 1),
            ("backend.pool.evicted.ordered", 1),
            ("backend.pool.size", 0),
            ("backend.pool.idle", 0),
        ]),
        http(
            "answer_without_a_body_keeps_its_connection",
            [
                asks(client(0), backend(0)),
                vec![
                    backend(0).sends("HTTP/1.1 204 No Content\r\n\r\n"),
                    client(0).hears_head("HTTP/1.1 204 No Content\r\n"),
                ],
                twice(),
            ]
            .concat(),
        ),
        http(
            "http10_answer_that_is_kept",
            [
                answered_with(
                    "HTTP/1.0 200 OK\r\nConnection: keep-alive\r\nContent-Length: 4",
                    "HTTP/1.1 200 OK\r\n",
                ),
                twice(),
            ]
            .concat(),
        ),
        http(
            "http10_continue_decides_nothing",
            [
                asks(client(0), backend(0)),
                vec![
                    backend(0).sends("HTTP/1.0 100 Continue\r\n\r\n"),
                    client(0).hears_head("HTTP/1.1 100 Continue\r\n"),
                ],
                answers(backend(0), client(0)),
                twice(),
            ]
            .concat(),
        ),
        http(
            "requests_pipelined",
            [
                vec![
                    client(0).sends([GET; 3].concat()),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                ],
                answers(backend(0), client(0)),
                vec![backend(0).hears_head("GET / HTTP/1.1\r\n")],
                answers(backend(0), client(0)),
                vec![backend(0).hears_head("GET / HTTP/1.1\r\n")],
                answers(backend(0), client(0)),
            ]
            .concat(),
        ),
        http(
            "many_requests_of_two_clients",
            (0..32)
                .flat_map(|n| exchange(client(n % 2), backend(0)))
                .collect(),
        )
        .ends_with_counts(&[("backend.pool.hit", 31), ("backend.pool.miss", 1)]),
        http(
            "request_pipelined_behind_an_early_answer",
            [
                vec![
                    client(0).sends(
                        "POST / HTTP/1.1\r\nHost: served\r\nContent-Length: 5\r\n\
                         Expect: 100-continue\r\n\r\n",
                    ),
                    backend(0).hears_head("POST / HTTP/1.1\r\n"),
                    backend(0).sends("HTTP/1.1 100 Continue\r\n\r\n"),
                    client(0).hears_head("HTTP/1.1 100 Continue\r\n"),
                ],
                answers(backend(0), client(0)),
                // The body was announced, so it still has to come before the next request.
                vec![client(0).sends(format!("hello{GET}"))],
            ]
            .concat(),
        ),
    ]
}

fn not_kept() -> Vec<Conversation> {
    let next = || exchange(client(0), backend(1));
    let fine = |more: &str| format!("HTTP/1.1 200 OK\r\nContent-Length: 4{more}");
    vec![
        http(
            "http10_answer_that_is_not",
            [
                answered_with(
                    "HTTP/1.0 200 OK\r\nContent-Length: 4",
                    "HTTP/1.1 200 OK\r\n",
                ),
                vec![client(0).hears_the_end(), backend(0).hears_a_close()],
            ]
            .concat(),
        ),
        http(
            "http10_answer_in_chunks",
            [
                asks(client(0), backend(0)),
                vec![
                    backend(0).sends(
                        "HTTP/1.0 200 OK\r\nConnection: keep-alive\r\n\
                         Transfer-Encoding: chunked\r\n\r\n4\r\nfine\r\n0\r\n\r\n",
                    ),
                    client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                    client(0).hears("4\r\nfine\r\n0\r\n\r\n"),
                    client(0).hears_the_end(),
                ],
            ]
            .concat(),
        ),
        http(
            "request_pipelined_behind_an_answer_until_the_end",
            [vec![
                client(0).sends([GET; 2].concat()),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                backend(0).sends("HTTP/1.1 200 OK\r\n\r\nhello"),
                client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                client(0).hears("hello"),
                wait(A_MOMENT),
                backend(0).ends(),
                client(0).hears_a_close(),
            ]]
            .concat(),
        ),
        http(
            "backend_that_asks_to_close",
            [
                answered_with(&fine("\r\nConnection: close"), "HTTP/1.1 200 OK\r\n"),
                vec![client(0).hears_the_end(), backend(0).hears_the_end()],
            ]
            .concat(),
        ),
        http(
            "client_that_asks_to_close",
            vec![
                client(0).sends("GET / HTTP/1.1\r\nHost: served\r\nConnection: close\r\n\r\n"),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                backend(0).sends(ok(4) + "fine"),
                client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                client(0).hears("fine"),
                client(0).hears_the_end(),
                backend(0).hears_the_end(),
            ],
        ),
        http(
            "backend_that_answers_before_the_whole_request",
            vec![
                client(0).sends(format!("{POST_CHUNKED}5\r\nhello\r\n")),
                backend(0).hears_head("POST / HTTP/1.1\r\n"),
                backend(0).hears("5\r\nhello\r\n"),
                backend(0).sends(ok(4) + "fine"),
                client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                client(0).hears("fine"),
                backend(0).hears_a_close(),
                // What is left of the body is no request.
                client(0).sends(format!("2b\r\n{GET}")),
                client(0).ends(),
                client(0).hears_the_end(),
            ],
        ),
        http(
            "backend_that_writes_past_its_answer",
            [
                asks(client(0), backend(0)),
                vec![
                    backend(0).sends(format!("{}fineHTTP/1.1 200 OK\r\n", ok(4))),
                    client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                    client(0).hears("fine"),
                    backend(0).hears_a_close(),
                ],
                next(),
            ]
            .concat(),
        )
        .ends_with_counts(&[("served backend.unsolicited_data", 1)]),
        http(
            "idle_backend_that_speaks",
            [
                exchange(client(0), backend(0)),
                vec![
                    backend(0).sends("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nevil"),
                    backend(0).hears_a_close(),
                ],
                next(),
            ]
            .concat(),
        )
        .ends_with_counts(&[
            ("served backend.unsolicited_data", 1),
            ("backend.pool.evicted", 2),
            ("backend.pool.evicted.unusable", 1),
            ("backend.pool.evicted.ordered", 1),
        ]),
        http(
            "idle_backend_that_ends",
            [
                exchange(client(0), backend(0)),
                vec![backend(0).ends(), backend(0).hears_the_end()],
                next(),
            ]
            .concat(),
        )
        .ends_with_counts(HUNG_UP),
        http(
            "idle_backend_that_resets",
            [
                exchange(client(0), backend(0)),
                vec![backend(0).resets(), wait(A_MOMENT)],
                next(),
            ]
            .concat(),
        )
        .ends_with_counts(HUNG_UP),
    ]
}

/// A kept connection that fails under a request.
fn sent_again() -> Vec<Conversation> {
    let kept = |steps| [exchange(client(0), backend(0)), steps].concat();
    let refused = || is_told(client(0), "HTTP/1.1 502 Bad Gateway\r\n");
    vec![
        http(
            "kept_connection_that_ends_under_a_request",
            [
                kept(asks(client(0), backend(0))),
                vec![
                    backend(0).ends(),
                    backend(1).hears_head("GET / HTTP/1.1\r\n"),
                ],
                answers(backend(1), client(0)),
            ]
            .concat(),
        )
        .is_logged(&["GET served / 200", "GET served / 200"])
        .ends_with_counts(&[("served backend.retry.stale_upstream", 1)]),
        // Whether the worker sees the end or the request first, the next backend answers it. The
        // conversations `idle_backend_that_ends` and `kept_connection_that_ends_under_a_request`
        // each have one of the two orders.
        http(
            "kept_connection_that_ends_as_the_request_leaves",
            [
                kept(vec![
                    backend(0).ends(),
                    client(0).sends(GET),
                    backend(1).hears_head("GET / HTTP/1.1\r\n"),
                ]),
                answers(backend(1), client(0)),
                vec![backend(0).hears_a_head_at_most("GET / HTTP/1.1\r\n")],
            ]
            .concat(),
        ),
        http(
            "kept_connection_that_ends_behind_a_byte",
            [
                kept(asks(client(0), backend(0))),
                vec![backend(0).sends("H"), wait(A_MOMENT), backend(0).ends()],
                refused(),
            ]
            .concat(),
        ),
        http(
            "kept_connection_that_ends_under_a_post",
            [
                kept(vec![
                    client(0).sends("POST / HTTP/1.1\r\nHost: served\r\nContent-Length: 0\r\n\r\n"),
                    backend(0).hears_head("POST / HTTP/1.1\r\n"),
                    backend(0).ends(),
                ]),
                refused(),
            ]
            .concat(),
        ),
        http(
            "new_connection_that_ends_under_a_request",
            [
                asks(client(0), backend(0)),
                vec![backend(0).ends()],
                refused(),
            ]
            .concat(),
        ),
        http(
            "new_connection_that_is_reset_under_a_request",
            [
                asks(client(0), backend(0)),
                vec![backend(0).resets()],
                refused(),
            ]
            .concat(),
        ),
        http(
            "request_with_a_body_that_is_sent_again",
            [
                kept(vec![
                    client(0)
                        .sends("PUT / HTTP/1.1\r\nHost: served\r\nContent-Length: 5\r\n\r\nhello"),
                    backend(0).hears_head("PUT / HTTP/1.1\r\n"),
                    backend(0).hears("hello"),
                    backend(0).ends(),
                    backend(1).hears_head("PUT / HTTP/1.1\r\n"),
                    backend(1).hears("hello"),
                ]),
                answers(backend(1), client(0)),
            ]
            .concat(),
        ),
    ]
}
