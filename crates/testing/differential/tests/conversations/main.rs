//! The behaviours of `ci/parity/behaviours/` in which the runtime has a part, as
//! conversations: how bytes are cut, how a connection ends, what a deadline does, which
//! connection a request takes. Each is played on mio and on Moonpool, and
//! `.github/scripts/check_parity.py` refuses one that no behaviour names.

mod backends;
mod choices;
mod closing;
mod counts;
mod forwarded;
mod http2;
mod listeners;
mod main_process;
mod messages;
mod pages;
mod policies;
mod reuse;
mod room;
mod stops;
mod tcp;
mod tls;
mod udp;
mod upgrades;

use std::{collections::BTreeSet, net::SocketAddr, time::Duration};

use sozu_differential::{
    conversation::{Step, Who, backend, client},
    play_conversations,
};
use sozu_sim::opening;

const SECOND: Duration = Duration::from_secs(1);
/// Long enough for what is on its way to arrive.
const A_MOMENT: Duration = Duration::from_millis(30);

const GET: &str = "GET / HTTP/1.1\r\nHost: served\r\n\r\n";
/// Nobody serves this one, unless a conversation says so.
const TO_THE_OTHER_HOST: &str = "GET / HTTP/1.1\r\nHost: refused-0\r\n\r\n";
const POST_CHUNKED: &str = "POST / HTTP/1.1\r\nHost: served\r\nTransfer-Encoding: chunked\r\n\r\n";

#[test]
fn seed_sweep() {
    let conversations = [
        tcp::all(),
        messages::all(),
        upgrades::all(),
        reuse::all(),
        closing::all(),
        stops::all(),
        room::all(),
        listeners::all(),
        main_process::all(),
        backends::all(),
        tls::all(),
        http2::all(),
        choices::all(),
        policies::all(),
        forwarded::all(),
        pages::all(),
        counts::all(),
        udp::all(),
    ]
    .concat();
    let names: BTreeSet<_> = conversations.iter().map(|its| its.name).collect();
    assert_eq!(names.len(), conversations.len(), "two have the same name");
    play_conversations(conversations);
}

/// The PROXY header of a proxy that speaks for nobody, as for a health check.
pub fn local_proxy_header() -> Vec<u8> {
    let nowhere = SocketAddr::from(([0, 0, 0, 0], 0));
    opening::proxy_header(opening::LOCAL, nowhere, nowhere, &[])
}

/// The head of an answer of `length` bytes.
fn ok(length: usize) -> String {
    format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n")
}

/// `client` sends a `GET`, which comes to `backend`.
fn asks(client: Who, backend: Who) -> Vec<Step> {
    vec![client.sends(GET), backend.hears_head("GET / HTTP/1.1\r\n")]
}

/// `backend` answers the request that it has, and `client` hears it.
fn answers(backend: Who, client: Who) -> Vec<Step> {
    vec![
        backend.sends(format!("{}fine", ok(4))),
        client.hears_head("HTTP/1.1 200 OK\r\n"),
        client.hears("fine"),
    ]
}

/// A request and its answer, on connections that stay open.
fn exchange(client: Who, backend: Who) -> Vec<Step> {
    [asks(client, backend), answers(backend, client)].concat()
}

/// `client` gets a page of Sōzu, which starts with `status`, and the connection ends.
fn is_told(client: Who, status: &'static str) -> Vec<Step> {
    vec![client.hears_head(status), client.hears_a_page()]
}

/// The worker still serves another client. Its backend is the connection `number`.
fn still_serves(number: usize) -> Vec<Step> {
    exchange(client(9), backend(number))
}
