//! How messages share a connection.

use sozu_command_lib::proto::command::request::RequestType;
use sozu_differential::{
    Conversation, OTHER,
    conversation::{
        Act, On, Step, backend, both, client, http, http2, https2, proxy_header, speech, wait,
    },
};
use sozu_sim::{
    http2::{END_STREAM, Frame, PING},
    peer::{
        Chat,
        http2::{Settings, Style},
    },
    tls::Offer,
};

use super::{
    CANCEL, FRAME_SIZE_ERROR, INTERNAL_ERROR, NO_ERROR, PROTOCOL_ERROR, REFUSED_STREAM,
    STREAM_CLOSED, answers, asks, asks_the_other_host, data, exchange, listener, small, writes,
};
use crate::{
    A_MOMENT, GET, answers as answers_http1, exchange as exchange_http1, ok, still_serves, upgrades,
};

pub fn all() -> Vec<Conversation> {
    [
        streams(),
        windows(),
        heads(),
        answers_of_http1(),
        mistakes(),
        negotiations(),
    ]
    .concat()
}

/// A block that never fits in one frame, and DATA frames of nine bytes with their padding.
pub const PIECES: Style = Style {
    piece: 9,
    ends_alone: true,
    starts_alone: true,
    pauses: true,
    padding: Some(3),
};

fn streams() -> Vec<Conversation> {
    let (first, second) = (client(0).on(1), client(0).on(3));
    vec![
        http2(
            "http2_on_both_sides",
            [
                exchange(first, backend(0).on(1)),
                exchange(second, backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
        https2(
            "http2_on_both_sides_over_tls",
            [
                exchange(first, backend(0).on(1)),
                exchange(second, backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // The second answer comes first.
        https2(
            "streams_at_once",
            [
                asks(first, backend(0).on(1)),
                asks(second, backend(0).on(3)),
                answers(backend(0).on(3), second, b"second"),
                answers(backend(0).on(1), first, b"first"),
            ]
            .concat(),
        )
        .served_in_http2(),
        // Each of these streams has a connection of its own to the backend.
        https2(
            "streams_at_once_for_http1",
            vec![
                first.asks("GET /"),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                second.asks("GET /"),
                backend(1).hears_head("GET / HTTP/1.1\r\n"),
                backend(1).sends("HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecond"),
                second.hears_head("HTTP/2 200"),
                second.hears("second"),
                second.hears_the_end(),
                backend(0).sends("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nfirst"),
                first.hears_head("HTTP/2 200"),
                first.hears("first"),
                first.hears_the_end(),
            ],
        ),
        http2(
            "frames_in_pieces",
            vec![
                client(0).dribbles(1),
                client(0).speaks(Settings::default(), PIECES),
                first.asks_with("POST /", &[("x-long", "a value in a few frames")], false),
                backend(0).speaks(Settings::default(), PIECES),
                backend(0).on(1).hears_head("POST /"),
                first.ends_with_to(backend(0).on(1), speech(60)),
                backend(0)
                    .on(1)
                    .answers_with("200", &[("x-long", "another value")], false),
                first.hears_head("HTTP/2 200"),
                backend(0).on(1).ends_with_to(first, speech(60)),
            ],
        )
        .served_in_http2(),
        http2(
            "streams_past_the_limit",
            [
                asks(first, backend(0).on(1)),
                asks(second, backend(0).on(3)),
                vec![
                    client(0).on(5).asks("GET /"),
                    client(0).on(5).hears_a_reset(REFUSED_STREAM),
                ],
                answers(backend(0).on(1), first, b"first"),
                // A place is free.
                asks(client(0).on(7), backend(0).on(5)),
                answers(backend(0).on(5), client(0).on(7), b"third"),
                answers(backend(0).on(3), second, b"second"),
            ]
            .concat(),
        )
        .served_in_http2()
        .where_the_worker(takes_two_streams),
        http2(
            "client_cancels_a_stream",
            [
                asks(first, backend(0).on(1)),
                asks(second, backend(0).on(3)),
                vec![first.resets(CANCEL), backend(0).on(1).hears_a_reset(CANCEL)],
                answers(backend(0).on(3), second, b"second"),
            ]
            .concat(),
        )
        .served_in_http2(),
        // The connection of its backend closes, since nothing else can end that answer.
        https2(
            "client_cancels_a_stream_of_http1",
            vec![
                first.asks("GET /"),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                backend(0).sends("HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\nhalf"),
                first.hears_head("HTTP/2 200"),
                first.hears("half"),
                first.resets(CANCEL),
                backend(0).hears_a_close(),
                second.asks("GET /"),
                backend(1).hears_head("GET / HTTP/1.1\r\n"),
                backend(1).sends("HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecond"),
                second.hears_head("HTTP/2 200"),
                second.hears("second"),
                second.hears_the_end(),
            ],
        ),
        http2(
            "answer_before_the_end_of_an_upload",
            [
                vec![
                    first.asks_with("POST /", &[], false),
                    first.sends("half"),
                    backend(0).on(1).hears_head("POST /"),
                    backend(0).on(1).hears("half"),
                    backend(0).on(1).answers("413"),
                    first.hears_head("HTTP/2 413"),
                    first.hears_the_end(),
                    first.ends_with_to(backend(0).on(1), " of it"),
                ],
                exchange(second, backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
    ]
}

fn takes_two_streams(order: &mut RequestType) {
    listener!(order, its => its.h2_max_concurrent_streams = Some(2));
}

/// More than the buffers of a session and of the network.
const LARGE: usize = 1 << 20;

fn windows() -> Vec<Conversation> {
    let (its, theirs) = (client(0).on(1), backend(0).on(1));
    let large = |name: &'static str, over: fn(&'static str, Vec<Step>) -> Conversation| {
        over(
            name,
            [
                vec![
                    its.asks_with("POST /", &[], false),
                    theirs.hears_head("POST /"),
                    its.ends_with_to(theirs, speech(LARGE)),
                ],
                answers(theirs, its, &speech(LARGE)),
                exchange(client(0).on(3), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .ends_with_counts(&[("http.infinite_loop.error", 0)])
    };
    vec![
        large("large_bodies_in_http2", http2),
        large("large_bodies_in_http2_over_tls", https2),
        http2(
            "window_that_opens_again",
            [
                vec![client(0).speaks(small(100), Style::default())],
                asks(its, theirs),
                vec![
                    theirs.answers_with("200", &[], false),
                    its.hears_head("HTTP/2 200"),
                    theirs.ends_with(speech(300)),
                    its.hears(&speech(300)[..100]),
                    client(0).hears_nothing_for(A_MOMENT),
                    its.opens(150),
                    its.hears(&speech(300)[100..250]),
                    client(0).hears_nothing_for(A_MOMENT),
                    its.opens(150),
                    its.hears(&speech(300)[250..]),
                    its.hears_the_end(),
                ],
            ]
            .concat(),
        )
        .served_in_http2(),
        // The settings open the window of the stream, which had none.
        http2(
            "window_that_settings_open",
            [
                vec![client(0).speaks(small(0), Style::default())],
                asks(its, theirs),
                vec![
                    theirs.answers_with("200", &[], false),
                    its.hears_head("HTTP/2 200"),
                    theirs.ends_with(speech(300)),
                    client(0).hears_nothing_for(A_MOMENT),
                    client(0).chats(Chat::Window(1000)),
                    its.hears(speech(300)),
                    its.hears_the_end(),
                ],
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "window_of_a_backend_that_opens_again",
            [
                vec![
                    its.asks_with("POST /", &[], false),
                    backend(0).speaks(small(100), Style::default()),
                    theirs.hears_head("POST /"),
                    its.ends_with(speech(300)),
                    theirs.hears(&speech(300)[..100]),
                    backend(0).hears_nothing_for(A_MOMENT),
                    theirs.opens(200),
                    theirs.hears(&speech(300)[100..]),
                    theirs.hears_the_end(),
                ],
                answers(theirs, its, b"fine"),
            ]
            .concat(),
        )
        .served_in_http2(),
    ]
}

fn heads() -> Vec<Conversation> {
    let (its, theirs) = (client(0).on(1), backend(0).on(1));
    // Two of them do not fit in a buffer.
    let long = &"l".repeat(12_000);
    vec![
        http2(
            "continue_in_http2",
            [
                vec![
                    its.asks_with("POST /", &[("expect", "100-continue")], false),
                    theirs.hears_head_with("POST /", &["expect: 100-continue"], &[]),
                    theirs.answers_with("100", &[], false),
                    its.hears_head("HTTP/2 100"),
                    its.ends_with_to(theirs, "body"),
                ],
                answers(theirs, its, b"fine"),
            ]
            .concat(),
        )
        .served_in_http2(),
        // The two answers of the backend leave in one write.
        http2(
            "continue_of_http1_in_http2",
            vec![
                its.asks_with("POST /", &[("expect", "100-continue")], false),
                backend(0).hears_head("POST / HTTP/1.1\r\n"),
                backend(0).sends(
                    "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nfine",
                ),
                its.hears_head("HTTP/2 100"),
                its.hears_head("HTTP/2 200"),
                its.hears("fine"),
                its.hears_the_end(),
                its.resets(NO_ERROR),
                backend(0).hears_a_close(),
            ],
        ),
        http2(
            "head_in_http2",
            [
                vec![
                    its.asks("HEAD /"),
                    theirs.hears_head("HEAD /"),
                    theirs.hears_the_end(),
                    theirs.answers_with("200", &[("content-length", "4")], true),
                    its.hears_head_with("HTTP/2 200", &["content-length: 4"], &[]),
                    its.hears_the_end(),
                ],
                exchange(client(0).on(3), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // A backend that sends a body all the same, and one that ends later.
        http2(
            "body_behind_a_head_in_http2",
            [
                vec![
                    its.asks("HEAD /"),
                    theirs.hears_head("HEAD /"),
                    theirs.hears_the_end(),
                    theirs.answers_with("200", &[], false),
                    its.hears_head("HTTP/2 200"),
                ],
                exchange(client(0).on(3), backend(0).on(3)),
                vec![theirs.ends_with(speech(LARGE)), its.hears_the_end()],
                exchange(client(0).on(5), backend(0).on(5)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // The client has yet to take the first head when the second comes.
        http2(
            "long_heads_one_behind_the_other",
            [
                asks(its, theirs),
                vec![
                    theirs.answers_with("103", &[("link", long)], false),
                    theirs.answers_with("200", &[("x-long", long)], false),
                    theirs.ends_with("fine"),
                    wait(A_MOMENT),
                    its.hears_head_with("HTTP/2 103", &[], &["x-long"]),
                    its.hears_head_with("HTTP/2 200", &[], &["link"]),
                    its.hears("fine"),
                    its.hears_the_end(),
                ],
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "trailers_in_http2",
            vec![
                its.asks_with("POST /", &[], false),
                theirs.hears_head("POST /"),
                its.ends_with_trailers("body", &[("x-tail", "of the request")]),
                theirs.hears("body"),
                theirs.does(Act::HearsTheEnd(vec![("x-tail", "of the request")])),
                theirs.answers_with("200", &[], false),
                theirs.ends_with_trailers("fine", &[("x-tail", "of the answer")]),
                its.hears_head("HTTP/2 200"),
                its.hears("fine"),
                its.does(Act::HearsTheEnd(vec![("x-tail", "of the answer")])),
            ],
        )
        .served_in_http2(),
    ]
}

/// What says where the answer of an HTTP/1.1 backend ends, and what happens without it.
fn answers_of_http1() -> Vec<Conversation> {
    let its = client(0).on(1);
    // The client hears `heard`, and `then`.
    let answer = |name, bytes: &[&'static str], ends: bool, heard: &'static str, then: Step| {
        let mut steps = vec![
            its.asks("GET /"),
            backend(0).hears_head("GET / HTTP/1.1\r\n"),
        ];
        steps.extend(bytes.iter().map(|piece| backend(0).sends(*piece)));
        // The end comes after the last bytes, and not with them.
        steps.extend([its.hears_head("HTTP/2 200"), its.hears(heard)]);
        steps.extend(ends.then(|| backend(0).ends()));
        steps.push(then);
        https2(name, steps)
    };
    let is_whole = || its.hears_the_end();
    let is_cut = || its.hears_a_reset(INTERNAL_ERROR);
    vec![
        answer(
            "answer_until_the_end_in_http2",
            &["HTTP/1.1 200 OK\r\n\r\nfine", " then"],
            true,
            "fine then",
            is_whole(),
        ),
        answer(
            "answer_that_is_cut_in_http2",
            &["HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nfine"],
            true,
            "fine",
            is_cut(),
        ),
        answer(
            "chunks_that_are_cut_in_http2",
            &["HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nfine\r\n"],
            true,
            "fine",
            is_cut(),
        ),
        answer(
            "trailers_in_pieces_in_http2",
            &[
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTrailer: x-tail\r\n\r\n",
                "4\r\nfine\r\n0\r\nx-ta",
                "il: here\r\n\r\n",
            ],
            false,
            "fine",
            its.does(Act::HearsTheEnd(vec![("x-tail", "here")])),
        ),
        answer(
            "trailers_that_are_cut_in_http2",
            &[
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTrailer: x-tail\r\n\r\n",
                "4\r\nfine\r\n0\r\nx-ta",
            ],
            true,
            "fine",
            is_cut(),
        ),
        // The end of the backend comes with the last bytes.
        https2(
            "answer_and_close_in_http2",
            vec![
                its.asks("GET /"),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                backend(0).sends("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nfine"),
                backend(0).ends(),
                its.hears_head("HTTP/2 200"),
                its.hears("fine"),
                its.hears_the_end(),
            ],
        ),
    ]
}

fn mistakes() -> Vec<Conversation> {
    let (first, second) = (client(0).on(1), client(0).on(3));
    vec![
        // The connection ends, and nobody waits for the answer of the first stream.
        https2(
            "mistake_of_a_connection",
            [
                asks(first, backend(0).on(1)),
                vec![
                    client(0).is_read(),
                    backend(0).is_read(),
                    writes(client(0), data(0, 0, b"lost")),
                    client(0).hears_go_away(1, PROTOCOL_ERROR),
                    client(0).hears_a_close(),
                    backend(0).hears_a_close(),
                ],
                exchange(client(1).on(1), backend(1).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "frame_of_the_wrong_size",
            vec![
                client(0).is_read(),
                writes(
                    client(0),
                    Frame {
                        kind: PING,
                        flags: 0,
                        stream: 0,
                        payload: b"seven b".into(),
                    },
                ),
                client(0).hears_go_away(0, FRAME_SIZE_ERROR),
                client(0).hears_a_close(),
            ],
        ),
        http2(
            "mistake_of_a_stream",
            [
                asks(first, backend(0).on(1)),
                asks(second, backend(0).on(3)),
                vec![
                    writes(client(0), data(1, END_STREAM, b"more")),
                    first.hears_a_reset(STREAM_CLOSED),
                    backend(0).on(1).hears_a_reset(CANCEL),
                ],
                answers(backend(0).on(3), second, b"second"),
            ]
            .concat(),
        )
        .served_in_http2(),
        // What a client still sends there is for nobody.
        http2(
            "default_answer_in_http2",
            [
                vec![
                    first.asks_with("POST /", &[("x-any", "1")], false),
                    backend(0).on(1).hears_head("POST /"),
                    second.does(Act::Head(
                        ["GET", "/", "HTTP/1.1"],
                        vec![("host", "nobody.test".to_owned())],
                        true,
                    )),
                    second.hears_head("HTTP/2 404"),
                    second.hears_a_page(),
                    asks_the_other_host(client(0).on(5)),
                    client(0).on(5).hears_head("HTTP/2 503"),
                    client(0).on(5).hears_a_page(),
                    first.ends_with_to(backend(0).on(1), "body"),
                ],
                answers(backend(0).on(1), first, b"first"),
            ]
            .concat(),
        )
        .served_in_http2(),
    ]
}

/// The preface of a client, and SETTINGS that change nothing.
pub fn preface() -> Vec<u8> {
    let mut bytes = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    bytes.extend([0, 0, 0, 4, 0, 0, 0, 0, 0]);
    bytes
}

/// A client that speaks HTTP/2 and nothing else.
fn in_http2(name: &'static str) -> Offer {
    Offer {
        protocols: vec!["h2"],
        ..Offer::to(name)
    }
}

/// `client` asks, and the connection `number` of the worker to its backend has it.
fn asks_http1(client: On, number: usize) -> Vec<Step> {
    vec![
        client.asks("GET /"),
        backend(number).hears_head("GET / HTTP/1.1\r\n"),
    ]
}

/// The answer to that.
fn fine_from_http1(client: On, number: usize) -> Vec<Step> {
    vec![
        backend(number).sends(ok(4) + "fine"),
        client.hears_head("HTTP/2 200"),
        client.hears("fine"),
        client.hears_the_end(),
    ]
}

fn negotiations() -> Vec<Conversation> {
    vec![
        http2(
            "http1_beside_http2",
            [
                exchange(client(0).on(1), backend(0).on(1)),
                vec![
                    client(1).sends(GET),
                    backend(1).on(1).hears_head("GET /"),
                    backend(1).on(1).hears_the_end(),
                ],
                vec![
                    backend(1)
                        .on(1)
                        .answers_with("200", &[("content-length", "4")], false),
                    backend(1).on(1).ends_with("fine"),
                    client(1).hears_head("HTTP/1.1 200 FromH2\r\n"),
                    client(1).hears("fine"),
                ],
            ]
            .concat(),
        )
        .served_in_http2(),
        // One client asks for each version, and the backend speaks HTTP/1.1.
        https2(
            "http1_beside_http2_over_tls",
            [
                asks_http1(client(0).on(1), 0),
                vec![client(1).greets(Offer::to("served"))],
                exchange_http1(client(1), backend(1)),
                fine_from_http1(client(0).on(1), 0),
            ]
            .concat(),
        ),
        // One connection is enough for the backend.
        https2(
            "requests_one_after_another_for_http1",
            [
                asks_http1(client(0).on(1), 0),
                fine_from_http1(client(0).on(1), 0),
                asks_http1(client(0).on(3), 0),
                fine_from_http1(client(0).on(3), 0),
            ]
            .concat(),
        ),
        https2(
            "authority_that_the_certificate_does_not_cover_in_http2",
            [
                vec![
                    client(0).greets(in_http2(OTHER.name)),
                    client(0).on(1).asks("GET /"),
                    client(0).on(1).hears_head("HTTP/2 421"),
                    client(0).on(1).hears_a_page(),
                ],
                exchange(client(1).on(1), backend(0).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "preface_behind_a_proxy_header",
            [
                vec![client(0).sends(proxy_header())],
                exchange(client(0).on(1), backend(0).on(1)),
            ]
            .concat(),
        )
        .served_in_http2()
        .where_the_worker(upgrades::expects_a_proxy_header),
        https2(
            "http2_over_tls_behind_a_proxy_header",
            [
                vec![
                    client(0).connects(),
                    client(0).sends(proxy_header()),
                    client(0).greets(in_http2("served")),
                ],
                exchange(client(0).on(1), backend(0).on(1)),
            ]
            .concat(),
        )
        .served_in_http2()
        .where_the_worker(upgrades::expects_a_proxy_header),
        http2(
            "preface_in_two_pieces",
            vec![
                client(0).sends(&preface()[..10]),
                client(0).hears_nothing_for(A_MOMENT),
                client(0).sends(&preface()[10..]),
                client(0).hears_something(),
            ],
        ),
        https2(
            "preface_that_is_not_one",
            vec![client(0).sends(GET), client(0).hears_a_close()],
        ),
        http(
            "preface_that_nobody_expects",
            [
                vec![client(0).sends(preface())],
                vec![
                    client(0).hears_head("HTTP/1.1 400 Bad Request\r\n"),
                    // The page says how much of it the parser had by then.
                    client(0).hears_anything(),
                    client(1).sends(GET),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                    backend(0).sends(ok(4) + "fine"),
                    client(1).hears_head("HTTP/1.1 200 OK\r\n"),
                    client(1).hears("fine"),
                ],
            ]
            .concat(),
        ),
        http2(
            "client_that_leaves_before_its_first_byte",
            [
                vec![
                    client(0).connects(),
                    client(0).hears_nothing_for(A_MOMENT),
                    client(0).ends(),
                    client(0).hears_a_close(),
                ],
                exchange(client(1).on(1), backend(0).on(1)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // The frames of a head that takes several come one byte at a time, then the end.
        http2(
            "fragments_of_a_client_that_ends",
            [
                vec![
                    client(0).speaks(Settings::default(), PIECES),
                    client(0).is_read(),
                    client(0).dribbles(1),
                    client(0)
                        .on(1)
                        .asks_with("GET /", &[("x-long", "in a few frames")], true),
                    client(0).ends(),
                    backend(0).on(1).hears_head("GET /"),
                    backend(0).on(1).hears_the_end(),
                ],
                answers(backend(0).on(1), client(0).on(1), b"fine"),
                vec![client(0).hears_the_end(), backend(0).hears_a_close()],
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "client_ends_inside_its_preface",
            vec![
                client(0).sends(&preface()[..10]),
                client(0).hears_nothing_for(A_MOMENT),
                client(0).ends(),
                client(0).hears_a_close(),
            ],
        ),
        http2(
            "request_that_starts_like_a_preface",
            [
                vec![both(
                    vec![client(0).sends_by(2, "PR / HTTP/1.1\r\nHost: served\r\n\r\n")],
                    vec![backend(0).hears_head("PR / HTTP/1.1\r\n")],
                )],
                answers_http1(backend(0), client(0)),
                still_serves(1),
            ]
            .concat(),
        ),
    ]
}
