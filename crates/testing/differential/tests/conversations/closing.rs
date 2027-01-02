//! How connections end, and what the deadlines do: `508-http1-timeouts.toml`.

use sozu_command_lib::proto::command::request::RequestType;
use sozu_differential::{
    Conversation,
    conversation::{backend, both, client, http, proxy_header, speech, wait},
};

use crate::{
    A_MOMENT, GET, POST_CHUNKED, SECOND, answers, asks, exchange, is_told, local_proxy_header, ok,
    still_serves, upgrades,
};

pub fn all() -> Vec<Conversation> {
    [deadlines(), cuts(), departures()].concat()
}

fn deadlines() -> Vec<Conversation> {
    let asking = |steps| [asks(client(0), backend(0)), steps].concat();
    vec![
        http(
            "client_that_sends_nothing",
            [
                vec![client(0).connects(), client(0).hears_nothing_for(SECOND)],
                is_told(client(0), "HTTP/1.1 408 Request Timeout\r\n"),
            ]
            .concat(),
        )
        .within(60, 30, 2)
        .is_logged(&["because client_timeout"])
        .ends_with_counts(&[("http.requests", 0)]),
        // It counts as one that refused the connection, so the cluster has no backend left.
        http(
            "backend_that_never_accepts",
            [
                vec![
                    client(0).sends(GET.replace("served", "refused-0")),
                    client(0).hears_nothing_for(SECOND),
                ],
                is_told(client(0), "HTTP/1.1 503 Service Unavailable\r\n"),
            ]
            .concat(),
        )
        .waits_for_a_deadline()
        .where_the_worker(|order| {
            if let RequestType::AddHttpListener(listener) = order {
                listener.connect_timeout = 2;
            }
        })
        .where_a_host_never_accepts(),
        http(
            "client_that_sends_half_a_head",
            [
                vec![
                    client(0).sends(&GET[..20]),
                    client(0).hears_nothing_for(SECOND),
                ],
                vec![
                    client(0).hears_head("HTTP/1.1 408 Request Timeout\r\n"),
                    client(0).sends(&GET[20..]),
                    client(0).ends(),
                    client(0).hears_a_page(),
                ],
            ]
            .concat(),
        )
        .within(60, 30, 2),
        http(
            "backend_that_says_nothing",
            [
                asking(vec![client(0).hears_nothing_for(SECOND)]),
                is_told(client(0), "HTTP/1.1 504 Gateway Timeout\r\n"),
                vec![backend(0).hears_the_end()],
                still_serves(1),
            ]
            .concat(),
        )
        .within(60, 2, 10),
        http(
            "backend_that_answers_too_late",
            [
                asking(vec![]),
                is_told(client(0), "HTTP/1.1 504 Gateway Timeout\r\n"),
                vec![backend(0).hears_the_end(), backend(0).sends(ok(4) + "late")],
                still_serves(1),
            ]
            .concat(),
        )
        .within(60, 1, 10),
        http(
            "back_timeout_between_two_requests",
            [
                exchange(client(0), backend(0)),
                vec![wait(2 * SECOND), backend(0).hears_the_end()],
                exchange(client(0), backend(1)),
            ]
            .concat(),
        )
        .ends_with_counts(&[
            ("backend.pool.evicted", 2),
            ("backend.pool.evicted.expired", 1),
            ("backend.pool.evicted.ordered", 1),
        ])
        .within(60, 1, 10),
        http(
            "client_slower_than_the_back_timeout",
            asking(vec![both(
                vec![backend(0).sends([ok(800_000).as_bytes(), &speech(800_000)].concat())],
                vec![
                    client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                    wait(2 * SECOND),
                    client(0).hears(speech(800_000)),
                ],
            )]),
        )
        .within(60, 1, 10),
        http(
            "backend_slower_than_the_front_timeout",
            asking(vec![
                backend(0).sends(ok(9) + "fine"),
                client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                client(0).hears("fine"),
                wait(2 * SECOND),
                backend(0).sends(" wine"),
                client(0).hears(" wine"),
            ]),
        )
        .within(1, 30, 10),
        http(
            "front_timeout_before_any_answer",
            [
                asking(vec![]),
                is_told(client(0), "HTTP/1.1 504 Gateway Timeout\r\n"),
                vec![backend(0).hears_the_end()],
            ]
            .concat(),
        )
        .within(1, 30, 10),
        http(
            "client_that_stops_reading",
            asking(vec![
                backend(0).sends(ok(50_000_000)),
                client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                backend(0).sends_until_a_close(64 * 1024),
                backend(0).hears_a_close(),
                client(0).hears_anything(),
            ]),
        )
        .within(1, 30, 10),
    ]
}

/// A backend ends before its answer does.
fn cuts() -> Vec<Conversation> {
    let asking = |steps| [asks(client(0), backend(0)), steps].concat();
    let is_answered = || client(0).hears_head("HTTP/1.1 200 OK\r\n");
    vec![
        http(
            "answer_with_a_length_cut",
            asking(vec![
                backend(0).sends(ok(100) + "the start"),
                is_answered(),
                client(0).hears("the start"),
                backend(0).ends(),
                client(0).hears_the_end(),
            ]),
        ),
        http(
            "answer_in_chunks_cut",
            asking(vec![
                backend(0)
                    .sends("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nfine\r\n"),
                is_answered(),
                client(0).hears("4\r\nfine\r\n"),
                backend(0).ends(),
                client(0).hears_the_end(),
            ]),
        ),
        http(
            "backend_that_ends_behind_a_continue",
            [
                asking(vec![
                    backend(0).sends("HTTP/1.1 100 Continue\r\n\r\n"),
                    client(0).hears_head("HTTP/1.1 100 Continue\r\n"),
                    backend(0).ends(),
                ]),
                is_told(client(0), "HTTP/1.1 502 Bad Gateway\r\n"),
            ]
            .concat(),
        ),
        http(
            "end_that_comes_with_the_last_bytes",
            asking(vec![both(
                vec![
                    backend(0).sends("HTTP/1.1 200 OK\r\n\r\n"),
                    backend(0).sends(speech(100_000)),
                    backend(0).ends(),
                ],
                vec![
                    is_answered(),
                    client(0).hears(speech(100_000)),
                    client(0).hears_the_end(),
                    backend(0).hears_the_end(),
                ],
            )]),
        ),
        http(
            "backend_that_ends_while_its_client_reads",
            asking(vec![both(
                vec![
                    backend(0).sends(ok(400_000)),
                    backend(0).sends(speech(400_000)),
                    backend(0).ends(),
                ],
                vec![
                    is_answered(),
                    wait(A_MOMENT),
                    client(0).hears(speech(400_000)),
                ],
            )]),
        ),
        http(
            "backend_that_resets_in_its_answer",
            asking(vec![
                backend(0).sends(ok(100) + "the start"),
                is_answered(),
                client(0).hears("the start"),
                backend(0).resets(),
                client(0).hears_a_close(),
            ]),
        ),
    ]
}

/// A client leaves.
fn departures() -> Vec<Conversation> {
    let asking = |steps| [asks(client(0), backend(0)), steps].concat();
    vec![
        http(
            "client_that_ends_behind_its_request",
            [
                asking(vec![client(0).ends(), wait(A_MOMENT)]),
                answers(backend(0), client(0)),
                vec![client(0).hears_the_end()],
                still_serves(0),
            ]
            .concat(),
        ),
        http(
            "backend_that_ends_before_its_session_is_a_zombie",
            [
                exchange(client(0), backend(0)),
                vec![backend(0).ends(), client(0).hears_the_end()],
                still_serves(1),
            ]
            .concat(),
        )
        .where_zombies_last(1),
        http(
            "client_that_resets_behind_its_request",
            [
                asking(vec![client(0).resets(), backend(0).hears_the_end()]),
                still_serves(1),
            ]
            .concat(),
        ),
        http(
            "client_that_resets_in_its_answer",
            [
                asking(vec![
                    backend(0).sends(ok(100) + "the start"),
                    client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                    client(0).hears("the start"),
                    client(0).resets(),
                    backend(0).hears_the_end(),
                ]),
                still_serves(1),
            ]
            .concat(),
        ),
        http(
            "client_that_resets_in_its_request",
            [
                vec![
                    client(0).sends(format!("{POST_CHUNKED}5\r\nhello\r\n")),
                    backend(0).hears_head("POST / HTTP/1.1\r\n"),
                    backend(0).hears("5\r\nhello\r\n"),
                    client(0).resets(),
                    backend(0).hears_the_end(),
                ],
                still_serves(1),
            ]
            .concat(),
        ),
        http(
            "clients_that_connect_and_leave",
            [
                (0..5)
                    .flat_map(|n| {
                        [
                            client(n).connects(),
                            client(n).ends(),
                            client(n).hears_the_end(),
                        ]
                    })
                    .collect(),
                vec![
                    client(5).connects(),
                    client(6).connects(),
                    wait(A_MOMENT),
                    client(6).resets(),
                ],
                still_serves(0),
            ]
            .concat(),
        ),
        http(
            "local_proxy_header_that_leaves",
            vec![
                client(0).sends(local_proxy_header()),
                client(0).ends(),
                client(0).hears_the_end(),
                client(1).sends([proxy_header(), GET.as_bytes().to_vec()].concat()),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                backend(0).sends(ok(4) + "fine"),
                client(1).hears_head("HTTP/1.1 200 OK\r\n"),
                client(1).hears("fine"),
            ],
        )
        .where_the_worker(upgrades::expects_a_proxy_header),
        // The worker reads on for a while behind its answer, not for ever.
        http(
            "client_that_uploads_for_ever",
            vec![
                client(0).sends(format!(
                    "POST / HTTP/1.1\r\nHost: served\r\nContent-Length: {}\r\n\r\nhello",
                    usize::MAX / 2
                )),
                backend(0).hears_head("POST / HTTP/1.1\r\n"),
                backend(0).hears("hello"),
                backend(0).sends("HTTP/1.1 413 Content Too Large\r\nContent-Length: 2\r\n\r\nno"),
                client(0).hears_head("HTTP/1.1 413 "),
                client(0).hears("no"),
                client(0).sends_until_a_close(10),
                client(0).hears_a_close(),
            ],
        )
        .within(60, 30, 2),
        http(
            "client_that_uploads_behind_its_answer",
            vec![
                client(0)
                    .sends("POST / HTTP/1.1\r\nHost: served\r\nContent-Length: 1000\r\n\r\nhello"),
                backend(0).hears_head("POST / HTTP/1.1\r\n"),
                backend(0).hears("hello"),
                backend(0).sends("HTTP/1.1 413 Content Too Large\r\nContent-Length: 2\r\n\r\nno"),
                client(0).hears_head("HTTP/1.1 413 "),
                client(0).hears("no"),
                // The worker has ended its stream, and reads on until the client does.
                client(0).hears_the_end(),
                client(0).sends(&speech(995)[..500]),
                wait(A_MOMENT),
                client(0).sends(&speech(995)[500..]),
                client(0).ends(),
            ],
        )
        .is_logged(&["POST served / 413"])
        .ends_with_counts(&[("http.requests", 1), ("http.close.request_incomplete", 1)]),
    ]
}
