//! Which client a worker takes, which connection it closes to make room, and who waits:
//! `37-admission.toml`.

use std::net::SocketAddr;

use sozu_command_lib::proto::command::{ServerConfig, request::RequestType};
use sozu_differential::{
    Conversation, Proxied,
    conversation::{Step, Who, backend, client, counts, http, order, proxy_header, tcp, wait},
};
use sozu_sim::opening;

use crate::{A_MOMENT, GET, answers, asks, exchange, is_told, still_serves, upgrades};

pub fn all() -> Vec<Conversation> {
    [connections(), buffers(), sources(), slots()].concat()
}

/// So small a worker keeps no connection to a backend at rest: its clients may need the
/// descriptor.
fn holds_two_clients(config: &mut ServerConfig) {
    config.max_connections = 2;
}

/// The same. Of two clients that spoke, it closes the one that rests for longer.
fn holds_two_clients_and_evicts(config: &mut ServerConfig) {
    holds_two_clients(config);
    config.evict_on_queue_full = Some(true);
}

/// Two for each of three clients.
fn holds_six_buffers(config: &mut ServerConfig) {
    (config.min_buffers, config.max_buffers) = (1, 6);
}

fn holds_six_buffers_and_evicts(config: &mut ServerConfig) {
    holds_six_buffers(config);
    config.evict_on_queue_full = Some(true);
}

/// Behind `its_first_step` the worker has accepted this client, its `nth`, before anybody else
/// comes: of two that it accepts in one turn, it takes the last one first.
fn is_here(its_first_step: Step, nth: i64) -> Vec<Step> {
    vec![
        its_first_step,
        counts(&[("listener.accepted.total", nth)]),
        wait(A_MOMENT),
    ]
}

/// `who` asks something, and the worker does not accept it.
fn waits_outside(who: Who) -> Vec<Step> {
    vec![who.sends(GET), who.hears_nothing_for(A_MOMENT)]
}

fn leaves(who: Who) -> Vec<Step> {
    vec![who.ends(), who.hears_the_end()]
}

/// An exchange whose connection to the backend ends with it.
fn exchange_on_its_own(client: Who, backend: Who) -> Vec<Step> {
    [exchange(client, backend), vec![backend.hears_the_end()]].concat()
}

fn connections() -> Vec<Conversation> {
    let two_clients = || {
        [
            exchange_on_its_own(client(0), backend(0)),
            exchange_on_its_own(client(1), backend(1)),
        ]
        .concat()
    };
    vec![
        // It accepts again below nine tenths of its limit, which is once it has nobody here.
        http(
            "worker_that_is_full",
            [
                two_clients(),
                vec![client(2).connects(), client(2).hears_a_close()],
                waits_outside(client(3)),
                leaves(client(0)),
                vec![client(3).hears_nothing_for(A_MOMENT)],
                exchange(client(1), backend(2)),
                leaves(client(1)),
                vec![backend(3).hears_head("GET / HTTP/1.1\r\n")],
                answers(backend(3), client(3)),
                still_serves(4),
            ]
            .concat(),
        )
        .where_the_worker_has(holds_two_clients),
        // Nothing says that the second one came: the worker has to look.
        http(
            "clients_that_wait_outside_a_full_worker",
            [
                two_clients(),
                vec![client(2).connects(), client(2).hears_a_close()],
                waits_outside(client(3)),
                vec![client(4).connects()],
                leaves(client(0)),
                leaves(client(1)),
                vec![backend(2).hears_head("GET / HTTP/1.1\r\n")],
                answers(backend(2), client(3)),
                exchange(client(4), backend(3)),
            ]
            .concat(),
        )
        .where_the_worker_has(holds_two_clients),
        http(
            "silent_connections_that_make_room",
            [
                is_here(client(0).connects(), 1),
                is_here(client(1).connects(), 2),
                asks(client(2), backend(0)),
                vec![client(0).hears_a_close()],
                answers(backend(0), client(2)),
                asks(client(3), backend(1)),
                vec![client(1).hears_a_close()],
                answers(backend(1), client(3)),
                // The two that are left spoke.
                vec![client(4).connects(), client(4).hears_a_close()],
                exchange(client(2), backend(2)),
                exchange(client(3), backend(3)),
            ]
            .concat(),
        )
        .where_the_worker_has(holds_two_clients),
        http(
            "connection_that_rests_and_makes_room",
            [
                two_clients(),
                exchange(client(0), backend(2)),
                asks(client(2), backend(3)),
                vec![client(1).hears_a_close()],
                answers(backend(3), client(2)),
                exchange(client(0), backend(4)),
            ]
            .concat(),
        )
        .where_the_worker_has(holds_two_clients_and_evicts),
    ]
}

fn buffers() -> Vec<Conversation> {
    let speaks = |who: Who| vec![who.sends(GET)];
    vec![
        // It was accepted while there were buffers, and asks for its own once there are none.
        http(
            "clients_that_give_their_buffers",
            [
                is_here(client(0).connects(), 1),
                (1..4)
                    .flat_map(|n| is_here(client(n).sends(proxy_header()), n as i64 + 1))
                    .collect(),
                vec![client(0).sends(proxy_header())],
                speaks(client(0)),
                vec![
                    client(1).hears_a_close(),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                ],
                answers(backend(0), client(0)),
                speaks(client(3)),
                vec![backend(0).hears_head("GET / HTTP/1.1\r\n")],
                answers(backend(0), client(3)),
            ]
            .concat(),
        )
        .where_the_worker(upgrades::expects_a_proxy_header)
        .where_the_worker_has(holds_six_buffers_and_evicts),
        http(
            "worker_without_a_buffer",
            [
                (0..3)
                    .flat_map(|n| exchange(client(n), backend(0)))
                    .collect(),
                vec![client(3).connects(), client(3).hears_a_close()],
                waits_outside(client(4)),
                leaves(client(1)),
                vec![backend(0).hears_head("GET / HTTP/1.1\r\n")],
                answers(backend(0), client(4)),
                exchange(client(0), backend(0)),
            ]
            .concat(),
        )
        .where_the_worker_has(holds_six_buffers),
    ]
}

/// The PROXY header of a client of this host.
pub fn comes_from(host: u8) -> Vec<u8> {
    let source = SocketAddr::from(([198, 51, 100, host], 4000));
    let front = SocketAddr::from(([203, 0, 113, 9], 443));
    opening::proxy_header(opening::PROXY, source, front, &[])
}

fn sources() -> Vec<Conversation> {
    let one_each = || order(|_| RequestType::SetMaxConnectionsPerIp(1));
    let asks_from = |who: Who, host: u8| who.sends([comes_from(host), GET.into()].concat());
    let calls_from = |who: Who, host: u8| who.sends([comes_from(host), b"hello".into()].concat());
    vec![
        http(
            "source_that_has_its_connection",
            [
                vec![
                    one_each(),
                    asks_from(client(0), 1),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                    asks_from(client(1), 1),
                ],
                is_told(client(1), "HTTP/1.1 429 "),
                vec![
                    asks_from(client(2), 2),
                    backend(1).hears_head("GET / HTTP/1.1\r\n"),
                ],
                answers(backend(1), client(2)),
                answers(backend(0), client(0)),
                leaves(client(0)),
                // The connection that came back last.
                vec![
                    asks_from(client(3), 1),
                    backend(0).hears_head("GET / HTTP/1.1\r\n"),
                ],
                answers(backend(0), client(3)),
            ]
            .concat(),
        )
        .where_the_worker(upgrades::expects_a_proxy_header),
        tcp(
            "tcp_source_that_has_its_connection",
            Proxied::FromClient,
            [
                vec![
                    one_each(),
                    calls_from(client(0), 1),
                    backend(0).hears("hello"),
                    calls_from(client(1), 1),
                    client(1).hears_a_close(),
                    calls_from(client(2), 2),
                    backend(1).hears("hello"),
                ],
                vec![
                    client(0).ends(),
                    backend(0).hears_the_end(),
                    client(0).hears_the_end(),
                    calls_from(client(3), 1),
                    backend(2).hears("hello"),
                ],
            ]
            .concat(),
        ),
    ]
}

/// A session takes the place that another one left, with its number. What a client left when
/// it was served goes to the next one, and what it left before closes.
fn slots() -> Vec<Conversation> {
    vec![http(
        "sessions_that_take_the_place_of_others",
        (0..3)
            .flat_map(|n| {
                [
                    asks(client(3 * n), backend(n)),
                    vec![client(3 * n).resets(), backend(n).hears_a_close()],
                    exchange(client(3 * n + 1), backend(n + 1)),
                    vec![client(3 * n + 1).resets()],
                    exchange(client(3 * n + 2), backend(n + 1)),
                    exchange(client(3 * n + 2), backend(n + 1)),
                ]
                .concat()
            })
            .collect(),
    )]
}
