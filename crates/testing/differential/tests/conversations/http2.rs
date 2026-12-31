//! Connections that carry several exchanges: families 510 to 530, where the runtime has a
//! part.

mod backends;
mod closing;
mod deadlines;
mod full;
mod halves;
mod messages;

use sozu_command_lib::proto::command::request::RequestType;
use sozu_differential::{
    Conversation,
    conversation::{Act, On, Step, Who},
};
use sozu_sim::{
    http2::{DATA, Frame},
    peer::http2::Settings,
};

/// The codes of RFC 9113 §7.
const NO_ERROR: u32 = 0;
const PROTOCOL_ERROR: u32 = 1;
const INTERNAL_ERROR: u32 = 2;
const SETTINGS_TIMEOUT: u32 = 4;
const STREAM_CLOSED: u32 = 5;
const FRAME_SIZE_ERROR: u32 = 6;
const REFUSED_STREAM: u32 = 7;
pub const CANCEL: u32 = 8;

/// What a side that gives up on no stream yet says in GOAWAY (RFC 9113 §6.8).
const ANY_STREAM: u32 = (1 << 31) - 1;

pub fn all() -> Vec<Conversation> {
    [
        messages::all(),
        backends::all(),
        closing::all(),
        deadlines::all(),
        full::all(),
        halves::all(),
    ]
    .concat()
}

/// `client` asks for `/` and `backend` hears it.
fn asks(client: On, backend: On) -> Vec<Step> {
    vec![
        client.asks("GET /"),
        backend.hears_head("GET /"),
        backend.hears_the_end(),
    ]
}

/// `backend` answers `bytes`, and `client` hears them.
fn answers(backend: On, client: On, bytes: &[u8]) -> Vec<Step> {
    vec![
        backend.answers_with("200", &[], false),
        client.hears_head("HTTP/2 200"),
        backend.ends_with_to(client, bytes),
    ]
}

/// The two, and the connections stay open.
fn exchange(client: On, backend: On) -> Vec<Step> {
    [asks(client, backend), answers(backend, client, b"fine")].concat()
}

/// A client whose windows and streams are these.
fn small(initial_window: u32) -> Settings {
    Settings {
        initial_window,
        ..Settings::default()
    }
}

/// The request goes to the second host, which only some conversations serve.
pub fn asks_the_other_host(client: On) -> Step {
    client.does(Act::Head(
        ["GET", "/", "HTTP/1.1"],
        vec![("host", "refused-0".to_owned())],
        true,
    ))
}

/// `who` writes this frame, whatever HTTP/2 says of it.
fn writes(who: Who, frame: Frame) -> Step {
    let mut wire = Vec::new();
    frame.write(&mut wire);
    who.sends(wire)
}

fn data(stream: u32, flags: u8, payload: &[u8]) -> Frame {
    Frame {
        kind: DATA,
        flags,
        stream,
        payload: payload.into(),
    }
}

/// Change what both kinds of listeners that speak HTTP/2 have.
macro_rules! listener {
    ($order:expr, $its:ident => $change:expr) => {
        match $order {
            RequestType::AddHttpListener($its) => $change,
            RequestType::AddHttpsListener($its) => $change,
            _ => {}
        }
    };
}
use listener;

fn resets_idle_streams(order: &mut RequestType) {
    listener!(order, its => its.h2_stream_idle_timeout_seconds = Some(2));
}
