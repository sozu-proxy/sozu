//! What the counters say while a request is there, and once it is over:
//! `536-http-observability.toml`.

use sozu_differential::{
    Conversation,
    conversation::{backend, client, counts, http},
};

use crate::{GET, answers, asks, exchange, is_told, ok, still_serves};

const ACTIVE: &str = "http.active_requests";

pub fn all() -> Vec<Conversation> {
    vec![
        http(
            "request_that_counts_until_its_answer",
            [
                vec![
                    client(0).sends(
                        "POST / HTTP/1.1\r\nHost: served\r\nContent-Length: 4\r\n\
                         Expect: 100-continue\r\n\r\n",
                    ),
                    backend(0).hears_head("POST / HTTP/1.1\r\n"),
                    counts(&[(ACTIVE, 1)]),
                    backend(0).sends("HTTP/1.1 100 Continue\r\n\r\n"),
                    client(0).hears_head("HTTP/1.1 100 Continue\r\n"),
                    counts(&[(ACTIVE, 1)]),
                    client(0).sends("body"),
                    backend(0).hears("body"),
                ],
                answers(backend(0), client(0)),
                vec![counts(&[(ACTIVE, 0)])],
            ]
            .concat(),
        )
        .is_logged(&["POST served / 200"]),
        // The second one waits in the worker for the first answer.
        http(
            "pipelined_requests_that_count_once_each",
            [
                vec![
                    client(0).sends([GET, GET].concat()),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                    counts(&[(ACTIVE, 1)]),
                ],
                answers(backend(0), client(0)),
                vec![
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                    counts(&[(ACTIVE, 1)]),
                ],
                answers(backend(0), client(0)),
            ]
            .concat(),
        )
        .is_logged(&["GET served / 200", "GET served / 200"])
        .ends_with_counts(&[("http.requests", 2)]),
        http(
            "answer_that_is_no_http",
            [
                vec![
                    client(0).sends(GET),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                    backend(0).sends("HTTP/1.1 200 OK\r\nContent-Length: some\r\n\r\n"),
                ],
                is_told(client(0), "HTTP/1.1 502 Bad Gateway\r\n"),
            ]
            .concat(),
        )
        .is_logged(&["GET served / 502"])
        .ends_with_counts(&[("http.backend_parse_errors", 1)]),
        http(
            "last_answer_of_a_backend_cut_short",
            [
                asks(client(0), backend(0)),
                vec![
                    backend(0).sends(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 9\r\n\r\nfine",
                    ),
                    client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                    client(0).hears("fine"),
                    backend(0).ends(),
                    client(0).hears_the_end(),
                ],
            ]
            .concat(),
        )
        .is_logged(&["GET served / 200"])
        .ends_with_counts(&[
            ("h1.backend_eof_before_message_complete", 1),
            ("served http.errors", 1),
        ]),
        http(
            "request_whose_length_is_no_number",
            [
                vec![
                    client(0)
                        .sends("POST / HTTP/1.1\r\nHost: served\r\nContent-Length: some\r\n\r\n"),
                ],
                is_told(client(0), "HTTP/1.1 400 Bad Request\r\n"),
            ]
            .concat(),
        )
        .ends_with_counts(&[("http.frontend_parse_errors", 1), ("http.400.errors", 1)]),
        http(
            "request_of_two_codings",
            [
                vec![client(0).sends(
                    "POST / HTTP/1.1\r\nHost: served\r\nTransfer-Encoding: gzip\r\n\
                     Transfer-Encoding: chunked\r\n\r\n",
                )],
                is_told(client(0), "HTTP/1.1 400 Bad Request\r\n"),
            ]
            .concat(),
        )
        .ends_with_counts(&[("http.frontend.transfer_encoding_smuggling", 1)]),
        http(
            "fields_that_the_worker_trusts",
            vec![
                client(0).sends(
                    "GET / HTTP/1.1\r\nHost: served\r\nX-Forwarded-Proto: https\r\n\
                     X-Forwarded-Port: 1\r\nX-Forwarded-Host: theirs.test\r\n\
                     X-Real-IP: 198.51.100.1\r\nX-Request-Id: mine\r\n\r\n",
                ),
                backend(0).hears_head_with(
                    "GET / HTTP/1.1\r\n",
                    &[
                        "X-Forwarded-Proto: https",
                        "X-Forwarded-Port: 1",
                        "X-Forwarded-Host: theirs.test",
                        "X-Real-IP: 198.51.100.1",
                        "X-Request-Id: mine",
                    ],
                    &[],
                ),
                backend(0).sends(ok(0)),
                client(0).hears_head_with("HTTP/1.1 200 OK\r\n", &["Sozu-Id: ID-0"], &[]),
            ],
        )
        .is_logged(&["request id mine"])
        .ends_with_counts(&[
            ("http.trusting.x_proto", 1),
            ("http.trusting.x_proto.diff", 1),
            ("http.trusting.x_port", 1),
            ("http.trusting.x_port.diff", 1),
            ("http.x_request_id.propagated", 1),
            ("http.x_request_id.generated", 0),
        ]),
        http(
            "client_that_a_worker_forgets_about",
            [
                exchange(client(0), backend(0)),
                vec![client(0).hears_the_end()],
                still_serves(0),
            ]
            .concat(),
        )
        .where_zombies_last(3)
        .ends_with_counts(&[("zombies", 1)]),
    ]
}
