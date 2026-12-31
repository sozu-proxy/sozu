//! TCP and the PROXY protocol: `34-tcp.toml` and `35-proxy-protocol.toml`.

use std::time::Duration;

use sozu_command_lib::proto::command::{RequestTcpFrontend, request::RequestType};
use sozu_differential::{
    Conversation, Proxied,
    conversation::{backend, both, client, proxy_header, speech, tcp, wait},
};
use sozu_sim::opening::client_hello;

use crate::local_proxy_header;

pub fn all() -> Vec<Conversation> {
    [relays(), openings(), headers()].concat()
}

fn relays() -> Vec<Conversation> {
    let raw = |name, steps| tcp(name, Proxied::Nowhere, steps);
    let greets = || {
        vec![
            client(0).sends("hello"),
            backend(0).hears("hello"),
            backend(0).sends("good morning"),
            client(0).hears("good morning"),
        ]
    };
    let and = |steps| [greets(), steps].concat();
    vec![
        raw(
            "bytes_go_both_ways",
            and(vec![
                client(0).sends_to(backend(0), speech(300_000)),
                backend(0).sends_to(client(0), speech(300_000)),
            ]),
        ),
        raw(
            "several_sessions_at_once",
            vec![
                client(0).sends("a"),
                backend(0).hears("a"),
                client(1).sends("b"),
                backend(1).hears("b"),
                backend(0).sends("A"),
                backend(1).sends("B"),
                client(1).hears("B"),
                client(0).hears("A"),
            ],
        ),
        raw(
            "tcp_client_ends_behind_its_last_bytes",
            and(vec![
                both(
                    vec![client(0).sends(speech(50_000)), client(0).ends()],
                    vec![backend(0).hears(speech(50_000))],
                ),
                backend(0).hears_the_end(),
                client(0).hears_the_end(),
            ]),
        ),
        raw(
            "tcp_backend_ends_behind_its_last_bytes",
            and(vec![
                both(
                    vec![backend(0).sends(speech(50_000)), backend(0).ends()],
                    vec![client(0).hears(speech(50_000))],
                ),
                client(0).hears_the_end(),
                backend(0).hears_the_end(),
            ]),
        ),
        raw(
            "tcp_client_resets",
            and(vec![client(0).resets(), backend(0).hears_the_end()]),
        ),
        raw(
            "tcp_backend_resets",
            and(vec![backend(0).resets(), client(0).hears_the_end()]),
        ),
        raw(
            "tcp_backend_refuses",
            vec![client(0).connects(), client(0).hears_the_end()],
        )
        .where_the_worker(|order| {
            if let RequestType::AddBackend(backend) = order {
                // Nobody listens there.
                backend.address.port = 1;
            }
        }),
    ]
}

/// The first bytes of a client choose its cluster.
fn openings() -> Vec<Conversation> {
    let by_name: fn(&mut RequestType) = |order| {
        if let RequestType::AddTcpFrontend(RequestTcpFrontend { sni, .. }) = order {
            *sni = Some("served".to_owned());
        }
    };
    let hello = || client_hello("served");
    let raw = |name, steps| tcp(name, Proxied::Nowhere, steps).where_the_worker(by_name);
    vec![
        raw(
            "client_hello_whole",
            vec![client(0).sends(hello()), backend(0).hears(hello())],
        ),
        raw(
            "client_hello_cut",
            vec![
                client(0).sends_by(7, hello()),
                backend(0).hears(hello()),
                backend(0).sends("answer"),
                client(0).hears("answer"),
            ],
        ),
        raw(
            "client_hello_of_another_host",
            vec![
                client(0).sends(client_hello("elsewhere")),
                client(0).hears_the_end(),
            ],
        ),
        raw(
            "client_hello_malformed",
            vec![
                client(0).sends("GET / HTTP/1.1\r\n"),
                client(0).hears_a_close(),
            ],
        ),
    ]
}

fn headers() -> Vec<Conversation> {
    let a_moment = || wait(Duration::from_millis(20));
    vec![
        tcp(
            "proxy_header_cut",
            Proxied::FromClient,
            vec![
                client(0).sends_by(5, proxy_header()),
                client(0).sends("hello"),
                backend(0).hears("hello"),
            ],
        ),
        tcp(
            "proxy_header_with_the_payload",
            Proxied::FromClient,
            vec![
                client(0).sends([proxy_header(), b"hello".to_vec()].concat()),
                backend(0).hears("hello"),
            ],
        ),
        // It gives no address, so the client is who connected.
        tcp(
            "proxy_header_that_is_local",
            Proxied::FromClient,
            vec![
                client(0).sends([local_proxy_header(), b"hello".to_vec()].concat()),
                backend(0).hears("hello"),
            ],
        ),
        tcp(
            "proxy_header_invalid",
            Proxied::FromClient,
            vec![
                client(0).sends("hello, who is there?"),
                client(0).hears_a_close(),
            ],
        ),
        tcp(
            "proxy_header_never_finished",
            Proxied::FromClient,
            vec![
                client(0).sends(&proxy_header()[..13]),
                a_moment(),
                client(0).ends(),
                client(0).hears_the_end(),
                // The next one is served.
                client(1).sends([proxy_header(), b"hello".to_vec()].concat()),
                backend(0).hears("hello"),
            ],
        ),
        tcp(
            "proxy_header_to_the_backend",
            Proxied::ToBackend,
            vec![
                client(0).sends("hello"),
                backend(0).hears_a_proxy_header(),
                backend(0).hears("hello"),
            ],
        ),
        tcp(
            "proxy_header_relayed",
            Proxied::Through,
            vec![
                client(0).sends_by(9, [proxy_header(), b"hello".to_vec()].concat()),
                backend(0).hears(proxy_header()),
                backend(0).hears("hello"),
            ],
        ),
        tcp(
            "proxy_header_from_a_source_that_is_trusted",
            Proxied::FromClient,
            vec![
                client(0).sends([proxy_header(), b"hello".to_vec()].concat()),
                backend(0).hears("hello"),
            ],
        )
        .where_the_worker(|order| trusts(order, "0.0.0.0/0")),
        tcp(
            "proxy_header_from_a_source_that_is_not",
            Proxied::FromClient,
            vec![client(0).sends(proxy_header()), client(0).hears_a_close()],
        )
        .where_the_worker(|order| trusts(order, "10.0.0.0/8")),
    ]
}

/// Have a listener take the header of `source` alone.
fn trusts(order: &mut RequestType, source: &str) {
    if let RequestType::AddTcpListener(its) = order {
        its.proxy_protocol_trusted_sources = vec![source.to_owned()];
    }
}
