//! TCP and the PROXY protocol: `34-tcp.toml` and `35-proxy-protocol.toml`.

use std::time::Duration;

use sozu_command_lib::proto::command::{RequestTcpFrontend, request::RequestType};
use sozu_differential::{
    Conversation, Proxied,
    conversation::{Step, backend, both, client, hello, proxy_header, speech, tcp, wait},
};
use sozu_sim::{opening::client_hello, tls::Offer};

use crate::local_proxy_header;

pub fn all() -> Vec<Conversation> {
    [relays(), openings(), headers(), greetings()].concat()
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

/// Have a listener choose the cluster `served` by the name that a client asks for.
fn by_name(order: &mut RequestType) {
    if let RequestType::AddTcpFrontend(RequestTcpFrontend { sni, .. }) = order {
        *sni = Some("served".to_owned());
    }
}

/// A name, and more bytes behind it than a buffer of the worker holds.
fn long_opening() -> Vec<u8> {
    [client_hello("served"), speech(50_000)].concat()
}

/// The first bytes of a client choose its cluster.
fn openings() -> Vec<Conversation> {
    let offers = |protocol| {
        hello(&Offer {
            protocols: vec![protocol],
            ..Offer::to("served")
        })
    };
    let http2 = offers("h2");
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
        // The worker chooses before it read everything, and nothing tells it of the rest again.
        raw(
            "client_hello_with_more_behind",
            vec![client(0).sends_to(backend(0), long_opening())],
        ),
        raw(
            "client_hello_of_another_protocol",
            vec![
                client(0).sends(http2.clone()),
                backend(0).hears(http2),
                client(1).sends(offers("http/1.1")),
                client(1).hears_the_end(),
            ],
        )
        .where_the_worker(|order| {
            by_name(order);
            if let RequestType::AddTcpFrontend(frontend) = order {
                frontend.alpn = vec!["h2".to_owned()];
            }
        }),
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
            "proxy_header_in_front_of_a_client_hello",
            Proxied::FromClient,
            vec![
                client(0).sends_by(9, [proxy_header(), client_hello("served")].concat()),
                backend(0).hears(client_hello("served")),
            ],
        )
        .where_the_worker(by_name),
        // The new one names the same client.
        tcp(
            "proxy_header_replaced",
            Proxied::Replaced,
            vec![
                client(0).sends([proxy_header(), client_hello("served")].concat()),
                backend(0).hears(proxy_header()),
                backend(0).hears(client_hello("served")),
            ],
        )
        .where_the_worker(by_name),
        tcp(
            "proxy_header_replaced_in_front_of_a_long_opening",
            Proxied::Replaced,
            vec![both(
                vec![client(0).sends([proxy_header(), long_opening()].concat())],
                vec![backend(0).hears([proxy_header(), long_opening()].concat())],
            )],
        )
        .where_the_worker(by_name),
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

/// The backend speaks first, as the one of a mail or of a database does, whatever the worker
/// has to do before it lets the two of them talk.
fn greetings() -> Vec<Conversation> {
    let greets = |from_the_client: &[u8], to_the_backend: Vec<Step>| {
        let talk = vec![
            client(0).sends(from_the_client),
            backend(0).sends("welcome"),
            client(0).hears("welcome"),
            client(0).sends("hello"),
        ];
        [talk, to_the_backend, vec![backend(0).hears("hello")]].concat()
    };
    let header = || vec![backend(0).hears(proxy_header())];
    let name = client_hello("served");
    vec![
        tcp(
            "backend_that_speaks_first",
            Proxied::Nowhere,
            vec![
                client(0).connects(),
                backend(0).sends("welcome"),
                client(0).hears("welcome"),
                client(0).sends("hello"),
                backend(0).hears("hello"),
            ],
        ),
        tcp(
            "backend_that_speaks_before_its_proxy_header",
            Proxied::ToBackend,
            vec![
                client(0).connects(),
                backend(0).sends("welcome"),
                client(0).hears("welcome"),
                client(0).sends("hello"),
                backend(0).hears_a_proxy_header(),
                backend(0).hears("hello"),
            ],
        ),
        tcp(
            "backend_that_speaks_before_a_relayed_header",
            Proxied::Through,
            greets(&proxy_header(), header()),
        ),
        tcp(
            "backend_that_speaks_before_it_hears_a_name",
            Proxied::Nowhere,
            greets(&name, vec![backend(0).hears(name.clone())]),
        )
        .where_the_worker(by_name),
    ]
}

/// Have a listener take the header of `source` alone.
fn trusts(order: &mut RequestType, source: &str) {
    if let RequestType::AddTcpListener(its) = order {
        its.proxy_protocol_trusted_sources = vec![source.to_owned()];
    }
}
