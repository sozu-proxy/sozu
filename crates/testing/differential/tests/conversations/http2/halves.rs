//! What happens around a DATA frame while its second half is on its way.

use sozu_differential::{
    Conversation,
    conversation::{Step, Who, backend, client, http2, soft_stop, speech, wait},
};

use super::{
    ANY_STREAM, CANCEL, NO_ERROR, PROTOCOL_ERROR, answers, asks, data, exchange,
    resets_idle_streams,
};
use crate::A_MOMENT;

/// The payload of the frame, and what comes of it at first.
const WHOLE: usize = 2_000;
const HALF: usize = 500;

/// `who` starts such a frame on `stream`.
fn starts(who: Who, stream: u32) -> Step {
    who.sends(&wire(stream)[..HEAD + HALF])
}

fn goes_on(who: Who, stream: u32) -> Step {
    who.sends(&wire(stream)[HEAD + HALF..])
}

/// What comes before the payload.
const HEAD: usize = 9;

fn wire(stream: u32) -> Vec<u8> {
    let mut wire = Vec::new();
    data(stream, 0, &speech(WHOLE)).write(&mut wire);
    wire
}

/// The worker refuses an upload of `client(0)`, which goes on, and another request waits for
/// its answer.
fn refused() -> Vec<Step> {
    let first = client(0).on(1);
    [
        vec![
            first.asks_with("POST /", &[("connection", "close")], false),
            first.hears_a_reset(PROTOCOL_ERROR),
        ],
        asks(client(0).on(3), backend(0).on(1)),
        vec![client(0).is_read()],
    ]
    .concat()
}

pub fn all() -> Vec<Conversation> {
    let (first, second) = (client(0).on(1), client(0).on(3));
    vec![
        http2(
            "frame_that_outlives_its_stream",
            [
                vec![
                    first.asks_with("POST /", &[], false),
                    backend(0).on(1).hears_head("POST /"),
                    client(0).is_read(),
                    starts(client(0), 1),
                    first.hears_a_reset(CANCEL),
                    backend(0).on(1).hears_a_reset(CANCEL),
                    goes_on(client(0), 1),
                ],
                exchange(second, backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2()
        .within(3, 30, 10)
        .where_the_worker(resets_idle_streams),
        // The answer comes while the worker drops a frame of the other stream.
        http2(
            "answer_inside_a_dropped_frame",
            [
                refused(),
                vec![
                    starts(client(0), 1),
                    wait(A_MOMENT),
                    backend(0).on(1).answers_with("200", &[], false),
                    backend(0).on(1).ends_with("fine"),
                    second.hears_head("HTTP/2 200"),
                    second.hears("fine"),
                    second.hears_the_end(),
                    goes_on(client(0), 1),
                ],
                exchange(client(0).on(5), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // The last GOAWAY waits for the end of that frame.
        http2(
            "last_answer_of_a_stop_inside_a_dropped_frame",
            [
                refused(),
                vec![
                    starts(client(0), 1),
                    wait(A_MOMENT),
                    soft_stop(
                        [
                            vec![client(0).hears_go_away(ANY_STREAM, NO_ERROR)],
                            answers(backend(0).on(1), second, b"fine"),
                            vec![
                                client(0).hears_nothing_for(A_MOMENT),
                                goes_on(client(0), 1),
                                client(0).hears_go_away(3, NO_ERROR),
                                client(0).hears_the_end(),
                                backend(0).hears_a_close(),
                            ],
                        ]
                        .concat(),
                    ),
                ],
            ]
            .concat(),
        )
        .waits_for_a_deadline()
        .served_in_http2(),
        // The same, where nothing but the client ends the connection.
        http2(
            "client_that_went_away_inside_a_dropped_frame",
            [
                refused(),
                vec![
                    client(0).goes_away(0, NO_ERROR),
                    client(0).is_read(),
                    starts(client(0), 1),
                    wait(A_MOMENT),
                ],
                answers(backend(0).on(1), second, b"fine"),
                vec![
                    client(0).hears_nothing_for(A_MOMENT),
                    goes_on(client(0), 1),
                    client(0).hears_go_away(3, NO_ERROR),
                    client(0).hears_the_end(),
                    client(0).ends(),
                ],
                exchange(client(1).on(1), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
        // It never ends that frame.
        http2(
            "client_ends_inside_a_dropped_frame",
            [
                refused(),
                vec![starts(client(0), 1), client(0).ends(), wait(A_MOMENT)],
                answers(backend(0).on(1), second, b"fine"),
                vec![client(0).hears_the_end()],
                exchange(client(1).on(1), backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
        http2(
            "client_cancels_inside_a_frame",
            [
                asks(first, backend(0).on(1)),
                vec![
                    backend(0).on(1).answers_with("200", &[], false),
                    first.hears_head("HTTP/2 200"),
                    backend(0).is_read(),
                    starts(backend(0), 1),
                    wait(A_MOMENT),
                    first.resets(CANCEL),
                    backend(0).on(1).hears_a_reset(CANCEL),
                    goes_on(backend(0), 1),
                ],
                exchange(second, backend(0).on(3)),
            ]
            .concat(),
        )
        .served_in_http2(),
    ]
}
