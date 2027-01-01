//! HTTP/1 messages, where how their bytes come matters: `500` to `504` and `506`.

use sozu_differential::{
    Conversation,
    conversation::{backend, both, client, http, proxy_header, speech, wait},
};

use crate::{
    A_MOMENT, GET, POST_CHUNKED, answers, asks, exchange, is_told, local_proxy_header, ok,
    still_serves, upgrades,
};

/// The head of a request whose body, of five bytes, waits for a `100 Continue`.
const EXPECTS: &str = "POST / HTTP/1.1\r\nHost: served\r\nContent-Length: 5\r\n\
                       Expect: 100-continue\r\n\r\n";

pub fn all() -> Vec<Conversation> {
    [requests(), responses(), bodies()].concat()
}

fn requests() -> Vec<Conversation> {
    vec![
        http(
            "request_head_in_pieces",
            [
                vec![
                    client(0).sends_by(3, GET),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                ],
                answers(backend(0), client(0)),
            ]
            .concat(),
        ),
        // The page quotes the refused line as far as it came, so nothing follows the byte at
        // fault.
        http(
            "request_line_malformed",
            [
                vec![client(0).sends("GET\r")],
                is_told(client(0), "HTTP/1.1 400 Bad Request\r\n"),
                still_serves(0),
            ]
            .concat(),
        )
        .is_logged(&[": - - - 400", "GET served / 200"])
        .ends_with_counts(&[("http.frontend_parse_errors", 1), ("http.requests", 1)]),
        http(
            "request_malformed_once_forwarded",
            [
                vec![
                    client(0).sends(POST_CHUNKED),
                    backend(0).hears_head("POST / HTTP/1.1\r\n"),
                    client(0).sends("this is no size\r\n"),
                ],
                is_told(client(0), "HTTP/1.1 400 Bad Request\r\n"),
                vec![backend(0).hears_the_end()],
                still_serves(1),
            ]
            .concat(),
        ),
        http(
            "request_malformed_behind_its_answer",
            vec![
                client(0).sends(POST_CHUNKED),
                backend(0).hears_head("POST / HTTP/1.1\r\n"),
                backend(0).sends(ok(1_000) + "the start"),
                client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                client(0).hears("the start"),
                client(0).sends("this is no size\r\n"),
                client(0).hears_a_close(),
                backend(0).hears_a_close(),
            ],
        ),
        http(
            "request_behind_a_proxy_header",
            [
                vec![
                    client(0).sends_by(11, [proxy_header(), GET.as_bytes().to_vec()].concat()),
                    backend(0).hears_head_with(
                        "GET / HTTP/1.1\r\n",
                        &["X-Forwarded-For: 198.51.100.7"],
                        &[],
                    ),
                ],
                answers(backend(0), client(0)),
            ]
            .concat(),
        )
        .where_the_worker(upgrades::expects_a_proxy_header),
        // The proxy in front speaks for itself: such a connection is a health check, and an
        // HTTP listener serves no request on it.
        http(
            "request_behind_a_local_proxy_header",
            vec![
                client(0).sends([local_proxy_header(), GET.as_bytes().to_vec()].concat()),
                client(0).hears_a_close(),
            ],
        )
        .where_the_worker(upgrades::expects_a_proxy_header),
        http(
            "request_head_too_large",
            vec![
                client(0).sends(format!("GET / HTTP/1.1\r\nX: {}", "x".repeat(17_000))),
                client(0).hears_head("HTTP/1.1 413 "),
                client(0).hears_a_page(),
            ],
        ),
        http(
            "answer_head_too_large",
            [
                asks(client(0), backend(0)),
                vec![backend(0).sends(format!("HTTP/1.1 200 OK\r\nX: {}", "x".repeat(17_000)))],
                is_told(client(0), "HTTP/1.1 507 "),
            ]
            .concat(),
        ),
        http(
            "requests_pipelined_to_two_clusters",
            [
                vec![
                    client(0).sends(format!("{GET}GET / HTTP/1.1\r\nHost: unknown\r\n\r\n")),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                ],
                answers(backend(0), client(0)),
                is_told(client(0), "HTTP/1.1 404 Not Found\r\n"),
            ]
            .concat(),
        ),
        http(
            "trailers_that_come_late",
            [
                vec![
                    client(0).sends(format!("{POST_CHUNKED}5\r\nhello\r\n0\r\nX-Checksum: 1")),
                    wait(A_MOMENT),
                    client(0).sends("2\r\nX-Forwarded-For: 6.6.6.6\r\n"),
                    wait(A_MOMENT),
                    client(0).sends("X-Last: yes\r\n\r\n"),
                    backend(0).hears_head("POST / HTTP/1.1\r\n"),
                    backend(0).hears("5\r\nhello\r\n0\r\nX-Checksum: 12\r\nX-Last: yes\r\n\r\n"),
                ],
                answers(backend(0), client(0)),
            ]
            .concat(),
        ),
    ]
}

fn responses() -> Vec<Conversation> {
    let hints = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\n";
    let asking = |steps| [asks(client(0), backend(0)), steps].concat();
    let is_answered = || client(0).hears_head("HTTP/1.1 200 OK\r\n");
    // The close ends the answer, and its head says so although the backend does not.
    let is_answered_to_the_close =
        || client(0).hears_head_with("HTTP/1.1 200 OK\r\n", &["Connection: close"], &[]);
    vec![
        http(
            "answer_until_the_end_of_the_stream",
            asking(vec![
                backend(0).sends("HTTP/1.1 200 OK\r\n\r\nhello"),
                is_answered_to_the_close(),
                client(0).hears("hello"),
                backend(0).sends(" again"),
                client(0).hears(" again"),
                backend(0).ends(),
                client(0).hears_the_end(),
            ]),
        ),
        http(
            "answer_in_another_coding",
            asking(vec![
                backend(0).sends("HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\nhello"),
                is_answered_to_the_close(),
                client(0).hears("hello"),
                backend(0).ends(),
                client(0).hears_the_end(),
            ]),
        ),
        http(
            "answer_cut_in_its_head",
            [
                asking(vec![
                    backend(0).sends("HTTP/1.1 200 OK\r\nContent-Le"),
                    wait(A_MOMENT),
                    backend(0).ends(),
                ]),
                is_told(client(0), "HTTP/1.1 502 Bad Gateway\r\n"),
            ]
            .concat(),
        ),
        http(
            "answer_head_in_pieces",
            asking(vec![
                backend(0).sends_by(4, ok(5) + "hello"),
                is_answered(),
                client(0).hears("hello"),
            ]),
        ),
        http(
            "hints_before_the_answer",
            [
                asking(vec![
                    backend(0).sends(hints),
                    client(0).hears_head_with("HTTP/1.1 103 ", &["Link: </a.css>"], &[]),
                ]),
                answers(backend(0), client(0)),
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
        http(
            "hints_with_the_answer",
            asking(vec![
                backend(0).sends(format!("{hints}{hints}{}hello", ok(5))),
                client(0).hears_head("HTTP/1.1 103 "),
                client(0).hears_head("HTTP/1.1 103 "),
                is_answered(),
                client(0).hears("hello"),
            ]),
        ),
        http(
            "hints_with_a_large_answer",
            asking(vec![both(
                vec![
                    backend(0).sends(
                        [hints.as_bytes(), ok(300_000).as_bytes(), &speech(300_000)].concat(),
                    ),
                ],
                vec![
                    wait(A_MOMENT),
                    client(0).hears_head("HTTP/1.1 103 "),
                    wait(A_MOMENT),
                    is_answered(),
                    client(0).hears(speech(300_000)),
                ],
            )]),
        ),
        // The second head fits the buffer of the worker, but not behind the first one.
        http(
            "hints_and_a_head_that_fills_the_buffer",
            asking(vec![
                backend(0).sends(format!(
                    "HTTP/1.1 103 Early Hints\r\nLink: {}\r\n\r\nHTTP/1.1 200 OK\r\nX: ",
                    "a".repeat(4_000)
                )),
                wait(A_MOMENT),
                both(
                    vec![backend(0).sends(format!(
                        "{}\r\nContent-Length: 4\r\n\r\nfine",
                        "b".repeat(14_000)
                    ))],
                    vec![
                        client(0).hears_head("HTTP/1.1 103 "),
                        is_answered(),
                        client(0).hears("fine"),
                    ],
                ),
            ]),
        ),
        http(
            "head_without_a_length",
            [
                vec![
                    client(0).sends("HEAD / HTTP/1.1\r\nHost: served\r\n\r\n"),
                    backend(0).hears_head("HEAD / HTTP/1.1\r\n"),
                    backend(0).sends("HTTP/1.1 200 OK\r\n\r\n"),
                    client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                ],
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
        http(
            "answer_without_a_continue",
            vec![
                client(0).sends(EXPECTS),
                backend(0).hears_head("POST / HTTP/1.1\r\n"),
                backend(0).sends("HTTP/1.1 417 Expectation Failed\r\nContent-Length: 2\r\n\r\nno"),
                client(0).hears_head("HTTP/1.1 417 "),
                client(0).hears("no"),
            ],
        ),
        // The client does not wait, and the backend is late to tell it to go on.
        http(
            "continue_with_the_answer",
            [
                vec![
                    client(0).sends(format!("{EXPECTS}hello")),
                    backend(0).hears_head("POST / HTTP/1.1\r\n"),
                    backend(0).hears("hello"),
                    backend(0).sends(format!("HTTP/1.1 100 Continue\r\n\r\n{}fine", ok(4))),
                    client(0).hears_head("HTTP/1.1 100 Continue\r\n"),
                    is_answered(),
                    client(0).hears("fine"),
                ],
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
        http(
            "head_and_then_a_get",
            [
                vec![
                    client(0).sends("HEAD / HTTP/1.1\r\nHost: served\r\n\r\n"),
                    backend(0).hears_head("HEAD / HTTP/1.1\r\n"),
                    backend(0).sends(ok(1_000)),
                    client(0).hears_head_with(
                        "HTTP/1.1 200 OK\r\n",
                        &["Content-Length: 1000"],
                        &[],
                    ),
                ],
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
    ]
}

fn bodies() -> Vec<Conversation> {
    let post = |length: usize| {
        format!("POST / HTTP/1.1\r\nHost: served\r\nContent-Length: {length}\r\n\r\n")
    };
    let asking = |steps| [asks(client(0), backend(0)), steps].concat();
    const LARGE: usize = 1_000_000;
    vec![
        http(
            "body_in_two_parts",
            [
                vec![
                    client(0).sends(post(10) + "hello"),
                    backend(0).hears_head("POST / HTTP/1.1\r\n"),
                    backend(0).hears("hello"),
                    wait(A_MOMENT),
                    client(0).sends("world"),
                    backend(0).hears("world"),
                ],
                answers(backend(0), client(0)),
            ]
            .concat(),
        ),
        http(
            "body_behind_a_continue",
            [
                vec![
                    client(0).sends(EXPECTS),
                    backend(0).hears_head("POST / HTTP/1.1\r\n"),
                    backend(0).sends("HTTP/1.1 100 Continue\r\n\r\n"),
                    client(0).hears_head("HTTP/1.1 100 Continue\r\n"),
                    // The next request comes with the body, which ends before it.
                    client(0).sends(format!("hello{GET}")),
                    backend(0).hears("hello"),
                ],
                answers(backend(0), client(0)),
                vec![backend(0).hears_head("GET / HTTP/1.1\r\n")],
                answers(backend(0), client(0)),
            ]
            .concat(),
        ),
        http(
            "large_answer",
            asking(vec![
                backend(0).sends(ok(LARGE)),
                client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                backend(0).sends_to(client(0), speech(LARGE)),
            ]),
        )
        .ends_with_counts(&[("http.infinite_loop.error", 0)]),
        http(
            "large_upload",
            [
                vec![
                    client(0).sends(post(LARGE)),
                    backend(0).hears_head("POST / HTTP/1.1\r\n"),
                    client(0).sends_to(backend(0), speech(LARGE)),
                ],
                answers(backend(0), client(0)),
            ]
            .concat(),
        )
        .ends_with_counts(&[("http.infinite_loop.error", 0)]),
        http(
            "client_that_reads_in_bursts",
            asking(vec![both(
                vec![
                    backend(0).sends(ok(600_000)),
                    backend(0).sends(speech(600_000)),
                    backend(0).ends(),
                ],
                vec![
                    client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                    wait(A_MOMENT),
                    client(0).hears(&speech(600_000)[..200_000]),
                    wait(A_MOMENT),
                    client(0).hears(&speech(600_000)[200_000..]),
                ],
            )]),
        ),
        http(
            "backend_that_ends_behind_a_small_answer",
            asking(vec![
                backend(0).sends(ok(5) + "hello"),
                backend(0).ends(),
                client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                client(0).hears("hello"),
            ]),
        ),
        http(
            "answer_cut_behind_a_whole_one",
            [
                asks(client(0), backend(0)),
                vec![client(0).sends(GET), wait(A_MOMENT)],
                answers(backend(0), client(0)),
                vec![
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                    backend(0).sends(ok(1_000) + "the start"),
                    client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                    client(0).hears("the start"),
                    backend(0).ends(),
                    client(0).hears_the_end(),
                ],
            ]
            .concat(),
        ),
    ]
}
