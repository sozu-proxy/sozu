//! What a frontend does with a request beside sending it to a backend:
//! `533-http-policies.toml`.

use sozu_command_lib::proto::command::{
    Header, HeaderPosition, RedirectPolicy, RequestHttpFrontend, request::RequestType,
};
use sozu_differential::{
    Conversation,
    conversation::{Step, backend, client, http, http2, https},
};

use crate::{
    GET, TO_THE_OTHER_HOST, answers, exchange,
    http2::{CANCEL, asks_the_other_host},
    still_serves,
};

/// The frontend of `host` that `order` adds.
pub fn frontend<'a>(order: &'a mut RequestType, host: &str) -> Option<&'a mut RequestHttpFrontend> {
    match order {
        RequestType::AddHttpFrontend(its) | RequestType::AddHttpsFrontend(its) => {
            Some(its).filter(|its| its.hostname == host)
        }
        _ => None,
    }
}

fn closes_silently(order: &mut RequestType) {
    if let Some(its) = frontend(order, "refused-0") {
        its.set_redirect(RedirectPolicy::SilentClose);
    }
}

fn closes_silently_without_a_cluster(order: &mut RequestType) {
    closes_silently(order);
    if let Some(its) = frontend(order, "refused-0") {
        its.cluster_id = None;
    }
}

fn redirects(order: &mut RequestType) {
    if let Some(its) = frontend(order, "refused-0") {
        its.set_redirect(RedirectPolicy::Permanent);
        its.rewrite_host = Some("elsewhere.test".to_owned());
    }
}

/// `me` has the password `secret`.
fn asks_for_a_password(order: &mut RequestType) {
    if let Some(its) = frontend(order, "served") {
        its.required_auth = Some(true);
    }
    if let RequestType::AddCluster(its) = order {
        let hash = "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b";
        its.authorized_hashes = vec![format!("me:{hash}")];
        its.www_authenticate = Some("Basic realm=\"here\"".to_owned());
    }
}

fn adds_a_field(order: &mut RequestType) {
    if let Some(its) = frontend(order, "served") {
        its.headers = vec![Header {
            position: HeaderPosition::Both.into(),
            key: "X-Added".to_owned(),
            val: "once".to_owned(),
        }];
    }
}

pub fn all() -> Vec<Conversation> {
    [silent(), answered(), forwarded()].concat()
}

fn silent() -> Vec<Conversation> {
    const IS_SILENT: &str = "GET refused-0 / 444 -; request id ID; because silent_close";
    let goes_unheard = || -> Vec<Step> {
        vec![
            client(0).sends(TO_THE_OTHER_HOST),
            client(0).hears_the_end(),
        ]
    };
    vec![
        http(
            "request_closed_without_a_word",
            [goes_unheard(), still_serves(0)].concat(),
        )
        .where_the_worker(closes_silently)
        .is_logged(&[IS_SILENT, "GET served / 200"]),
        http(
            "request_closed_without_a_word_nor_a_cluster",
            [goes_unheard(), still_serves(0)].concat(),
        )
        .where_the_worker(closes_silently_without_a_cluster)
        .is_logged(&[IS_SILENT, "GET served / 200"]),
        https(
            "next_request_closed_without_a_word_over_tls",
            [exchange(client(0), backend(0)), goes_unheard()].concat(),
        )
        .where_the_worker(closes_silently)
        .is_logged(&["GET served / 200", "GET refused-0 / 444"]),
        http2(
            "stream_closed_without_a_word",
            [vec![
                client(0).on(1).asks("GET /"),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                asks_the_other_host(client(0).on(3)),
                client(0).on(3).hears_a_reset(CANCEL),
                backend(0).sends("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nfine"),
                client(0).on(1).hears_head("HTTP/2 200"),
                client(0).on(1).hears("fine"),
                client(0).on(1).hears_the_end(),
            ]]
            .concat(),
        )
        .where_the_worker(closes_silently)
        .is_logged(&[IS_SILENT, "GET served / 200"]),
    ]
}

fn answered() -> Vec<Conversation> {
    let other = client(0).on(3);
    vec![
        http(
            "redirect_and_the_next_client",
            [
                vec![
                    client(0).sends(TO_THE_OTHER_HOST),
                    client(0).hears_head_with(
                        "HTTP/1.1 301 Moved Permanently\r\n",
                        &["Location: http://elsewhere.test/"],
                        &[],
                    ),
                    client(0).hears_a_page(),
                ],
                still_serves(0),
            ]
            .concat(),
        )
        .where_the_worker(redirects)
        .is_logged(&["GET refused-0 / 301", "GET served / 200"]),
        http2(
            "redirect_beside_a_stream",
            vec![
                client(0).on(1).asks("GET /"),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                asks_the_other_host(other),
                other.hears_head_with(
                    "HTTP/2 301",
                    &["location: http://elsewhere.test/"],
                    &["connection"],
                ),
                other.hears_a_page(),
                backend(0).sends("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nfine"),
                client(0).on(1).hears_head("HTTP/2 200"),
                client(0).on(1).hears("fine"),
                client(0).on(1).hears_the_end(),
            ],
        )
        .where_the_worker(redirects)
        .is_logged(&["GET refused-0 / 301", "GET served / 200"]),
        // The one without a password still sends what it wanted to.
        http(
            "upload_without_the_password",
            [
                vec![
                    client(0).sends("POST / HTTP/1.1\r\nHost: served\r\nContent-Length: 9\r\n\r\n"),
                    client(0).hears_head_with(
                        "HTTP/1.1 401 Unauthorized\r\n",
                        &["WWW-Authenticate: Basic realm=\"here\""],
                        &[],
                    ),
                    client(0).hears_a_page(),
                    client(0).sends("forbidden"),
                    client(0).ends(),
                    client(1).sends(
                        "GET / HTTP/1.1\r\nHost: served\r\n\
                         Authorization: Basic bWU6c2VjcmV0\r\n\r\n",
                    ),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                ],
                answers(backend(0), client(1)),
            ]
            .concat(),
        )
        .where_the_worker(asks_for_a_password)
        .is_logged(&["POST served / 401", "GET served / 200"]),
    ]
}

fn forwarded() -> Vec<Conversation> {
    let has_it =
        |number| backend(number).hears_head_with("GET / HTTP/1.1\r\n", &["X-Added: once"], &[]);
    vec![
        http(
            "added_field_of_a_request_that_is_sent_again",
            [
                vec![client(0).sends(GET), has_it(0)],
                answers(backend(0), client(0)),
                vec![
                    client(0).sends(GET),
                    has_it(0),
                    backend(0).ends(),
                    has_it(1),
                ],
                vec![
                    backend(1).sends("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nfine"),
                    client(0).hears_head_with("HTTP/1.1 200 OK\r\n", &["X-Added: once"], &[]),
                    client(0).hears("fine"),
                ],
            ]
            .concat(),
        )
        .where_the_worker(adds_a_field),
    ]
}
