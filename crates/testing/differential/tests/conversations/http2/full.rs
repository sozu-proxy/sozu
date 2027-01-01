//! What comes while a client leaves an answer in its socket, or behind its window.

use sozu_differential::{
    Conversation,
    conversation::{Step, backend, both, client, http2, https2, soft_stop, speech, wait},
};
use sozu_sim::peer::{Chat, http2::Style};

use super::{ANY_STREAM, NO_ERROR, answers, asks, data, exchange, small, writes};
use crate::{A_MOMENT, ok};

/// More than what the sockets hold.
const LARGE: usize = 800_000;

/// A client whose windows are open asks, and `meanwhile` happens before it reads a byte of the
/// answer.
fn behind_a_large_answer(meanwhile: Vec<Step>) -> Vec<Step> {
    meanwhile_it_says(backend(0).on(1).ends_with(speech(LARGE)), meanwhile)
}

/// The same for this `body`.
fn meanwhile_it_says(body: Step, meanwhile: Vec<Step>) -> Vec<Step> {
    let (its, theirs) = (client(0).on(1), backend(0).on(1));
    [
        vec![client(0).speaks(small(LARGE as u32), Style::default())],
        asks(its, theirs),
        vec![
            client(0).opens(LARGE as u32),
            theirs.answers_with("200", &[], false),
            its.hears_head("HTTP/2 200"),
            both(vec![body], [vec![wait(A_MOMENT)], meanwhile].concat()),
        ],
    ]
    .concat()
}

/// It reads all of it.
fn reads_it() -> Vec<Step> {
    vec![
        client(0).on(1).hears(speech(LARGE)),
        client(0).on(1).hears_the_end(),
    ]
}

pub fn all() -> Vec<Conversation> {
    let its = client(0).on(1);
    vec![
        // Each acknowledgement comes behind the frame that the socket cut.
        http2(
            "frames_behind_a_large_answer",
            [
                behind_a_large_answer(
                    [
                        vec![
                            client(0).chats(Chat::Ping),
                            client(0).chats(Chat::Window(LARGE as u32 + 1)),
                            client(0).chats(Chat::Ping),
                        ],
                        reads_it(),
                        vec![client(0).is_read()],
                    ]
                    .concat(),
                ),
                exchange(client(0).on(3), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // The backend has left behind its answer, and its client changes its windows.
        http2(
            "settings_behind_a_large_answer",
            vec![
                client(0).speaks(small(LARGE as u32), Style::default()),
                its.asks("GET /"),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                client(0).opens(LARGE as u32),
                both(
                    vec![
                        backend(0).sends([ok(LARGE).as_bytes(), &speech(LARGE)].concat()),
                        backend(0).ends(),
                    ],
                    [
                        vec![
                            its.hears_head("HTTP/2 200"),
                            wait(A_MOMENT),
                            client(0).chats(Chat::Window(LARGE as u32 + 1)),
                        ],
                        reads_it(),
                    ]
                    .concat(),
                ),
            ],
        ),
        https2(
            "client_goes_away_inside_a_large_answer",
            behind_a_large_answer(
                [
                    vec![client(0).goes_away(0, NO_ERROR)],
                    reads_it(),
                    vec![
                        client(0).hears_go_away(1, NO_ERROR),
                        client(0).hears_the_end(),
                        client(0).ends(),
                    ],
                    exchange(client(1).on(1), backend(0).on(3)),
                ]
                .concat(),
            ),
        )
        .served_in_http2(),
        // How much of the answer comes before depends on who is faster.
        http2(
            "mistake_inside_a_large_answer",
            [
                meanwhile_it_says(
                    backend(0).on(1).sends_until_a_close(speech(LARGE)),
                    vec![
                        writes(client(0), data(0, 0, b"lost")),
                        wait(A_MOMENT),
                        client(0).hears_anything(),
                    ],
                ),
                vec![backend(0).hears_anything()],
            ]
            .concat(),
        )
        .served_in_http2(),
        https2(
            "client_resets_inside_an_answer",
            [
                asks(its, backend(0).on(1)),
                vec![
                    backend(0).on(1).answers_with("200", &[], false),
                    its.hears_head("HTTP/2 200"),
                    client(0).is_read(),
                    backend(0).on(1).sends(speech(60_000)),
                    wait(A_MOMENT),
                    client(0).resets(),
                    backend(0).hears_anything(),
                ],
                exchange(client(1).on(1), backend(1).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        https2(
            "large_answer_of_a_worker_that_stops",
            behind_a_large_answer(vec![soft_stop(
                [
                    reads_it(),
                    vec![
                        client(0).hears_go_away(ANY_STREAM, NO_ERROR),
                        client(0).hears_go_away(1, NO_ERROR),
                        client(0).hears_the_end(),
                        backend(0).hears_a_close(),
                    ],
                ]
                .concat(),
            )]),
        )
        .waits_for_a_deadline()
        .served_in_http2(),
        http2(
            "client_ends_inside_the_answer_of_a_worker_that_stops",
            behind_a_large_answer(vec![soft_stop(
                [
                    vec![wait(A_MOMENT), client(0).ends(), wait(A_MOMENT)],
                    reads_it(),
                    vec![
                        client(0).hears_go_away(ANY_STREAM, NO_ERROR),
                        client(0).hears_go_away(1, NO_ERROR),
                        client(0).hears_the_end(),
                        backend(0).hears_a_close(),
                    ],
                ]
                .concat(),
            )]),
        )
        .served_in_http2(),
        incremental(),
    ]
}

/// Two answers wait whole for the window of their client, which wants a piece of each in turn.
fn incremental() -> Conversation {
    // Less than a buffer: more of the first would keep the second behind it, in the connection
    // that they share.
    const PART: usize = 12_000;
    let asks_for_a_part = |stream: u32, theirs: u32| {
        vec![
            client(0)
                .on(stream)
                .asks_with("GET /", &[("priority", "u=3, i")], true),
            backend(0).on(theirs).hears_head("GET /"),
            backend(0).on(theirs).hears_the_end(),
            backend(0).on(theirs).answers_with("200", &[], false),
            client(0).on(stream).hears_head("HTTP/2 200"),
            backend(0).on(theirs).ends_with(speech(PART)),
        ]
    };
    let hears = |stream: u32| {
        vec![
            client(0).on(stream).hears(speech(PART)),
            client(0).on(stream).hears_the_end(),
        ]
    };
    http2(
        "answers_that_come_in_turn",
        [
            vec![client(0).speaks(small(0), Style::default())],
            asks_for_a_part(1, 1),
            asks_for_a_part(3, 3),
            vec![
                client(0).hears_nothing_for(A_MOMENT),
                client(0).chats(Chat::Window(PART as u32)),
            ],
            hears(1),
            hears(3),
            // One alone.
            asks(client(0).on(5), backend(0).on(5)),
            answers(backend(0).on(5), client(0).on(5), &speech(PART)),
        ]
        .concat(),
    )
    .served_in_http2()
}
