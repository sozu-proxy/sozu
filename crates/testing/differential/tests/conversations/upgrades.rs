//! What follows a `101`: `505-http1-upgrade.toml`.

use sozu_command_lib::proto::command::request::RequestType;
use sozu_differential::{
    Conversation,
    conversation::{Step, backend, client, http, proxy_header, speech, wait},
};

use crate::{A_MOMENT, GET, answers, asks, exchange, is_told, still_serves};

pub const UPGRADE: &str = "GET /chat HTTP/1.1\r\nHost: served\r\nConnection: Upgrade\r\n\
                       Upgrade: websocket\r\n\r\n";
pub const SWITCHES: &str =
    "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n";

/// The request, its `101`, and a few bytes each way.
pub fn tunnel() -> Vec<Step> {
    [
        vec![
            client(0).sends(UPGRADE),
            backend(0).hears_head_with(
                "GET /chat HTTP/1.1\r\n",
                &["Connection: Upgrade", "Upgrade: websocket"],
                &[],
            ),
            backend(0).sends(SWITCHES),
            client(0).hears_head("HTTP/1.1 101 Switching Protocols\r\n"),
        ],
        both_ways(),
    ]
    .concat()
}

fn both_ways() -> Vec<Step> {
    vec![
        client(0).sends("hello"),
        backend(0).hears("hello"),
        backend(0).sends("good morning"),
        client(0).hears("good morning"),
    ]
}

/// Have the HTTP or the HTTPS listener ask for a PROXY header.
pub fn expects_a_proxy_header(order: &mut RequestType) {
    match order {
        RequestType::AddHttpListener(its) => its.expect_proxy = true,
        RequestType::AddHttpsListener(its) => its.expect_proxy = true,
        _ => {}
    }
}

pub fn all() -> Vec<Conversation> {
    let refused = || is_told(client(0), "HTTP/1.1 502 Bad Gateway\r\n");
    vec![
        http(
            "tunnel",
            [
                tunnel(),
                vec![
                    client(0).sends_to(backend(0), speech(200_000)),
                    backend(0).sends_to(client(0), speech(200_000)),
                ],
            ]
            .concat(),
        )
        .is_logged(&[
            "http from CLIENT:PORT to BACKEND",
            "WS from CLIENT:PORT to BACKEND",
        ])
        .ends_with_counts(&[
            ("http.backend.unsolicited_upgrade", 0),
            ("http.infinite_loop.error", 0),
        ]),
        http(
            "tunnel_that_its_backend_ends",
            [
                tunnel(),
                vec![
                    backend(0).sends("bye"),
                    backend(0).ends(),
                    client(0).hears("bye"),
                    client(0).hears_the_end(),
                ],
            ]
            .concat(),
        ),
        http(
            "tunnel_behind_a_proxy_header",
            [vec![client(0).sends(proxy_header())], tunnel()].concat(),
        )
        .where_the_worker(expects_a_proxy_header),
        http(
            "tunnel_pipelined_behind_a_request",
            [
                vec![
                    client(0).sends(format!("{GET}{UPGRADE}")),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                ],
                answers(backend(0), client(0)),
                vec![
                    backend(0).hears_head("GET /chat HTTP/1.1\r\n"),
                    backend(0).sends(SWITCHES),
                    client(0).hears_head("HTTP/1.1 101 Switching Protocols\r\n"),
                ],
                both_ways(),
            ]
            .concat(),
        ),
        http(
            "tunnel_whose_backend_speaks_first",
            vec![
                client(0).sends(UPGRADE),
                backend(0).hears_head("GET /chat HTTP/1.1\r\n"),
                backend(0).sends(SWITCHES),
                client(0).hears_head("HTTP/1.1 101 Switching Protocols\r\n"),
                wait(A_MOMENT),
                backend(0).sends("welcome"),
                client(0).hears("welcome"),
            ],
        ),
        http(
            "tunnel_whose_first_bytes_come_with_the_101",
            vec![
                client(0).sends(UPGRADE),
                backend(0).hears_head("GET /chat HTTP/1.1\r\n"),
                backend(0).sends(format!("{SWITCHES}welcome")),
                client(0).hears_head("HTTP/1.1 101 Switching Protocols\r\n"),
                client(0).hears("welcome"),
            ],
        ),
        http(
            "switch_nobody_asked_for",
            [
                asks(client(0), backend(0)),
                vec![backend(0).sends(SWITCHES)],
                refused(),
                vec![backend(0).hears_a_close()],
                still_serves(1),
            ]
            .concat(),
        )
        .is_logged(&["GET served / 502", "GET served / 200"])
        .ends_with_counts(&[("http.backend.unsolicited_upgrade", 1)]),
        http(
            "switch_nobody_asked_for_in_pieces",
            [
                asks(client(0), backend(0)),
                vec![
                    backend(0).sends(&SWITCHES[..30]),
                    wait(A_MOMENT),
                    client(0).hears_nothing_for(A_MOMENT),
                    backend(0).sends(&SWITCHES[30..]),
                ],
                refused(),
            ]
            .concat(),
        )
        .ends_with_counts(&[("http.backend.unsolicited_upgrade", 1)]),
        http(
            "switch_nobody_asked_for_and_a_pipelined_request",
            [
                vec![
                    client(0).sends(format!("{GET}{GET}")),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                    backend(0).sends(SWITCHES),
                ],
                refused(),
                vec![backend(0).hears_a_close()],
            ]
            .concat(),
        ),
        http(
            "switch_behind_an_upgrade_that_was_answered",
            [
                vec![
                    client(0).sends(UPGRADE),
                    backend(0).hears_head("GET /chat HTTP/1.1\r\n"),
                ],
                answers(backend(0), client(0)),
                asks(client(0), backend(0)),
                vec![backend(0).sends(SWITCHES)],
                refused(),
            ]
            .concat(),
        ),
        http(
            "switch_nobody_asked_for_behind_hints",
            [
                asks(client(0), backend(0)),
                vec![
                    backend(0).sends("HTTP/1.1 103 Early Hints\r\n\r\n"),
                    client(0).hears_head("HTTP/1.1 103 Early Hints\r\n"),
                    backend(0).sends(SWITCHES),
                ],
                refused(),
            ]
            .concat(),
        )
        .ends_with_counts(&[("http.backend.unsolicited_upgrade", 1)]),
        http(
            "tunnel_beside_a_kept_connection",
            [
                exchange(client(0), backend(0)),
                vec![
                    client(0).sends(UPGRADE.replace("served", "refused-0")),
                    backend(1).hears_head("GET /chat HTTP/1.1\r\n"),
                    backend(1).sends(SWITCHES),
                    client(0).hears_head("HTTP/1.1 101 Switching Protocols\r\n"),
                    client(0).sends("hello"),
                    backend(1).hears("hello"),
                ],
                // The tunnel keeps nothing but its own.
                exchange(client(1), backend(0)),
            ]
            .concat(),
        )
        .where_every_host_is_served(),
        http(
            "h2c_upgrade_and_the_next_request",
            [
                vec![
                    client(0).sends(
                        "GET /h2c HTTP/1.1\r\nHost: served\r\n\
                         Connection: Upgrade, HTTP2-Settings\r\nUpgrade: h2c\r\n\
                         HTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
                    ),
                    backend(0).hears_head_with(
                        "GET /h2c HTTP/1.1\r\n",
                        &[],
                        &["upgrade", "http2-settings"],
                    ),
                ],
                answers(backend(0), client(0)),
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
        http(
            "backend_that_leaves_before_its_101",
            [
                vec![
                    client(0).sends(UPGRADE),
                    backend(0).hears_head("GET /chat HTTP/1.1\r\n"),
                    backend(0).sends(&SWITCHES[..30]),
                    wait(A_MOMENT),
                    backend(0).ends(),
                ],
                refused(),
                still_serves(1),
            ]
            .concat(),
        )
        .ends_with_counts(&[("http.backend.unsolicited_upgrade", 0)]),
    ]
}
