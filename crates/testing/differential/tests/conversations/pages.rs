//! What Sōzu answers itself: `535-http-answers.toml`.

use sozu_command_lib::proto::command::{RedirectPolicy, request::RequestType};
use sozu_differential::{
    Conversation,
    conversation::{Act, Step, Who, backend, client, http, http2},
};

use crate::{TO_THE_OTHER_HOST, policies::frontend, still_serves};

fn answers_itself(order: &mut RequestType) {
    if let Some(its) = frontend(order, "refused-0") {
        its.set_redirect(RedirectPolicy::Answer);
        its.answer_status = Some(500);
    }
}

fn answers_itself_without_a_cluster(order: &mut RequestType) {
    answers_itself(order);
    if let Some(its) = frontend(order, "refused-0") {
        its.cluster_id = None;
    }
}

/// `who` asks `request`, hears a page of Sōzu that starts with `start`, and the end.
fn is_answered(who: Who, request: &str, start: &'static str) -> Vec<Step> {
    vec![
        who.sends(request),
        who.hears_head_with(
            start,
            &[
                "Content-Type: text/html; charset=utf-8",
                "X-Content-Type-Options: nosniff",
                "Connection: close",
            ],
            &[],
        ),
        who.hears_a_page(),
    ]
}

pub fn all() -> Vec<Conversation> {
    const FAILED: &str = "HTTP/1.1 500 Internal Server Error\r\n";
    const UPLOAD: &str = "POST /<b> HTTP/1.1\r\nHost: refused-0\r\nContent-Length: 5\r\n\
                          Expect: 100-continue\r\n\r\n";
    const CHUNKED: &str = "PUT / HTTP/1.1\r\nHost: refused-0\r\nTransfer-Encoding: chunked\r\n\r\n";
    let asks_everything = || {
        [
            is_answered(client(0), TO_THE_OTHER_HOST, FAILED),
            is_answered(client(1), UPLOAD, FAILED),
            is_answered(client(2), CHUNKED, FAILED),
            vec![
                client(3).sends("HEAD / HTTP/1.1\r\nHost: refused-0\r\n\r\n"),
                client(3).hears_head(FAILED),
                client(3).hears_the_end(),
            ],
            still_serves(0),
        ]
        .concat()
    };
    const ANSWERS: [&str; 5] = [
        "GET refused-0 / 500",
        "POST refused-0 /<b> 500",
        "PUT refused-0 / 500",
        "HEAD refused-0 / 500",
        "served / 200",
    ];
    vec![
        http(
            "pages_of_sozu",
            [
                is_answered(
                    client(0),
                    "GET /<b> HTTP/1.1\r\nHost: nobody.test\r\n\r\n",
                    "HTTP/1.1 404 Not Found\r\n",
                ),
                is_answered(
                    client(1),
                    TO_THE_OTHER_HOST,
                    "HTTP/1.1 503 Service Unavailable\r\n",
                ),
                // This page says what the parser had read when it gave up.
                vec![
                    client(2).sends("GET\r\n\r\n"),
                    client(2).hears_head("HTTP/1.1 400 Bad Request\r\n"),
                    client(2).hears_anything(),
                ],
                still_serves(0),
            ]
            .concat(),
        )
        .is_logged(&[
            "nobody.test /<b> 404",
            "refused-0 / 503",
            "400",
            "served / 200",
        ]),
        // It waits for none of the bodies.
        http("answers_of_a_frontend_alone", asks_everything())
            .where_the_worker(answers_itself)
            .is_logged(&ANSWERS)
            .ends_with_counts(&[("http.500.errors", 4)]),
        http("answers_of_a_frontend_without_a_cluster", asks_everything())
            .where_the_worker(answers_itself_without_a_cluster)
            .is_logged(&ANSWERS)
            .ends_with_counts(&[("http.500.errors", 4)]),
        http2(
            "answer_of_a_frontend_beside_a_stream",
            vec![
                client(0).on(1).asks("GET /"),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                client(0).on(3).does(Act::Head(
                    ["POST", "/", "HTTP/1.1"],
                    vec![("host", "refused-0".to_owned())],
                    false,
                )),
                client(0).on(3).hears_head("HTTP/2 500"),
                client(0).on(3).hears_a_page(),
                backend(0).sends("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nfine"),
                client(0).on(1).hears_head("HTTP/2 200"),
                client(0).on(1).hears("fine"),
                client(0).on(1).hears_the_end(),
            ],
        )
        .where_the_worker(answers_itself)
        .is_logged(&["POST refused-0 / 500", "GET served / 200"])
        .ends_with_counts(&[("http.500.errors", 1)]),
    ]
}
