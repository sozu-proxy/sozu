//! Clients and backends that speak HTTP/1.1.

use std::collections::BTreeMap;

use futures::future;
use moonpool_core::{LocalNetworkProvider, LocalProviders};
use sozu_sim::{
    http1::Kind,
    peer::{
        Head, Part,
        http1::{Reader, chunked, head},
    },
};

use super::{Ear, Ending, Mouth, Shared, Side, Stream, Tally, World, speech, talk, wire};
use crate::scenario::{Body, Client, Exchange, Expects, Fault, Framing, Host, Leave, Pace};

/// The name of the host that `client` asks for.
pub(super) fn host(host: Host, client: usize) -> String {
    match host {
        Host::Served => SERVED.to_owned(),
        Host::Refused => refused(client),
        Host::Unknown => "unknown".to_owned(),
    }
}

/// The host that the backend serves.
pub(crate) const SERVED: &str = "served";

/// The host of `client` whose backend listens on nothing. The worker remembers who refused
/// it, so nobody shares one.
pub(crate) fn refused(client: usize) -> String {
    format!("refused-{client}")
}

/// What a client received so far.
#[derive(Default)]
struct Progress {
    /// Final answers, all of each.
    answers: usize,
    /// The exchange that its backend told to go on.
    go_ahead: Option<usize>,
    over: bool,
}

/// What a client is left with once its last answer came.
enum Rest {
    /// Its connection, which nobody ended.
    Open,
    /// Its connection, and the first bytes of the other protocol.
    Switched(Vec<u8>),
    Ended,
}

/// The tag of the body of a request. The one of its answer comes next.
pub(super) fn tag(client: usize, exchange: usize) -> u8 {
    (client * 32 + exchange * 2) as u8
}

/// One client, from its connect to its end.
pub async fn client<P: LocalProviders>(world: &World<P>, number: usize, client: &Client) {
    let who = format!("client {number}");
    world.sleep(client.late).await;
    let play = async {
        let front = world.places.front.to_string();
        let stream = match world.providers.network().connect(&front).await {
            Ok(stream) => stream,
            Err(error) => return world.fail(&who, format!("cannot connect: {:?}", error.kind())),
        };
        let (mut ear, mut mouth) = wire::open(world, Side::Client, stream, client.paces.client);
        if let Some(tls) = &client.tls {
            match ear.greet(&mut mouth, tls).await {
                Ok(greeting) => world.say(&who, greeting),
                Err(refusal) => {
                    return world.fail(&who, refusal.to_string());
                }
            }
        }
        let progress = Shared::<Progress>::default();
        let ask = ask(world, &who, number, client, mouth, &progress);
        let listen = listen(world, &who, number, client, ear, &progress);
        let (mut mouth, (mut ear, rest)) = future::join(ask, listen).await;
        match rest {
            Rest::Ended => {}
            Rest::Switched(first) => {
                let last = client.exchanges.last().expect("at least one");
                let talk = last.answer.switch.expect("an answer that switches");
                talk::converse(world, &who, number, talk, (ear, mouth), first).await;
            }
            Rest::Open if client.waits_for_the_worker() => {
                let end = ear.hear_the_end().await;
                world.say(&who, end);
                // The worker may have closed already.
                let _ = mouth.end_at_once().await;
            }
            Rest::Open => {
                if client.leave == Leave::Reset {
                    wire::reset(ear, mouth);
                    return world.say(&who, "resets");
                }
                if client.leave == Leave::End
                    && let Err(error) = mouth.end(world).await
                {
                    world.fail(&who, format!("cannot end: {:?}", error.kind()));
                }
                let end = ear.hear_the_end().await;
                world.say(&who, end);
            }
        }
    };
    world.patiently(&who, play).await;
}

/// Write the requests.
async fn ask<P: LocalProviders>(
    world: &World<P>,
    who: &str,
    number: usize,
    client: &Client,
    mut to: Mouth<P>,
    progress: &Shared<Progress>,
) -> Mouth<P> {
    let pace = client.paces.client;
    for (n, exchange) in client.exchanges.iter().enumerate() {
        if !exchange.pipelined {
            progress.until(|its| its.answers >= n || its.over).await;
        }
        let (mut head, body) = request(number, n, exchange);
        if exchange.unfinished {
            head.truncate(head.len() / 2);
        }
        let mut wrote = Ok(());
        let waits = exchange.expects == Expects::Waits;
        if waits {
            wrote = to.say(world, &head, pace).await;
            let may_go_on = |its: &Progress| its.go_ahead == Some(n) || its.answers > n;
            progress.until(|its| may_go_on(its) || its.over).await;
        } else {
            head.extend(&body);
        }
        if wrote.is_ok() {
            let last = if waits { &body } else { &head };
            wrote = to.say(world, last, pace).await;
        }
        if let Err(error) = wrote {
            world.fail(who, format!("cannot ask {n}: {:?}", error.kind()));
            return to;
        }
    }
    if client.leave == Leave::EndEarly && !client.exchanges.iter().any(|its| its.unfinished) {
        // A tunnel is not over when its request is.
        let switches = client
            .exchanges
            .iter()
            .any(|its| its.answer.switch.is_some());
        let ended = match client.waits_for_the_worker() {
            _ if switches => Ok(()),
            true => to.end_at_once().await,
            false => to.end(world).await,
        };
        if let Err(error) = ended {
            world.fail(who, format!("cannot end: {:?}", error.kind()));
        }
    }
    to
}

/// Read the answers.
async fn listen<'a, P: LocalProviders>(
    world: &'a World<P>,
    who: &str,
    number: usize,
    client: &Client,
    mut ear: Ear<'a, P>,
    progress: &Shared<Progress>,
) -> (Ear<'a, P>, Rest) {
    let mut reader = Reader::new(Kind::Response);
    let mut n = 0;
    let mut body = Tally::new(tag(number, n) + 1);
    // The body of an answer that Sōzu makes itself.
    let mut page = None;
    let mut is_inside = false;
    let mut nap = client.nap;
    while n < client.exchanges.len() {
        let exchange = &client.exchanges[n];
        let bodiless = |head: &Head| {
            let status = head.status();
            exchange.method == "HEAD" || status < 200 || status == 204 || status == 304
        };
        match reader.next(bodiless) {
            Err(error) => {
                world.fail(who, format!("{n} is no HTTP: {error}"));
                break;
            }
            Ok(Some(Part::Head(head))) => {
                world.say(who, format!("{n}: {}", words(&head)));
                let heads = &world.heads;
                heads.change(|its| *its.entry((number, n)).or_default() += 1);
                if head.status() == 101 {
                    return (ear, Rest::Switched(reader.into_rest()));
                }
                is_inside = head.status() >= 200;
                if is_inside {
                    match head.fields.iter().find(|(name, _)| name == "x-exchange") {
                        None => page = Some(Vec::new()),
                        Some((_, its)) if *its == format!("{number}.{n}") => {}
                        Some((_, its)) => world.fail(who, format!("{n} got the answer to {its}")),
                    }
                }
                if head.status() == 100 {
                    progress.change(|its| its.go_ahead = Some(n));
                }
            }
            Ok(Some(Part::Body(bytes))) => match &mut page {
                Some(page) => page.extend(bytes),
                None => body.hear(&bytes),
            },
            Ok(Some(Part::End(_))) if !is_inside => {}
            Ok(Some(Part::End(_))) => {
                match page.take() {
                    Some(page) => {
                        world.say(who, format!("{n}: {:?}", String::from_utf8_lossy(&page)))
                    }
                    None => world.weigh(who, format!("{n}: {body}, whole"), &body),
                }
                is_inside = false;
                n += 1;
                body = Tally::new(tag(number, n) + 1);
                progress.change(|its| its.answers = n);
            }
            Ok(None) => {
                let mut most = usize::MAX;
                if let Some(its) = nap.filter(|nap| is_inside && nap.answer == n) {
                    most = exchange
                        .answer
                        .body
                        .size
                        .saturating_sub(body.size + its.left);
                    if most == 0 {
                        world.sleep(its.time).await;
                        (most, nap) = (usize::MAX, None);
                    }
                }
                match ear.hear_at_most(most).await {
                    Ok(bytes) => reader.push(bytes),
                    Err(end) => {
                        if is_inside && end == Ending::End && reader.close() {
                            world.weigh(who, format!("{n}: {body}, whole"), &body);
                        } else if is_inside {
                            // How much of it came depends on how fast this client reads.
                            world.weigh(who, format!("{n}: cut"), &body);
                        }
                        world.say(who, format!("{end}"));
                        break;
                    }
                }
            }
        }
    }
    let rest = match n == client.exchanges.len() {
        true => Rest::Open,
        false => Rest::Ended,
    };
    progress.change(|its| its.over = true);
    (ear, rest)
}

/// One connection of the worker to the backend.
pub async fn backend<P: LocalProviders>(world: &World<P>, clients: &[Client], stream: Stream<P>) {
    let play = async {
        // The first client gives its pace to the backend, which knows nobody yet.
        let pace = clients[0].paces.backend;
        let (ear, mouth) = wire::open(world, Side::Backend, stream, pace);
        serve(world, clients, ear, mouth).await;
    };
    world.patiently("backend", play).await;
}

async fn serve<P: LocalProviders>(
    world: &World<P>,
    clients: &[Client],
    mut ear: Ear<'_, P>,
    mut mouth: Mouth<P>,
) {
    let mut reader = Reader::new(Kind::Request);
    let mut who = "backend of nobody".to_owned();
    let mut asked: Option<(usize, usize, Tally)> = None;
    let mut served = 0;
    let end = loop {
        match reader.next(|_| false) {
            Err(error) => {
                world.fail(&who, format!("no HTTP: {error}"));
                return;
            }
            Ok(Some(Part::Head(head))) => {
                let (client, n) = numbers(&head.start[1]);
                if served == 0 {
                    who = format!("backend of {client}.{n}");
                    ear.pace = clients[client].paces.backend;
                }
                served += 1;
                world.say(&who, format!("{client}.{n}: {}", words(&head)));
                asked = Some((client, n, Tally::new(tag(client, n))));
                let exchange = &clients[client].exchanges[n];
                if exchange.expects == Expects::Waits {
                    let go_ahead = head_of("100 Continue", &[]);
                    if let Err(error) = mouth.say(world, &go_ahead, Pace::QUICK).await {
                        world.fail(&who, format!("cannot write: {:?}", error.kind()));
                    }
                }
            }
            Ok(Some(Part::Body(bytes))) => {
                let (_, _, body) = asked.as_mut().expect("a body has a head");
                body.hear(&bytes);
            }
            Ok(Some(Part::End(_))) => {
                let (client, n, body) = asked.take().expect("an end has a head");
                world.weigh(&who, format!("{client}.{n}: {body}, whole"), &body);
                let its = &clients[client];
                let exchange = &its.exchanges[n];
                let answer = answer(client, n, exchange);
                let wrote = mouth.say(world, &answer.wire, its.paces.backend);
                if let Err(error) = wrote.await {
                    world.fail(&who, format!("cannot answer: {:?}", error.kind()));
                    break ear.hear_the_end().await;
                }
                if let Some(talk) = exchange.answer.switch {
                    let first = reader.into_rest();
                    talk::converse(world, &who, client, talk, (ear, mouth), first).await;
                    return;
                }
                if answer.ends {
                    let heard = |heads: &BTreeMap<_, usize>| heads.get(&(client, n)).copied();
                    let heads = &world.heads;
                    heads
                        .until(|its| heard(its).unwrap_or_default() >= answer.heard)
                        .await;
                    if let Err(error) = mouth.end(world).await {
                        world.fail(&who, format!("cannot end: {:?}", error.kind()));
                    }
                    break ear.hear_the_end().await;
                }
            }
            Ok(None) => match ear.hear().await {
                Ok(bytes) => reader.push(bytes),
                Err(end) => {
                    if let Some((client, n, body)) = &asked {
                        world.weigh(&who, format!("{client}.{n}: {body}, cut"), body);
                    }
                    break end.to_string();
                }
            },
        }
    };
    world.say(&who, end);
}

/// The head of a request and its body, as they cross the network.
fn request(client: usize, n: usize, exchange: &Exchange) -> (Vec<u8>, Vec<u8>) {
    let mut fields = vec![("host", host(exchange.host, client))];
    fields.extend(padding(exchange.padding));
    let body = body(exchange.body, tag(client, n), &mut fields);
    if exchange.expects != Expects::Nothing {
        fields.push(("expect", "100-continue".to_owned()));
    }
    if exchange.answer.switch.is_some() {
        fields.push(("connection", "upgrade".to_owned()));
        fields.push(("upgrade", "echo".to_owned()));
    } else if exchange.last {
        fields.push(("connection", "close".to_owned()));
    }
    let start = format!("{} /{client}/{n} HTTP/1.1", exchange.method);
    (head(&start, &fields), body)
}

/// What a backend does for an exchange.
struct Written {
    wire: Vec<u8>,
    /// It ends its stream behind it.
    ends: bool,
    /// But not before the client has so many heads.
    heard: usize,
}

fn answer(client: usize, n: usize, exchange: &Exchange) -> Written {
    let answer = &exchange.answer;
    let mut wire = Vec::new();
    // Where each head ends. The client may have one already.
    let mut heads = match exchange.expects {
        Expects::Waits => vec![0],
        Expects::Nothing | Expects::GoesOn => Vec::new(),
    };
    if exchange.expects == Expects::GoesOn {
        wire.extend(head_of("100 Continue", &[]));
        heads.push(wire.len());
    }
    if answer.hints {
        let link = ("link", "</style.css>; rel=preload".to_owned());
        wire.extend(head_of("103 Early Hints", &[link]));
        heads.push(wire.len());
    }
    if answer.switch.is_some() {
        let fields = [
            ("connection", "upgrade".to_owned()),
            ("upgrade", "echo".to_owned()),
        ];
        wire.extend(head_of("101 Switching Protocols", &fields));
        return Written {
            wire,
            ends: false,
            heard: 0,
        };
    }
    let mut fields = vec![("x-exchange", format!("{client}.{n}"))];
    fields.extend(padding(answer.padding));
    let has_none = matches!(answer.status, 204 | 304);
    let body = match has_none {
        true => Vec::new(),
        false => body(answer.body, tag(client, n) + 1, &mut fields),
    };
    if answer.last {
        fields.push(("connection", "close".to_owned()));
    }
    wire.extend(head_of(&format!("{} Whatever", answer.status), &fields));
    heads.push(wire.len());
    if exchange.method != "HEAD" {
        wire.extend(body);
    }
    let of_it = |thousandths: usize| wire.len() * thousandths / 1000;
    let (size, ends, waits) = match answer.fault {
        Some(Fault::Cut { at, heard }) => (of_it(at), true, heard),
        Some(Fault::Silence(at)) => (of_it(at), false, false),
        None => {
            let ends = answer.last || answer.body.framing == Framing::Close;
            (wire.len(), ends, false)
        }
    };
    wire.truncate(size);
    let heard = heads.iter().filter(|end| waits && **end <= size).count();
    Written { wire, ends, heard }
}

/// A body as it crosses the network, and the field that says how long it is.
fn body(body: Body, tag: u8, fields: &mut Vec<(&str, String)>) -> Vec<u8> {
    match body.framing {
        Framing::None => Vec::new(),
        Framing::Close => speech(tag, body.size),
        Framing::Length => {
            fields.push(("content-length", body.size.to_string()));
            speech(tag, body.size)
        }
        Framing::Chunked(size) => {
            fields.push(("transfer-encoding", "chunked".to_owned()));
            chunked(&speech(tag, body.size), size, &[])
        }
    }
}

const PADDING: &str = "x-padding";

pub(super) fn padding(size: usize) -> Option<(&'static str, String)> {
    (size > 0).then(|| (PADDING, "x".repeat(size)))
}

fn head_of(status: &str, fields: &[(&str, String)]) -> Vec<u8> {
    head(&format!("HTTP/1.1 {status}"), fields)
}

/// The client and the exchange that a target names.
pub(super) fn numbers(target: &str) -> (usize, usize) {
    let mut numbers = target
        .trim_start_matches('/')
        .split('/')
        .map(|number| number.parse().expect("the target of a client"));
    let mut next = || numbers.next().expect("two numbers");
    (next(), next())
}

pub(super) fn words(head: &Head) -> String {
    let mut words = head.start.join(" ");
    for (name, value) in &head.fields {
        let value = match name.as_str() {
            // No two runs share a port.
            "x-forwarded-port" => "PORT".to_owned(),
            PADDING if value.bytes().all(|b| b == b'x') => format!("{} bytes", value.len()),
            _ => value.to_owned(),
        };
        words += &format!(" | {name}: {value}");
    }
    words
}
