//! What an order does to a listener and to the sessions that it has: `38-listeners.toml`.

use sozu_command_lib::{
    config::ListenerBuilder,
    proto::command::{
        ActivateListener, CloseSessions, DeactivateListener, ListenerType, RemoveListener,
        SocketAddress, UpdateHttpListenerConfig, request::RequestType,
        response_content::ContentType,
    },
};
use sozu_differential::{
    Conversation, Proxied,
    conversation::{Step, Who, backend, client, http, order, order_in_vain, order_that_tells, tcp},
};

use crate::{GET, answers, asks, exchange, ok};

pub fn all() -> Vec<Conversation> {
    [lives(), patches(), closes()].concat()
}

fn activation(front: SocketAddress) -> RequestType {
    RequestType::ActivateListener(ActivateListener {
        address: front,
        proxy: ListenerType::Http.into(),
        ..Default::default()
    })
}

fn activates() -> Step {
    order(activation)
}

pub fn activates_in_vain() -> Step {
    order_in_vain(activation)
}

pub fn removes() -> Step {
    order(|front| {
        RequestType::RemoveListener(RemoveListener {
            address: front,
            proxy: ListenerType::Http.into(),
            ..Default::default()
        })
    })
}

fn deactivates() -> Step {
    order(|front| {
        RequestType::DeactivateListener(DeactivateListener {
            address: front,
            proxy: ListenerType::Http.into(),
            ..Default::default()
        })
    })
}

fn lives() -> Vec<Conversation> {
    let adds = || {
        order(|front| {
            let its = ListenerBuilder::new_http(front).to_http(None);
            RequestType::AddHttpListener(its.expect("a valid listener"))
        })
    };
    vec![
        // The connections that it has go on.
        http(
            "listener_that_stops_and_listens_again",
            [
                exchange(client(0), backend(0)),
                vec![deactivates(), client(1).connects_in_vain()],
                exchange(client(0), backend(0)),
                vec![activates()],
                exchange(client(1), backend(0)),
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
        http(
            "listener_that_is_removed_and_comes_back",
            [
                exchange(client(0), backend(0)),
                vec![removes(), client(1).connects_in_vain()],
                exchange(client(0), backend(0)),
                vec![adds(), client(1).connects_in_vain(), activates()],
                exchange(client(1), backend(0)),
            ]
            .concat(),
        ),
        http(
            "listener_that_stops_twice",
            [
                vec![
                    deactivates(),
                    order_in_vain(|front| {
                        RequestType::DeactivateListener(DeactivateListener {
                            address: front,
                            proxy: ListenerType::Http.into(),
                            ..Default::default()
                        })
                    }),
                    activates(),
                ],
                exchange(client(0), backend(0)),
            ]
            .concat(),
        ),
    ]
}

/// `client` asks, and the field that names its request is not called `name`.
fn asks_without(client: Who, backend: Who, name: &'static str) -> Vec<Step> {
    [
        vec![
            client.sends(GET),
            backend.hears_head_with("GET / HTTP/1.1\r\n", &[], &[name]),
        ],
        answers(backend, client),
    ]
    .concat()
}

fn patches() -> Vec<Conversation> {
    vec![
        // Who was there before keeps what it came with.
        http(
            "patch_of_a_live_listener",
            [
                asks_without(client(0), backend(0), "x-named"),
                vec![order(|front| {
                    RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                        address: front,
                        sozu_id_header: Some("x-named".to_owned()),
                        ..Default::default()
                    })
                })],
                asks_without(client(1), backend(0), "sozu-id"),
                asks_without(client(0), backend(0), "x-named"),
            ]
            .concat(),
        ),
        http(
            "patch_that_is_refused",
            [
                vec![order_in_vain(|front| {
                    RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                        address: front,
                        sozu_id_header: Some("x-named".to_owned()),
                        answers: [("503".to_owned(), "no page of HTTP".to_owned())].into(),
                        ..Default::default()
                    })
                })],
                asks_without(client(0), backend(0), "x-named"),
            ]
            .concat(),
        ),
    ]
}

fn closes() -> Vec<Conversation> {
    fn closes(backend: Option<&str>, cluster: &str) -> RequestType {
        RequestType::CloseSessions(CloseSessions {
            cluster_id: cluster.to_owned(),
            backend_id: backend.map(ToOwned::to_owned),
            address: None,
        })
    }
    /// Sessions that are closed at once, and sessions that end first what they do.
    fn is_told_of(told: &ContentType, closed: u64, draining: u64) -> bool {
        matches!(told, ContentType::ClosedSessions(its)
            if (its.closed, its.draining) == (closed, draining))
    }
    const ASKS_ANOTHER: &str = "GET / HTTP/1.1\r\nHost: refused-0\r\n\r\n";
    let asks_another = |who: Who, its: Who| {
        [
            vec![
                who.sends(ASKS_ANOTHER),
                its.hears_head("GET / HTTP/1.1\r\n"),
            ],
            answers(its, who),
        ]
        .concat()
    };
    let closes_what_it_names = |name, asked: Step| {
        http(
            name,
            [
                asks(client(0), backend(0)),
                asks(client(2), backend(1)),
                answers(backend(0), client(0)),
                asks_another(client(1), backend(2)),
                vec![
                    asked,
                    client(0).hears_the_end(),
                    // It was at rest, and no session had it.
                    backend(0).hears_the_end(),
                    // This one gets its answer.
                    backend(1).sends(ok(4) + "fine"),
                    client(2).hears_head_with("HTTP/1.1 200 OK\r\n", &["Connection: close"], &[]),
                    client(2).hears("fine"),
                    client(2).hears_the_end(),
                ],
                asks_another(client(1), backend(2)),
            ]
            .concat(),
        )
        // The second one is the order that ends the conversation.
        .ends_with_counts(&[
            ("backend.pool.evicted", 2),
            ("backend.pool.evicted.ordered", 2),
        ])
        .where_every_host_is_served()
    };
    vec![
        closes_what_it_names(
            "sessions_of_a_cluster_that_are_closed",
            order_that_tells(|_| closes(None, "served"), |told| is_told_of(told, 1, 1)),
        ),
        closes_what_it_names(
            "sessions_of_a_backend_that_are_closed",
            order_that_tells(
                |_| closes(Some("only"), "served"),
                |told| is_told_of(told, 1, 1),
            ),
        ),
        tcp(
            "tcp_sessions_that_are_closed",
            Proxied::Nowhere,
            vec![
                client(0).sends("hello"),
                backend(0).hears("hello"),
                order_that_tells(|_| closes(None, "another"), |told| is_told_of(told, 0, 0)),
                client(0).sends("and again"),
                backend(0).hears("and again"),
                order_that_tells(|_| closes(None, "tcp"), |told| is_told_of(told, 1, 0)),
                client(0).hears_the_end(),
                backend(0).hears_the_end(),
            ],
        ),
    ]
}
