//! The connections that Sōzu opens in HTTP/2, and shares.

use sozu_differential::{
    Conversation,
    conversation::{backend, both, client, http, http2, https2, speech, wait},
};
use sozu_sim::peer::{
    Chat,
    http2::{Settings, Style},
};

use super::{
    ANY_STREAM, CANCEL, INTERNAL_ERROR, NO_ERROR, REFUSED_STREAM, answers, asks,
    asks_the_other_host, exchange, small,
};
use crate::{A_MOMENT, GET, SECOND, is_told, ok};

pub fn all() -> Vec<Conversation> {
    let (first, second) = (client(0).on(1), client(0).on(3));
    // `client(0)`, over HTTP/1.1, has an answer of the stream `stream`.
    let asks_in_http1 = |stream: u32| {
        let theirs = backend(0).on(stream);
        vec![
            client(0).sends(GET),
            theirs.hears_head("GET /"),
            theirs.hears_the_end(),
            theirs.answers_with("200", &[("content-length", "4")], false),
            theirs.ends_with("fine"),
            client(0).hears_head("HTTP/1.1 200 FromH2\r\n"),
            client(0).hears("fine"),
        ]
    };
    // The stream `stream` has its answer from the connection `number`, over HTTP/1.1.
    let has_from_http1 = |stream: u32, number: usize| {
        let (its, theirs) = (client(0).on(stream), backend(number));
        vec![
            its.asks("GET /"),
            theirs.hears_head("GET / HTTP/1.1\r\n"),
            theirs.sends(ok(4) + "fine"),
            its.hears_head("HTTP/2 200"),
            its.hears("fine"),
            its.hears_the_end(),
        ]
    };
    vec![
        http2(
            "idle_backend_that_speaks_behind_http2",
            [
                has_from_http1(1, 0),
                vec![backend(0).sends(ok(4) + "evil"), backend(0).hears_a_close()],
                has_from_http1(3, 1),
            ]
            .concat(),
        ),
        // Three requests come before its settings, and one of them leaves.
        http2(
            "settings_of_a_backend_that_come_late",
            [
                vec![
                    first.asks("GET /"),
                    second.asks("GET /"),
                    client(0).on(5).asks("GET /"),
                    client(0).is_read(),
                    wait(A_MOMENT),
                    second.resets(CANCEL),
                    client(0).is_read(),
                    wait(A_MOMENT),
                    backend(0).on(1).hears_head("GET /"),
                    backend(0).on(1).hears_the_end(),
                    backend(0).on(5).hears_head("GET /"),
                    backend(0).on(5).hears_the_end(),
                ],
                answers(backend(0).on(5), client(0).on(5), b"last"),
                answers(backend(0).on(1), first, b"first"),
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "backends_that_leave_at_once",
            [
                asks(first, backend(0).on(1)),
                vec![
                    asks_the_other_host(second),
                    backend(1).on(1).hears_head("GET /"),
                    backend(1).on(1).hears_the_end(),
                    both(vec![backend(0).ends()], vec![backend(1).ends()]),
                    first.hears_head("HTTP/2 502"),
                    first.hears_a_page(),
                    second.hears_head("HTTP/2 502"),
                    second.hears_a_page(),
                ],
                exchange(client(0).on(5), backend(2).on(1)),
            ]
            .concat(),
        )
        .served_in_http2()
        .where_every_host_is_served(),
        http(
            "requests_of_http1_on_one_connection",
            [asks_in_http1(1), asks_in_http1(3), asks_in_http1(5)].concat(),
        )
        .served_in_http2(),
        // No second stream goes to a backend that takes one at a time.
        http2(
            "backend_that_takes_one_stream",
            [
                vec![first.asks("GET /")],
                vec![
                    backend(0).speaks(
                        Settings {
                            max_concurrent_streams: 1,
                            ..Settings::default()
                        },
                        Style::default(),
                    ),
                    backend(0).on(1).hears_head("GET /"),
                    backend(0).on(1).hears_the_end(),
                    backend(0).is_read(),
                ],
                asks(second, backend(1).on(1)),
                answers(backend(1).on(1), second, b"second"),
                answers(backend(0).on(1), first, b"first"),
            ]
            .concat(),
        )
        .served_in_http2(),
        // It reads no more of an upload that it has answered.
        http2(
            "backend_leaves_inside_an_upload",
            [
                vec![
                    first.asks_with("POST /", &[], false),
                    first.sends("half"),
                    backend(0).on(1).hears_head("POST /"),
                    backend(0).on(1).hears("half"),
                    backend(0).chats(Chat::Window(100_000)),
                    backend(0).on(1).answers("413"),
                    backend(0).is_read(),
                    backend(0).ends(),
                    first.hears_head("HTTP/2 413"),
                    first.hears_the_end(),
                    // Until the worker knows that it left, what its client sends still goes
                    // there, and a request that went there is not sent again.
                    backend(0).hears_a_close(),
                    first.sends("more"),
                    client(0).is_read(),
                ],
                exchange(second, backend(1).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // Its last answer ends the connection, and the next request has another.
        https2(
            "backend_goes_away_behind_its_answers",
            [
                asks(first, backend(0).on(1)),
                vec![
                    backend(0).goes_away(ANY_STREAM, NO_ERROR),
                    backend(0).is_read(),
                ],
                asks(second, backend(1).on(1)),
                answers(backend(0).on(1), first, b"first"),
                vec![backend(0).hears_a_close()],
                answers(backend(1).on(1), second, b"second"),
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "backend_goes_away_before_a_request",
            [
                asks(first, backend(0).on(1)),
                asks(second, backend(0).on(3)),
                vec![
                    backend(0).goes_away(1, NO_ERROR),
                    second.hears_a_reset(REFUSED_STREAM),
                ],
                answers(backend(0).on(1), first, b"first"),
                vec![backend(0).hears_a_close()],
                exchange(client(0).on(5), backend(1).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "backend_resets_a_stream",
            [
                asks(first, backend(0).on(1)),
                asks(second, backend(0).on(3)),
                vec![
                    backend(0).on(1).answers_with("200", &[], false),
                    backend(0).on(1).sends("half"),
                    first.hears_head("HTTP/2 200"),
                    first.hears("half"),
                    backend(0).on(1).resets(INTERNAL_ERROR),
                    first.hears_a_reset(INTERNAL_ERROR),
                ],
                answers(backend(0).on(3), second, b"second"),
            ]
            .concat(),
        )
        .served_in_http2(),
        // One answer that never started, and one in its middle.
        https2(
            "backend_leaves_its_streams",
            [
                asks(first, backend(0).on(1)),
                asks(second, backend(0).on(3)),
                vec![
                    backend(0).on(1).answers_with("200", &[], false),
                    backend(0).on(1).sends("half"),
                    first.hears_head("HTTP/2 200"),
                    first.hears("half"),
                    backend(0).ends(),
                    first.hears_a_reset(INTERNAL_ERROR),
                    second.hears_head("HTTP/2 502"),
                    second.hears_a_page(),
                ],
                exchange(client(0).on(5), backend(1).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // The client takes its answer long after the backend left.
        https2(
            "slow_client_of_a_backend_that_left",
            [
                asks(first, backend(0).on(1)),
                vec![
                    backend(0).on(1).answers_with("200", &[], false),
                    backend(0).on(1).ends_with(speech(SOME)),
                    backend(0).ends(),
                    wait(SECOND),
                    first.hears_head("HTTP/2 200"),
                    first.hears(speech(SOME)),
                    first.hears_the_end(),
                    backend(0).hears_anything(),
                ],
            ]
            .concat(),
        )
        .served_in_http2(),
        // The end of the answer is in the socket of a backend that is gone, and the worker has
        // no room for it until the client opens its window.
        http2(
            "window_that_opens_once_the_backend_left",
            [
                vec![client(0).speaks(small(1_000), Style::default())],
                asks(first, backend(0).on(1)),
                vec![
                    backend(0).on(1).answers_with("200", &[], false),
                    backend(0).on(1).ends_with(speech(20_000)),
                    backend(0).ends(),
                    first.hears_head("HTTP/2 200"),
                    first.hears(&speech(20_000)[..1_000]),
                    wait(A_MOMENT),
                    first.opens(20_000),
                    first.hears(&speech(20_000)[1_000..]),
                    first.hears_the_end(),
                    backend(0).hears_the_end(),
                ],
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "backend_gone_between_two_requests",
            [
                exchange(first, backend(0).on(1)),
                vec![backend(0).ends(), backend(0).hears_a_close()],
                exchange(second, backend(1).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        http(
            "answer_of_http2_that_is_cut_for_http1",
            vec![
                client(0).sends(GET),
                backend(0).on(1).hears_head("GET /"),
                backend(0).on(1).hears_the_end(),
                backend(0)
                    .on(1)
                    .answers_with("200", &[("content-length", "9")], false),
                backend(0).on(1).sends("half"),
                client(0).hears_head("HTTP/1.1 200 FromH2\r\n"),
                client(0).hears("half"),
                backend(0).ends(),
                client(0).hears_a_close(),
            ],
        )
        .served_in_http2(),
        http(
            "backend_goes_away_from_http1",
            [
                vec![
                    client(0).sends(GET),
                    backend(0).on(1).hears_head("GET /"),
                    backend(0).on(1).hears_the_end(),
                    backend(0).goes_away(0, NO_ERROR),
                ],
                is_told(client(0), "HTTP/1.1 503 Service Unavailable\r\n"),
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "answer_in_many_small_frames",
            [
                asks(first, backend(0).on(1)),
                vec![
                    backend(0).on(1).answers_with("200", &[], false),
                    first.hears_head("HTTP/2 200"),
                ],
                (0..40).map(|_| backend(0).on(1).sends("a piece")).collect(),
                vec![
                    backend(0).on(1).ends_with(""),
                    backend(0).ends(),
                    first.hears("a piece".repeat(40)),
                    first.hears_the_end(),
                    client(0).hears_nothing_for(A_MOMENT),
                ],
            ]
            .concat(),
        )
        .served_in_http2(),
    ]
}

/// What fits in the first window of a stream.
const SOME: usize = 60_000;
