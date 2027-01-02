//! Two peers that send bytes to each other: a TCP connection, or what follows a `101`.

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    rc::Rc,
};

use futures::future;
use moonpool_core::LocalProviders;
use sozu_sim::opening;

use super::{Ear, Mouth, SERVED, Shared, Side, Stream, Tally, World, speech, wire};
use crate::{
    certificates,
    scenario::{Asks, End, Header, Proxied, Relay, Source, Talk},
};

/// How many bytes each side received, `None` before it is there: the `101` can still be on
/// its way to the client.
#[derive(Default)]
pub struct Progress {
    client: Option<usize>,
    backend: Option<usize>,
    /// One of them will receive nothing more.
    over: bool,
}

/// A PROXY header for a TCP connection over IPv4.
pub fn proxy_header() -> Vec<u8> {
    let header = Header {
        source: Source::V4,
        additions: 0,
    };
    header.of(0)
}

impl Header {
    /// The one of client `number`.
    pub(super) fn of(self, number: usize) -> Vec<u8> {
        let port = 4_000 + number as u16;
        let v4: (SocketAddr, SocketAddr) = (
            (Ipv4Addr::new(198, 51, 100, 7), port).into(),
            (Ipv4Addr::new(203, 0, 113, 9), 443).into(),
        );
        let (command, (from, to)) = match self.source {
            Source::V4 => (opening::PROXY, v4),
            Source::V6 => {
                let address = |last| Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, last);
                let from = (address(7), port).into();
                (opening::PROXY, (from, (address(9), 443).into()))
            }
            Source::Nobody => (opening::LOCAL, v4),
        };
        // A TLV of a type that everybody may use.
        let additions = match self.additions.checked_sub(3) {
            Some(length) => [vec![0xe0], opening::sized(2, vec![b'.'; length])].concat(),
            None => Vec::new(),
        };
        opening::proxy_header(command, from, to, &additions)
    }
}

/// What the PROXY header in front of `bytes` says, and its length, once all of it is there.
pub(super) fn read_proxy_header(bytes: &[u8]) -> Option<(String, usize)> {
    let (start, rest) = bytes.split_at_checked(16)?;
    let length = usize::from(u16::from_be_bytes([start[14], start[15]]));
    let body = rest.get(..length)?;
    let port = |at: usize| u16::from_be_bytes([body[at], body[at + 1]]);
    let (from, to, additions): (SocketAddr, SocketAddr, _) = match (&start[..12], &start[12..14]) {
        (SIGNATURE, [0x20, _]) => return Some(("PROXY for nobody".to_owned(), 16 + length)),
        (SIGNATURE, [0x21, 0x11]) if length >= 12 => {
            let address = |at: usize| <[u8; 4]>::try_from(&body[at..at + 4]).expect("four bytes");
            let (from, to) = ((address(0), port(8)), (address(4), port(10)));
            (from.into(), to.into(), &body[12..])
        }
        (SIGNATURE, [0x21, 0x21]) if length >= 36 => {
            let address = |at: usize| <[u8; 16]>::try_from(&body[at..at + 16]).expect("sixteen");
            let (from, to) = ((address(0), port(32)), (address(16), port(34)));
            (from.into(), to.into(), &body[36..])
        }
        _ => return Some((format!("no PROXY header: {start:?}"), bytes.len())),
    };
    let mut said = format!("PROXY from {from} to {to}");
    if !additions.is_empty() {
        said += &format!(" and {} bytes more", additions.len());
    }
    Some((said, 16 + length))
}

/// The first bytes of a PROXY header, version 2.
const SIGNATURE: &[u8] = b"\r\n\r\n\0\r\nQUIT\n";

/// One client of a TCP listener.
pub async fn client<P: LocalProviders>(world: &World<P>, number: usize, relay: &Relay) {
    let who = format!("client {number}");
    let play = async {
        let header = relay.header.map(|header| header.of(number));
        let mut first = header.unwrap_or_default();
        let tls = match &relay.asks {
            Some(Asks::InTls(tls)) => Some(tls),
            Some(Asks::AndGoesOn) => {
                first.extend(opening::client_hello(SERVED));
                None
            }
            None => None,
        };
        let reached = wire::reach(world, &who, relay.paces.client, &first, tls).await;
        if let Some(both) = reached {
            converse(world, &who, number, relay.talk, both, Vec::new()).await;
        }
    };
    world.patiently(&who, play).await;
}

/// One connection of the worker to the backend of its TCP cluster.
pub async fn backend<P: LocalProviders>(
    world: &World<P>,
    proxied: Proxied,
    relays: &[Relay],
    stream: Stream<P>,
) {
    let play = async {
        // Nobody knows whose connection it is, so how it reads neither.
        let pace = relays[0].paces.backend;
        let (mut ear, mut mouth) = wire::open(world, Side::Backend, stream, pace);
        let mut rest = Vec::new();
        let mut header = None;
        let has_header = proxied.goes_to_backends();
        let hello = match relays[0].asks {
            Some(Asks::AndGoesOn) => opening::client_hello(SERVED),
            Some(Asks::InTls(_)) | None => Vec::new(),
        };
        while header.is_some() != has_header || rest.len() <= hello.len() {
            match ear.hear().await {
                Ok(bytes) => rest.extend_from_slice(bytes),
                Err(end) => {
                    let line = format!("{} bytes, then {end}", rest.len());
                    return world.say("backend of nobody", line);
                }
            }
            if has_header
                && header.is_none()
                && let Some((said, length)) = read_proxy_header(&rest)
            {
                rest.drain(..length);
                header = Some(said);
            }
        }
        if rest.drain(..hello.len()).ne(hello) {
            world.fail("backend of nobody", "another name came");
        }
        let mut asked_for = None;
        if let Some(Asks::InTls(tls)) = &relays[0].asks {
            let greeted = ear
                .serve(&mut mouth, certificates::SERVED, tls.goodbye, rest)
                .await;
            let heard = match greeted {
                Ok(name) => {
                    asked_for = Some(name);
                    ear.hear().await.map(<[u8]>::to_vec)
                }
                Err(end) => Err(end),
            };
            rest = match heard {
                Ok(bytes) => bytes,
                Err(end) => return world.say("backend of nobody", format!("TLS, then {end}")),
            };
        }
        let number = usize::from(rest[0]);
        let who = format!("backend of {number}");
        if let Some(header) = header {
            // Two workers that name somebody else would agree with each other.
            if let Some(sent) = relays[number].header {
                let told = |source, additions| {
                    let header = Header { source, additions }.of(number);
                    read_proxy_header(&header).expect("all of it").0
                };
                let is_right = match (proxied, sent.source) {
                    // The worker names the proxy, not the addresses that count for nothing.
                    (Proxied::Replaced, Source::Nobody) => header != told(Source::V4, 0),
                    (Proxied::Replaced, source) => header == told(source, 0),
                    (_, source) => header == told(source, sent.additions),
                };
                if !is_right {
                    world.fail(&who, format!("its client sent {sent:?}"));
                }
            }
            world.say(&who, header);
        }
        if let Some(name) = asked_for {
            world.say(&who, format!("a session of TLS with {name}"));
        }
        let Relay { talk, paces, .. } = relays[number];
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
            (End::ClientOnceHeard, Side::Client) => {
                heard
                    .until(|heard| heard.over || heard.backend.is_some())
                    .await;
                false
            }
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
