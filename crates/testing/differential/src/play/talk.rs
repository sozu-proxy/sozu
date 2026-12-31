//! Two peers that send bytes to each other: a TCP connection, or what follows a `101`.

use std::{net::SocketAddr, rc::Rc};

use futures::future;
use moonpool_core::{LocalNetworkProvider, LocalProviders};

use super::{Ear, Ending, Mouth, Shared, Side, Stream, Tally, World, speech, wire};
use crate::scenario::{End, Pace, Paces, Proxied, Talk};

/// How many bytes each side received, `None` before it is there: the `101` can still be on
/// its way to the client.
#[derive(Default)]
pub struct Progress {
    client: Option<usize>,
    backend: Option<usize>,
    /// One of them will receive nothing more.
    over: bool,
}

/// The first bytes of a PROXY header, version 2.
const SIGNATURE: &[u8] = b"\r\n\r\n\0\r\nQUIT\n";
pub(super) const PROXY_HEADER: usize = 28;

/// A PROXY header for a TCP connection over IPv4, as its specification has it.
pub fn proxy_header() -> Vec<u8> {
    let mut header = SIGNATURE.to_vec();
    header.extend([0x21, 0x11, 0, 12]);
    header.extend([198, 51, 100, 7]);
    header.extend([203, 0, 113, 9]);
    header.extend(4000_u16.to_be_bytes());
    header.extend(443_u16.to_be_bytes());
    header
}

/// The two addresses that `header` gives.
pub(super) fn read_proxy_header(header: &[u8]) -> String {
    let (signature, rest) = header.split_at(SIGNATURE.len());
    if signature != SIGNATURE || rest[..4] != [0x21, 0x11, 0, 12] {
        return format!("no PROXY header: {header:?}");
    }
    let address = |ip: &[u8], port: &[u8]| {
        let ip: [u8; 4] = ip.try_into().expect("four bytes");
        let port = u16::from_be_bytes(port.try_into().expect("two bytes"));
        SocketAddr::from((ip, port))
    };
    let from = address(&rest[4..8], &rest[12..14]);
    let to = address(&rest[8..12], &rest[14..16]);
    format!("PROXY from {from} to {to}")
}

/// One client of a TCP listener.
pub async fn client<P: LocalProviders>(
    world: &World<P>,
    number: usize,
    proxied: Proxied,
    talk: Talk,
    pace: Pace,
) {
    let who = format!("client {number}");
    let play = async {
        let front = world.places.front.to_string();
        let stream = match world.providers.network().connect(&front).await {
            Ok(stream) => stream,
            Err(error) => return world.fail(&who, format!("cannot connect: {:?}", error.kind())),
        };
        let (ear, mut mouth) = wire::open(world, Side::Client, stream, pace);
        if matches!(proxied, Proxied::FromClient | Proxied::Through)
            && let Err(error) = mouth.say(world, &proxy_header(), pace).await
        {
            return world.fail(&who, format!("cannot write: {:?}", error.kind()));
        }
        converse(world, &who, number, talk, (ear, mouth), Vec::new()).await;
    };
    world.patiently(&who, play).await;
}

/// One connection of the worker to the backend of its TCP cluster.
pub async fn backend<P: LocalProviders>(
    world: &World<P>,
    proxied: Proxied,
    talks: &[(Talk, Paces)],
    stream: Stream<P>,
) {
    let play = async {
        // Nobody knows whose connection it is, so how it reads neither.
        let pace = talks[0].1.backend;
        let (mut ear, mouth) = wire::open(world, Side::Backend, stream, pace);
        let mut first = Vec::new();
        let has_header = matches!(proxied, Proxied::ToBackend | Proxied::Through);
        let header = if has_header { PROXY_HEADER } else { 0 };
        while first.len() <= header {
            match ear.hear().await {
                Ok(bytes) => first.extend_from_slice(bytes),
                Err(end) => {
                    let line = format!("{} bytes, then {end}", first.len());
                    return world.say("backend of nobody", line);
                }
            }
        }
        let rest = first.split_off(header);
        let number = usize::from(rest[0]);
        let who = format!("backend of {number}");
        if has_header {
            world.say(&who, read_proxy_header(&first));
        }
        let (talk, paces) = talks[number];
        ear.pace = paces.backend;
        converse(world, &who, number, talk, (ear, mouth), rest).await;
    };
    world.patiently("backend", play).await;
}

/// The part of one side in `talk`: the one of `ear`. `first` came already.
pub(super) async fn converse<P: LocalProviders>(
    world: &World<P>,
    who: &str,
    number: usize,
    talk: Talk,
    (mut ear, mut mouth): (Ear<'_, P>, Mouth<P>),
    first: Vec<u8>,
) {
    let side = ear.side;
    let heard = {
        let mut talks = world.talks.borrow_mut();
        Rc::clone(talks.entry(number).or_default())
    };
    let up = number as u8;
    let down = up + 100;
    let (mine, theirs) = match side {
        Side::Client => (speech(up, talk.up), Tally::new(down)),
        Side::Backend => (speech(down, talk.down), Tally::new(up)),
    };
    let ended = Shared::<bool>::default();
    let pace = ear.pace;

    let speak = async {
        if let Err(error) = mouth.say(world, &mine, pace).await {
            world.fail(who, format!("cannot write: {:?}", error.kind()));
            return (mouth, false);
        }
        let resets = match (talk.end, side) {
            (End::ClientEarly, Side::Client) | (End::BackendEarly, Side::Backend) => false,
            (End::Client, Side::Client) | (End::Backend, Side::Backend) => {
                let has_everything = |heard: &Progress| match side {
                    Side::Client => heard.client >= Some(talk.down),
                    Side::Backend => heard.backend >= Some(talk.up),
                };
                heard
                    .until(|heard| heard.over || has_everything(heard))
                    .await;
                false
            }
            (End::ClientResets, Side::Client) | (End::BackendResets, Side::Backend) => {
                let all = |heard: &Progress| {
                    heard.client >= Some(talk.down) && heard.backend >= Some(talk.up)
                };
                heard.until(|heard| heard.over || all(heard)).await;
                true
            }
            _ => {
                ended.until(|ended| *ended).await;
                false
            }
        };
        if !resets && let Err(error) = mouth.end(world).await {
            world.fail(who, format!("cannot end: {:?}", error.kind()));
        }
        (mouth, resets)
    };
    let listen = async {
        let mut theirs = theirs;
        theirs.hear(&first);
        let count = |size| {
            heard.change(|heard| match side {
                Side::Client => heard.client = Some(size),
                Side::Backend => heard.backend = Some(size),
            });
        };
        count(theirs.size);
        let end = loop {
            match ear.hear().await {
                Ok(bytes) => {
                    theirs.hear(bytes);
                    count(theirs.size);
                }
                // `Pipe::close` (`crates/proto/src/protocol/pipe.rs`) drops the `close_notify`
                // that a full socket has no room for, so it depends on who is faster.
                Err(Ending::Cut) => break Ending::End,
                Err(end) => break end,
            }
        };
        heard.change(|heard| heard.over = true);
        ended.change(|ended| *ended = true);
        (theirs, end)
    };

    // The one who resets does not wait for an answer.
    let resets = matches!(
        (talk.end, side),
        (End::ClientResets, Side::Client) | (End::BackendResets, Side::Backend)
    );
    if resets {
        let mut listen = Box::pin(listen);
        let speak = std::pin::pin!(speak);
        match future::select(speak, &mut listen).await {
            future::Either::Left(((mouth, true), _)) => {
                drop(listen);
                wire::reset(ear, mouth);
                world.say(who, "received everything, and resets");
            }
            future::Either::Left(((_, false), _)) => {}
            future::Either::Right(((theirs, end), _)) => {
                world.weigh(who, format!("received {theirs}, then {end}"), &theirs);
            }
        }
        return;
    }
    let ((_mouth, _), (theirs, end)) = future::join(speak, listen).await;
    world.weigh(who, format!("received {theirs}, then {end}"), &theirs);
}
