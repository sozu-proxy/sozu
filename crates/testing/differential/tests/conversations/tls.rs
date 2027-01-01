//! A connection over TLS: `33-tls.toml`, and what the families of HTTP/1 say of it.

use rustls::{
    AlertDescription, NamedGroup,
    version::{TLS12, TLS13},
};
use sozu_command_lib::proto::command::{
    AddCertificate, ClientAuthMode, HttpsListenerConfig, RemoveCertificate, request::RequestType,
};
use sozu_differential::{
    Conversation, OTHER,
    conversation::{
        Step, Who, backend, both, client, hello, https, order, proxy_header, speech, wait,
    },
};
use sozu_sim::tls::Offer;

use crate::{A_MOMENT, GET, SECOND, answers, asks, exchange, is_told, ok, still_serves, upgrades};

/// The authority that signed [`IDENTITY`].
const AUTHORITY: &str = include_str!("../../../../lib/assets/mtls/ca-cert.pem");
/// It revokes [`IDENTITY`].
const REVOKES: &str = include_str!("../../../../lib/assets/mtls/crl-revoked.pem");
/// The certificate of a client, and its key.
const IDENTITY: (&str, &str) = (
    include_str!("../../../../lib/assets/mtls/client-cert.pem"),
    include_str!("../../../../lib/assets/mtls/client-key.pem"),
);

pub fn all() -> Vec<Conversation> {
    [
        certificates(),
        identities(),
        agreements(),
        handshakes(),
        sessions(),
        tunnels(),
    ]
    .concat()
}

/// Nobody is behind that name.
fn nobody() -> Offer {
    Offer::to("nobody.test")
}

fn without_a_name() -> Offer {
    Offer {
        name: None,
        ..Offer::to("served")
    }
}

fn certificates() -> Vec<Conversation> {
    // The certificate that the worker shows is in the record.
    let greets =
        |number: usize, offer: Offer| vec![client(number).greets(offer), client(number).ends()];
    vec![
        https(
            "certificate_of_each_name",
            [
                exchange(client(0), backend(0)),
                greets(1, Offer::to(OTHER.name)),
                greets(2, nobody()),
            ]
            .concat(),
        ),
        https(
            "handshake_without_a_name",
            [
                vec![
                    client(0).greets_in_vain(
                        without_a_name(),
                        "is refused, with the alert AccessDenied",
                    ),
                ],
                still_serves(0),
            ]
            .concat(),
        ),
        // A session that is open keeps its certificate.
        https(
            "certificate_removed_and_added",
            [
                exchange(client(0), backend(0)),
                greets(1, Offer::to(OTHER.name)),
                vec![order(|front| {
                    let fingerprint = OTHER.with_its_key().fingerprint();
                    RequestType::RemoveCertificate(RemoveCertificate {
                        address: front,
                        fingerprint: fingerprint.expect("a certificate").to_string(),
                    })
                })],
                greets(2, Offer::to(OTHER.name)),
                exchange(client(0), backend(0)),
                vec![order(|front| {
                    RequestType::AddCertificate(AddCertificate {
                        address: front,
                        certificate: OTHER.with_its_key(),
                        expired_at: None,
                    })
                })],
                greets(3, Offer::to(OTHER.name)),
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
        https(
            "authority_that_the_certificate_does_not_cover",
            [
                vec![
                    client(0).greets(Offer::to(OTHER.name)),
                    client(0).sends(GET),
                ],
                is_told(client(0), "HTTP/1.1 421 Misdirected Request\r\n"),
                still_serves(0),
            ]
            .concat(),
        ),
    ]
}

fn asks_for_a_certificate(listener: &mut RequestType, how: ClientAuthMode, revoked: &[&str]) {
    if let RequestType::AddHttpsListener(its) = listener {
        *listener = RequestType::add_https_listener(HttpsListenerConfig {
            client_auth: Some(how.into()),
            client_ca_certificates: vec![AUTHORITY.to_owned()],
            client_ca_crls: revoked.iter().copied().map(str::to_owned).collect(),
            ..its.clone()
        });
    }
}

fn requires_a_certificate(order: &mut RequestType) {
    asks_for_a_certificate(order, ClientAuthMode::ClientAuthRequired, &[]);
}

fn takes_a_certificate(order: &mut RequestType) {
    asks_for_a_certificate(order, ClientAuthMode::ClientAuthOptional, &[]);
}

fn revokes_a_certificate(order: &mut RequestType) {
    asks_for_a_certificate(order, ClientAuthMode::ClientAuthRequired, &[REVOKES]);
}

/// The certificates of clients.
fn identities() -> Vec<Conversation> {
    let known = || Offer {
        identity: Some(IDENTITY),
        ..Offer::to("served")
    };
    let served = |offer: Offer, backend: Who| {
        [vec![client(0).greets(offer)], exchange(client(0), backend)].concat()
    };
    vec![
        // In TLS 1.3 the client is done before the worker reads its certificate.
        https(
            "client_without_the_certificate_it_needs",
            vec![
                client(0).greets(Offer::to("served")),
                client(0).hears_the_alert(AlertDescription::CertificateRequired),
            ],
        )
        .where_the_worker(requires_a_certificate),
        https(
            "client_with_the_certificate_it_needs",
            served(known(), backend(0)),
        )
        .where_the_worker(requires_a_certificate),
        https(
            "client_with_or_without_a_certificate",
            [
                served(known(), backend(0)),
                vec![client(1).greets(Offer::to("served"))],
                exchange(client(1), backend(0)),
            ]
            .concat(),
        )
        .where_the_worker(takes_a_certificate),
        https(
            "client_with_a_revoked_certificate",
            vec![
                client(0).greets(known()),
                client(0).hears_the_alert(AlertDescription::CertificateRevoked),
            ],
        )
        .where_the_worker(revokes_a_certificate),
    ]
}

fn speaks_http1_alone(order: &mut RequestType) {
    if let RequestType::AddHttpsListener(its) = order {
        its.alpn_protocols = vec!["http/1.1".to_owned()];
    }
}

/// What both sides choose: it is in the record.
fn agreements() -> Vec<Conversation> {
    let greet = |offers: Vec<Offer>| -> Vec<Step> {
        let greet = |(number, offer)| [client(number).greets(offer), client(number).ends()];
        (1..).zip(offers).flat_map(greet).collect()
    };
    let speaks = |protocols: &[&'static str]| Offer {
        protocols: protocols.to_vec(),
        ..Offer::to("served")
    };
    let exchanges = |groups: &[NamedGroup]| Offer {
        groups: groups.to_vec(),
        ..Offer::to("served")
    };
    vec![
        https(
            "key_exchanges",
            greet(vec![
                exchanges(&[NamedGroup::X25519]),
                exchanges(&[NamedGroup::X25519MLKEM768, NamedGroup::X25519]),
                // The worker prefers the second one, and asks for another ClientHello.
                exchanges(&[NamedGroup::X25519, NamedGroup::secp384r1]),
                Offer {
                    versions: vec![&TLS12, &TLS13],
                    ..exchanges(&[NamedGroup::secp256r1])
                },
                Offer {
                    versions: vec![&TLS12],
                    ..exchanges(&[NamedGroup::secp384r1])
                },
            ]),
        ),
        https(
            "protocols",
            greet(vec![
                speaks(&["http/1.1", "h2"]),
                speaks(&["h2"]),
                speaks(&["http/1.1"]),
                speaks(&[]),
            ]),
        ),
        https(
            "protocol_that_the_listener_does_not_speak",
            [
                vec![client(0).greets_in_vain(
                    speaks(&["h2"]),
                    "is refused, with the alert NoApplicationProtocol",
                )],
                greet(vec![speaks(&["h2", "http/1.1"])]),
                still_serves(0),
            ]
            .concat(),
        )
        .where_the_worker(speaks_http1_alone),
    ]
}

/// A handshake that does not go as it should.
fn handshakes() -> Vec<Conversation> {
    let first_half = || {
        let hello = hello(&Offer::to("served"));
        hello[..hello.len() / 2].to_vec()
    };
    let half = |steps: Vec<Step>| {
        [
            vec![client(0).connects(), client(0).sends(first_half())],
            steps,
            still_serves(0),
        ]
        .concat()
    };
    vec![
        https(
            "handshake_cut",
            half(vec![client(0).ends(), client(0).hears_the_end()]),
        ),
        // The end comes with the last word of the client, or right behind it.
        https(
            "handshake_and_nothing_else",
            [
                vec![
                    client(0).greets(Offer::to("served")),
                    client(0).ends_at_once(),
                    client(0).hears_the_end(),
                ],
                still_serves(0),
            ]
            .concat(),
        ),
        https(
            "request_with_the_end_of_the_handshake",
            [
                vec![
                    client(0).greets_eagerly(Offer::to("served")),
                    client(0).sends(GET),
                    client(0).ends_at_once(),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                ],
                answers(backend(0), client(0)),
                vec![client(0).hears_the_end()],
            ]
            .concat(),
        ),
        https(
            "handshake_behind_a_proxy_header",
            [
                vec![
                    client(0).connects(),
                    client(0).sends(proxy_header()),
                    client(0).greets(Offer::to("served")),
                ],
                exchange(client(0), backend(0)),
            ]
            .concat(),
        )
        .where_the_worker(upgrades::expects_a_proxy_header),
        https(
            "handshake_reset",
            [
                vec![
                    client(0).connects(),
                    client(0).sends(hello(&Offer::to("served"))),
                    client(0).hears_something(),
                    client(0).resets(),
                ],
                still_serves(0),
            ]
            .concat(),
        ),
        https(
            "handshake_that_does_not_go_on",
            half(vec![
                client(0).hears_nothing_for(SECOND),
                client(0).hears_the_end(),
            ]),
        )
        .within(60, 30, 2),
        https(
            "handshake_that_never_starts",
            [
                vec![
                    client(0).connects(),
                    client(0).hears_nothing_for(SECOND),
                    client(0).hears_the_end(),
                ],
                still_serves(0),
            ]
            .concat(),
        )
        .within(60, 30, 2),
        https(
            "handshake_that_is_no_tls",
            [
                vec![
                    client(0).connects(),
                    // As much as the worker needs to refuse it: a reset for what comes behind
                    // could destroy its alert.
                    client(0).sends("G"),
                    client(0).hears_a_page(),
                ],
                still_serves(0),
            ]
            .concat(),
        ),
        https(
            "handshake_that_the_client_refuses",
            [
                vec![client(0).greets_in_vain(
                    Offer {
                        trusts: false,
                        ..Offer::to("served")
                    },
                    "refuses the worker: invalid peer certificate: UnknownIssuer",
                )],
                still_serves(0),
            ]
            .concat(),
        ),
    ]
}

/// Requests and answers over TLS, and how the connection ends.
fn sessions() -> Vec<Conversation> {
    const BIG: usize = 150_000;
    const CLOSES: &str = "GET / HTTP/1.1\r\nHost: served\r\nConnection: close\r\n\r\n";
    let post = format!("POST / HTTP/1.1\r\nHost: served\r\nContent-Length: {BIG}\r\n\r\n");
    let answer = || {
        both(
            vec![backend(0).sends([ok(BIG).as_bytes(), &speech(BIG)].concat())],
            vec![
                client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                wait(SECOND / 5),
                client(0).hears(speech(BIG)),
            ],
        )
    };
    vec![
        https(
            "bodies_over_tls",
            vec![
                client(0).sends(post),
                backend(0).hears_head("POST / HTTP/1.1\r\n"),
                client(0).sends_to(backend(0), speech(BIG)),
                answer(),
            ],
        ),
        https(
            "close_behind_a_long_answer_over_tls",
            vec![
                client(0).sends(CLOSES),
                backend(0).hears_head("GET / HTTP/1.1\r\n"),
                answer(),
                client(0).hears_the_end(),
            ],
        ),
        https(
            "client_over_tls_that_stops_reading",
            [
                asks(client(0), backend(0)),
                vec![both(
                    vec![backend(0).sends([ok(400_000).as_bytes(), &speech(400_000)].concat())],
                    vec![
                        client(0).hears_head("HTTP/1.1 200 OK\r\n"),
                        wait(SECOND / 2),
                        client(0).hears(speech(400_000)),
                    ],
                )],
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
        https(
            "goodbye_behind_a_request",
            [
                asks(client(0), backend(0)),
                vec![client(0).says_goodbye(), wait(A_MOMENT)],
                answers(backend(0), client(0)),
                vec![client(0).hears_the_end()],
            ]
            .concat(),
        ),
        https(
            "goodbye_between_two_requests",
            [
                exchange(client(0), backend(0)),
                vec![client(0).says_goodbye(), client(0).hears_the_end()],
            ]
            .concat(),
        ),
        https(
            "end_that_the_client_does_not_announce",
            [
                exchange(client(0), backend(0)),
                vec![client(0).ends_at_once(), client(0).hears_the_end()],
            ]
            .concat(),
        ),
        https(
            "record_that_nobody_can_open",
            [
                exchange(client(0), backend(0)),
                vec![
                    client(0).says_nonsense(),
                    client(0).hears_the_alert(AlertDescription::BadRecordMac),
                ],
                still_serves(0),
            ]
            .concat(),
        ),
        https(
            "client_over_tls_that_resets",
            [
                asks(client(0), backend(0)),
                vec![client(0).resets(), backend(0).hears_a_close()],
                still_serves(1),
            ]
            .concat(),
        ),
    ]
}

fn tunnels() -> Vec<Conversation> {
    vec![
        https(
            "tunnel_over_tls",
            [
                upgrades::tunnel(),
                vec![
                    client(0).sends_to(backend(0), speech(200_000)),
                    backend(0).sends_to(client(0), speech(200_000)),
                ],
            ]
            .concat(),
        ),
        https(
            "tunnel_over_tls_that_its_backend_ends",
            [
                upgrades::tunnel(),
                vec![
                    backend(0).sends("bye"),
                    backend(0).ends(),
                    client(0).hears("bye"),
                    client(0).hears_the_end(),
                ],
            ]
            .concat(),
        ),
        https(
            "switch_nobody_asked_for_over_tls",
            [
                asks(client(0), backend(0)),
                vec![backend(0).sends(upgrades::SWITCHES)],
                is_told(client(0), "HTTP/1.1 502 Bad Gateway\r\n"),
                vec![backend(0).hears_a_close()],
                still_serves(1),
            ]
            .concat(),
        )
        .ends_with_counts(&[("http.backend.unsolicited_upgrade", 1)]),
    ]
}
