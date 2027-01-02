//! What a backend learns of the client: `534-http-forwarded.toml`.

use std::net::SocketAddr;

use sozu_command_lib::proto::command::request::RequestType;
use sozu_differential::{
    Conversation,
    conversation::{Step, backend, client, http, http2},
};
use sozu_sim::opening;

use crate::{GET, answers, ok, upgrades};

const NAMES_OTHERS: &str = "GET / HTTP/1.1\r\nHost: served\r\nX-Forwarded-For: 198.51.100.1\r\n\
                            Forwarded: for=198.51.100.1\r\nX-Real-IP: 198.51.100.1\r\n\r\n";

fn says_the_real_address(order: &mut RequestType) {
    if let RequestType::AddHttpListener(its) = order {
        (its.send_x_real_ip, its.elide_x_real_ip) = (Some(true), Some(true));
    }
}

fn says_the_address_of_a_proxy_header(order: &mut RequestType) {
    says_the_real_address(order);
    upgrades::expects_a_proxy_header(order);
}

/// A proxy that speaks for `[2001:db8::7]:4000`.
fn speaks_for_ipv6() -> Vec<u8> {
    let at = |text: &str| text.parse::<SocketAddr>().expect("an address");
    let (source, destination) = (at("[2001:db8::7]:4000"), at("[2001:db8::9]:443"));
    opening::proxy_header(opening::PROXY, source, destination, &[])
}

pub fn all() -> Vec<Conversation> {
    let hears =
        |with: &[&'static str]| vec![backend(0).hears_head_with("GET / HTTP/1.1\r\n", with, &[])];
    vec![
        http(
            "address_of_the_socket_in_the_fields",
            [
                vec![client(0).sends(NAMES_OTHERS)],
                hears(&[
                    "X-Forwarded-For: 198.51.100.1, CLIENT",
                    "X-Forwarded-Proto: http",
                    "X-Forwarded-Port: PORT",
                    "X-Real-IP: CLIENT",
                    "Forwarded: for=198.51.100.1, proto=http;for=\"CLIENT:PORT\";by=FRONT",
                ]),
                answers(backend(0), client(0)),
            ]
            .concat(),
        )
        .where_the_worker(says_the_real_address)
        .is_logged(&["from CLIENT:PORT to"]),
        http(
            "address_of_a_proxy_header_in_the_fields",
            [
                vec![client(0).sends([speaks_for_ipv6(), NAMES_OTHERS.into()].concat())],
                hears(&[
                    "X-Forwarded-For: 198.51.100.1, 2001:db8::7",
                    "X-Real-IP: 2001:db8::7",
                    "Forwarded: for=198.51.100.1, \
                     proto=http;for=\"[2001:db8::7]:4000\";by=\"[2001:db8::9]\"",
                ]),
                answers(backend(0), client(0)),
            ]
            .concat(),
        )
        .where_the_worker(says_the_address_of_a_proxy_header)
        .is_logged(&["from [2001:db8::7]:4000 to"]),
        http(
            "ids_of_two_requests_of_a_client",
            [has_the_id("Sozu-Id: ID-0"), has_the_id("Sozu-Id: ID-1")].concat(),
        )
        .is_logged(&["request id ID-0", "request id ID-1"])
        .ends_with_counts(&[("http.x_request_id.generated", 2)]),
        http2(
            "ids_of_two_streams",
            vec![
                client(0).on(1).asks("GET /"),
                backend(0).hears_head_with("GET / HTTP/1.1\r\n", &["Sozu-Id: ID-0"], &[]),
                client(0).on(3).asks("GET /"),
                backend(1).hears_head_with("GET / HTTP/1.1\r\n", &["Sozu-Id: ID-1"], &[]),
                backend(1).sends(ok(0)),
                client(0)
                    .on(3)
                    .hears_head_with("HTTP/2 200", &["sozu-id: ID-1"], &[]),
                client(0).on(3).hears_the_end(),
                backend(0).sends(ok(0)),
                client(0)
                    .on(1)
                    .hears_head_with("HTTP/2 200", &["sozu-id: ID-0"], &[]),
                client(0).on(1).hears_the_end(),
            ],
        )
        .is_logged(&["request id ID-0", "request id ID-1"]),
    ]
}

/// A request, on a connection that stays open, and its answer have this id.
fn has_the_id(id: &'static str) -> Vec<Step> {
    vec![
        client(0).sends(GET),
        backend(0).hears_head_with("GET / HTTP/1.1\r\n", &[id], &[]),
        backend(0).sends(ok(0)),
        client(0).hears_head_with("HTTP/1.1 200 OK\r\n", &[id], &[]),
    ]
}
