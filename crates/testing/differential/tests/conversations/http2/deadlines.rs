//! The deadlines of a stream, and of its connection.

use sozu_differential::{
    Conversation,
    conversation::{Step, Who, backend, client, http, http2, https2, speech, wait},
};
use sozu_sim::{
    http2::{ACK, PING},
    peer::http2::Style,
};

use super::{
    CANCEL, NO_ERROR, SETTINGS_TIMEOUT, answers, asks, asks_the_other_host, data, exchange,
    messages::preface, resets_idle_streams, small, writes,
};
use crate::{GET, SECOND, is_told, ok};

/// GOAWAY for that reason, with no stream behind it.
fn go_away(code: u32) -> Vec<u8> {
    let mut frame = vec![0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    frame.extend(code.to_be_bytes());
    frame
}

pub fn all() -> Vec<Conversation> {
    let (first, second) = (client(0).on(1), client(0).on(3));
    vec![
        https2(
            "idle_client_in_http2",
            [
                exchange(first, backend(0).on(1)),
                vec![
                    client(0).hears_nothing_for(2 * SECOND),
                    client(0).hears_go_away(1, NO_ERROR),
                    client(0).hears_the_end(),
                ],
                exchange(client(1).on(1), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .within(3, 30, 3),
        https2(
            "silent_backend_in_http2",
            [
                asks(first, backend(0).on(1)),
                vec![
                    client(0).hears_nothing_for(2 * SECOND),
                    first.hears_head("HTTP/2 504"),
                    first.hears_a_page(),
                    // The client says nothing more.
                    backend(0).on(1).hears_a_reset(CANCEL),
                ],
            ]
            .concat(),
        )
        .served_in_http2()
        .within(60, 3, 10),
        http(
            "silent_backend_in_http2_for_http1",
            [
                vec![
                    client(0).sends(GET),
                    backend(0).on(1).hears_head("GET /"),
                    backend(0).on(1).hears_the_end(),
                ],
                is_told(client(0), "HTTP/1.1 504 Gateway Timeout\r\n"),
            ]
            .concat(),
        )
        .served_in_http2()
        .within(60, 3, 10),
        // The other stream says something each second. The worker looks when its client says
        // something too, or at the deadline of the connection.
        http2(
            "idle_stream",
            [
                asks(first, backend(0).on(1)),
                asks(second, backend(0).on(3)),
                vec![
                    backend(0).on(3).answers_with("200", &[], false),
                    second.hears_head("HTTP/2 200"),
                    wait(SECOND),
                    client(0).is_read(),
                    backend(0).on(3).sends("one"),
                    second.hears("one"),
                    wait(SECOND + SECOND / 2),
                    client(0).is_read(),
                    first.hears_a_reset(CANCEL),
                    backend(0).on(1).hears_a_reset(CANCEL),
                    backend(0).on(3).ends_with("two"),
                    second.hears("two"),
                    second.hears_the_end(),
                ],
            ]
            .concat(),
        )
        .served_in_http2()
        .where_the_worker(resets_idle_streams),
        http2(
            "window_that_never_opens",
            [
                vec![client(0).speaks(small(100), Style::default())],
                asks(first, backend(0).on(1)),
                vec![
                    backend(0).on(1).answers_with("200", &[], false),
                    backend(0).on(1).sends(speech(300)),
                    first.hears_head("HTTP/2 200"),
                    first.hears(&speech(300)[..100]),
                    client(0).hears_nothing_for(SECOND),
                    first.hears_a_reset(CANCEL),
                    backend(0).on(1).hears_a_reset(CANCEL),
                ],
                exchange(second, backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .within(3, 30, 10)
        .where_the_worker(resets_idle_streams),
        http2(
            "settings_that_nobody_acknowledges",
            vec![
                client(0).sends(preface()),
                client(0).hears_something(),
                client(0).hears_nothing_for(4 * SECOND),
                client(0).hears(go_away(SETTINGS_TIMEOUT)),
                client(0).hears_a_close(),
            ],
        )
        .waits_for_a_deadline(),
        http2(
            "preface_that_stalls",
            vec![
                client(0).sends(&preface()[..10]),
                client(0).hears_nothing_for(2 * SECOND),
                client(0).hears_a_close(),
            ],
        )
        .within(60, 30, 3),
        https2(
            "late_answer_in_http2",
            [
                asks(first, backend(0).on(1)),
                vec![
                    first.hears_head("HTTP/2 504"),
                    first.hears_a_page(),
                    second.asks("GET /"),
                    backend(0).on(1).hears_a_reset(CANCEL),
                    backend(0).on(3).hears_head("GET /"),
                    backend(0).on(3).hears_the_end(),
                    backend(0).on(1).answers("200"),
                ],
                answers(backend(0).on(3), second, b"second"),
            ]
            .concat(),
        )
        .served_in_http2()
        .within(60, 3, 10),
        http2(
            "idle_connection_that_a_worker_looks_for",
            [
                exchange(first, backend(0).on(1)),
                vec![client(0).hears_anything()],
                exchange(client(1).on(1), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .where_zombies_last(3)
        .ends_with_counts(&[("zombies", 1)]),
    ]
    .into_iter()
    .chain(answers_last())
    .chain(idle_streams())
    .chain(silent_peers())
    .chain(drips())
    .collect()
}

/// What keeps a stream, and what does not.
fn idle_streams() -> Vec<Conversation> {
    let (its, theirs) = (client(0).on(1), backend(0).on(1));
    let uploads = || {
        vec![
            its.asks_with("POST /", &[], false),
            theirs.hears_head("POST /"),
        ]
    };
    vec![
        http2(
            "upload_slower_than_an_idle_stream",
            [
                uploads(),
                (0..3)
                    .flat_map(|_| vec![wait(SECOND), its.sends("more"), theirs.hears("more")])
                    .collect(),
                vec![its.ends_with(""), theirs.hears_the_end()],
                answers(theirs, its, b"fine"),
            ]
            .concat(),
        )
        .served_in_http2()
        .where_the_worker(resets_idle_streams),
        // DATA frames that carry nothing are no activity.
        http2(
            "idle_stream_that_sends_nothing",
            [
                uploads(),
                vec![
                    wait(SECOND),
                    writes(client(0), data(1, 0, b"")),
                    wait(SECOND + SECOND / 2),
                    writes(client(0), data(1, 0, b"")),
                    its.hears_a_reset(CANCEL),
                    theirs.hears_a_reset(CANCEL),
                ],
                exchange(client(0).on(3), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .where_the_worker(resets_idle_streams),
        // The backend takes no more of the upload.
        http2(
            "window_of_a_backend_that_never_opens",
            [
                vec![
                    its.asks_with("POST /", &[], false),
                    backend(0).speaks(small(100), Style::default()),
                    theirs.hears_head("POST /"),
                    its.sends(speech(300)),
                    theirs.hears(&speech(300)[..100]),
                    client(0).hears_nothing_for(SECOND),
                    its.hears_a_reset(CANCEL),
                    theirs.hears_a_reset(CANCEL),
                ],
                exchange(client(0).on(3), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .within(3, 30, 10)
        .where_the_worker(resets_idle_streams),
        // The client is answered at its own deadline, and the backend speaks later.
        http2(
            "answer_behind_the_deadline_of_the_client",
            [
                asks(its, theirs),
                vec![
                    client(0).hears_nothing_for(2 * SECOND),
                    its.hears_head("HTTP/2 504"),
                    its.hears_a_page(),
                    theirs.hears_a_reset(CANCEL),
                    theirs.answers("200"),
                ],
                exchange(client(0).on(3), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .within(3, 30, 3),
        // The deadline of a backend where nothing happens is not the one of another. Its
        // connection is at rest, and closes.
        http2(
            "idle_backend_beside_another",
            [
                exchange(its, theirs),
                vec![
                    wait(2 * SECOND),
                    asks_the_other_host(client(0).on(3)),
                    backend(1).on(1).hears_head("GET /"),
                    backend(1).on(1).hears_the_end(),
                    client(0).hears_nothing_for(2 * SECOND),
                ],
                vec![backend(0).hears_the_end()],
                answers(backend(1).on(1), client(0).on(3), b"other"),
                exchange(client(0).on(5), backend(2).on(1)),
            ]
            .concat(),
        )
        .served_in_http2()
        .where_every_host_is_served()
        .within(60, 3, 10),
        // The deadline of the first backend comes while the client still uploads to it, and
        // while it waits for the other.
        http2(
            "upload_behind_its_answer",
            vec![
                its.asks_with("POST /", &[], false),
                backend(0).hears_head("POST / HTTP/1.1\r\n"),
                backend(0).sends(ok(4) + "fine"),
                its.hears_head("HTTP/2 200"),
                its.hears("fine"),
                its.hears_the_end(),
                wait(2 * SECOND),
                asks_the_other_host(client(0).on(3)),
                backend(1).hears_head("GET / HTTP/1.1\r\n"),
                client(0).hears_nothing_for(2 * SECOND),
                backend(1).sends(ok(4) + "fine"),
                client(0).on(3).hears_head("HTTP/2 200"),
                client(0).on(3).hears("fine"),
                client(0).on(3).hears_the_end(),
                its.ends_with("late"),
                backend(0).hears("4\r\nlate\r\n0\r\n\r\n"),
                // Whole at last, it leaves the connection to the next request.
                client(0).on(5).asks("GET /"),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                backend(0).sends(ok(4) + "fine"),
                client(0).on(5).hears_head("HTTP/2 200"),
                client(0).on(5).hears("fine"),
                client(0).on(5).hears_the_end(),
            ],
        )
        .where_every_host_is_served()
        .within(60, 3, 10),
        // The worker reads no more of the client once the buffer of its upload is full.
        http2(
            "full_buffer_of_an_idle_stream",
            [
                vec![
                    its.asks_with("POST /", &[], false),
                    backend(0).speaks(small(100), Style::default()),
                    theirs.hears_head("POST /"),
                    its.sends(speech(40_000)),
                    theirs.hears(&speech(100)[..]),
                    its.hears_a_reset(CANCEL),
                    theirs.hears_a_reset(CANCEL),
                ],
                exchange(client(0).on(3), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .within(3, 30, 10)
        .where_the_worker(resets_idle_streams),
    ]
}

/// A client that keeps its stream alive without taking its answer.
fn drips() -> Vec<Conversation> {
    let (its, theirs) = (client(0).on(1), backend(0).on(1));
    let blocked = |line: &'static str, steps: Vec<Step>| {
        [
            vec![
                client(0).speaks(small(100), Style::default()),
                its.asks_with(line, &[], line.starts_with("GET")),
                theirs.hears_head(line),
                theirs.answers_with("200", &[], false),
                theirs.sends(speech(300)),
                its.hears_head("HTTP/2 200"),
                its.hears(&speech(300)[..100]),
            ],
            steps,
            vec![its.hears_a_reset(CANCEL), theirs.hears_a_reset(CANCEL)],
            exchange(client(0).on(3), backend(0).on(3)),
        ]
        .concat()
    };
    let byte = |at: usize| {
        vec![
            wait(SECOND * 7 / 10),
            its.opens(1),
            its.hears(&speech(300)[at..=at]),
        ]
    };
    let piece = || {
        vec![
            wait(SECOND * 7 / 10),
            its.sends("a piece"),
            theirs.hears("a piece"),
        ]
    };
    vec![
        http2(
            "window_that_opens_by_a_byte",
            blocked(
                "GET /",
                [
                    vec![theirs.hears_the_end()],
                    byte(100),
                    byte(101),
                    vec![
                        wait(SECOND),
                        its.opens(1),
                        its.hears_at_most(&speech(300)[102..=102]),
                    ],
                ]
                .concat(),
            ),
        )
        .served_in_http2()
        .where_the_worker(resets_idle_streams),
        http2(
            "upload_under_a_closed_window",
            blocked(
                "POST /",
                [
                    piece(),
                    piece(),
                    vec![
                        wait(SECOND),
                        its.sends("a piece"),
                        theirs.hears_at_most("a piece"),
                    ],
                ]
                .concat(),
            ),
        )
        .served_in_http2()
        .where_the_worker(resets_idle_streams),
    ]
}

/// PING, and what answers it.
fn ping(flags: u8) -> Vec<u8> {
    [&[0, 0, 8, PING, flags, 0, 0, 0, 0][..], b"any body"].concat()
}

/// Peers that talk, and leave out what the worker waits for.
fn silent_peers() -> Vec<Conversation> {
    let (its, theirs) = (client(0).on(1), backend(0).on(1));
    let each_second = |who: Who| {
        (0..4).flat_map(move |_| vec![wait(SECOND), who.sends(ping(0)), who.hears_up_to(ping(ACK))])
    };
    vec![
        http2(
            "client_that_acknowledges_nothing_but_talks",
            [
                vec![client(0).sends(preface())],
                each_second(client(0)).collect(),
                vec![
                    client(0).hears(go_away(SETTINGS_TIMEOUT)),
                    client(0).hears_a_close(),
                ],
            ]
            .concat(),
        )
        .waits_for_a_deadline(),
        http2(
            "backend_that_acknowledges_nothing_but_talks",
            [
                vec![
                    its.asks("GET /"),
                    // Which acknowledges the settings of the worker, for its part.
                    client(0).is_read(),
                    backend(0).sends([0, 0, 0, 4, 0, 0, 0, 0, 0]),
                ],
                each_second(backend(0)).collect(),
                vec![
                    // No timer wakes the worker for it, but its next byte does. A whole frame
                    // could be answered, or not, by when its last byte comes.
                    client(0).hears_nothing_for(2 * SECOND),
                    backend(0).sends([0]),
                    its.hears_head("HTTP/2 502"),
                    its.hears_a_page(),
                    backend(0).hears_anything(),
                ],
                exchange(client(0).on(3), backend(1).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // It says that it is there, and asks for nothing.
        http2(
            "pings_of_an_idle_client",
            [
                exchange(its, theirs),
                vec![
                    wait(SECOND),
                    client(0).is_read(),
                    wait(SECOND),
                    client(0).is_read(),
                    client(0).hears_go_away(1, NO_ERROR),
                    client(0).hears_the_end(),
                ],
                exchange(client(1).on(1), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .within(3, 30, 3),
    ]
}

/// An answer that moves outlives the deadline of a stream.
fn answers_last() -> Vec<Conversation> {
    let (its, theirs) = (client(0).on(1), backend(0).on(1));
    vec![
        http2(
            "answer_slower_than_an_idle_stream",
            [
                asks(its, theirs),
                vec![
                    theirs.answers_with("200", &[], false),
                    its.hears_head("HTTP/2 200"),
                ],
                (0..3)
                    .flat_map(|_| vec![wait(SECOND), theirs.sends("more"), its.hears("more")])
                    .collect(),
                vec![theirs.ends_with(""), its.hears_the_end()],
                exchange(client(0).on(3), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .where_the_worker(resets_idle_streams),
    ]
}
