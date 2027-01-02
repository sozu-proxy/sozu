//! Clients and backends of which one speaks HTTP/2 at least.

use std::collections::{BTreeMap, BTreeSet};

use futures::{
    FutureExt, StreamExt,
    future::{self, Either, join_all},
    select_biased,
    stream::FuturesUnordered,
};
use moonpool_core::LocalProviders;
use sozu_sim::{
    http1::Kind,
    peer::{Chat, Endpoint, Event, Head, Part, http1::chunked},
};

use super::{
    Ear, Ending, Mouth, Shared, Side, Stream, Tally, World,
    http::{host, numbers, padding, tag, words},
    speech, wire,
};
use crate::{
    calls::{Call, Caller, Calls, Content, Mishap, Parts, Speaks},
    scenario::Pace,
};

/// After so many pauses in what it says, a peer that speaks in small pieces goes on without
/// one.
const SLOW_WORDS: usize = 3;

/// Why nobody is to blame for the end of a connection (RFC 9113 §7).
const NO_ERROR: u32 = 0;

/// Behind this one, no stream is refused: each one that came gets its answer (RFC 9113 §6.8).
const ANY_STREAM: u32 = (1 << 31) - 1;

/// What clients and backends know of each other's calls.
#[derive(Default)]
pub(super) struct Progress {
    /// How many of each wave a backend has, by client and number of the wave.
    waves: BTreeMap<(usize, usize), usize>,
    /// How much of the body of its answer a client has.
    came: BTreeMap<(usize, usize), usize>,
    /// Those that are over for their client.
    over: BTreeSet<(usize, usize)>,
    /// Those of which nothing is on its way to the worker any more, where the client cannot
    /// tell: its backend does not answer, or the head of the answer says how long it is.
    settled: BTreeSet<(usize, usize)>,
}

/// One side of a connection, for all its tasks.
struct Line {
    speaks: Speaks,
    endpoint: Box<dyn Endpoint>,
    /// The streams that something is still to come on.
    live: BTreeSet<u32>,
    /// The calls that nobody waits for any more.
    done: BTreeSet<usize>,
    /// The calls that came and that nobody took care of, with their streams.
    asked: Vec<(usize, usize, u32)>,
    /// Nothing more is to say.
    hangs_up: bool,
    /// The other side ended the connection.
    is_over: bool,
}

/// How much of a body to write.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Share {
    All,
    FirstHalf,
    Rest,
}

impl Line {
    fn new(speaks: Speaks, kind: Kind, is_secure: bool) -> Shared<Line> {
        Shared::new(Line {
            speaks,
            endpoint: speaks.endpoint(kind, is_secure),
            live: BTreeSet::new(),
            done: BTreeSet::new(),
            asked: Vec::new(),
            hangs_up: false,
            is_over: false,
        })
    }

    /// Write the head of a message. Its answer says whether a body follows.
    fn head(
        &mut self,
        stream: u32,
        start: [&str; 3],
        mut fields: Vec<(&'static str, String)>,
        body: Option<Content>,
        is_bare: bool,
    ) {
        if let Some(body) = body {
            if body.is_measured {
                fields.push(("content-length", body.size.to_string()));
            } else if !self.speaks.is_http2() {
                fields.push(("transfer-encoding", "chunked".to_owned()));
            }
        }
        self.endpoint
            .head(stream, start, &fields, body.is_none() || is_bare);
    }

    fn body(&mut self, stream: u32, content: Content, tag: u8, share: Share) {
        let all = speech(tag, content.size);
        let (first, rest) = all.split_at(content.size / 2);
        let bytes = match share {
            Share::All => &all,
            Share::FirstHalf => first,
            Share::Rest => rest,
        };
        let trailers = match content.has_trailers {
            true => vec![("x-tail", format!("behind {tag}"))],
            false => Vec::new(),
        };
        let is_last = share != Share::FirstHalf;
        let end = is_last.then_some(&trailers[..]);
        if self.speaks.is_http2() || content.is_measured {
            return self.endpoint.body(stream, bytes, end);
        }
        let mut chunks = chunked(bytes, content.chunk, end.unwrap_or_default());
        // The first half stops at its last byte, before the end of its chunk: a client that
        // has this byte may leave at once, so nothing can be on its way behind it.
        let behind = b"\r\n";
        match share {
            Share::FirstHalf if bytes.is_empty() => chunks.clear(),
            Share::FirstHalf => {
                chunks.truncate(chunks.len() - behind.len() - b"0\r\n\r\n".len());
            }
            Share::Rest if !first.is_empty() => drop(chunks.splice(0..0, *behind)),
            Share::Rest | Share::All => {}
        }
        self.endpoint.body(stream, &chunks, end);
    }

    /// Give up on a stream, or on the connection when it has only one.
    fn give_up(&mut self, stream: u32, code: u32) {
        self.live.remove(&stream);
        if !self.endpoint.reset(stream, code) {
            self.hangs_up = true;
        }
    }

    /// Let the other side go on, where this one has read enough.
    fn open_windows(&mut self) {
        let Speaks::Http2(habits) = self.speaks else {
            return;
        };
        let streams = self.live.iter().map(|stream| (*stream, habits.opens));
        for (stream, size) in std::iter::once((0, habits.opens_all)).chain(streams) {
            let least = match habits.waits_for_the_last_byte {
                true => 0,
                false => size as usize / 2,
            };
            if self.endpoint.window(stream, usize::MAX) <= least {
                self.endpoint.open_window(stream, size);
            }
        }
    }
}

/// Wait until the worker read everything that this side wrote. Over HTTP/1.1 nothing says so.
async fn settle(line: &Shared<Line>) {
    if line.change(|its| its.speaks.is_http2()) {
        line.change(|its| its.endpoint.chat(Chat::Ping));
        line.until(|its| its.is_over || its.endpoint.is_acknowledged())
            .await;
    }
}

/// The name of the client of a call in a record.
fn asks(client: usize, n: usize) -> String {
    format!("client {client}, {n}")
}

/// The one of its backend.
fn serves(client: usize, n: usize) -> String {
    format!("backend of {client}.{n}")
}

/// Write what `line` has to say, until it hangs up.
async fn speak<P: LocalProviders>(
    world: &World<P>,
    line: &Shared<Line>,
    (side, mut mouth): (Side, Mouth<P>),
    pace: Pace,
) -> Mouth<P> {
    let mut said = 0;
    loop {
        line.until(|its| its.endpoint.has_words() || its.hangs_up || its.is_over)
            .await;
        let words: Vec<u8> = line.change(|its| its.endpoint.out().drain(..).collect());
        let pace = if said < SLOW_WORDS { pace } else { Pace::QUICK };
        // What nobody read shows in the record of who should have.
        if words.is_empty() || mouth.say(world, &words, pace).await.is_err() {
            return mouth;
        }
        said += 1;
        let count = match side {
            Side::Client => &world.said.clients,
            Side::Backend => &world.said.backends,
        };
        count.set(count.get() + words.len() as i64);
    }
}

/// Read what comes on `line` until its end, one [`Event`] at a time.
async fn listen<P: LocalProviders>(
    world: &World<P>,
    who: &str,
    line: &Shared<Line>,
    ear: &mut Ear<'_, P>,
    is_bare: impl Fn(u32, &Head) -> bool,
    mut take: impl FnMut(Event),
) -> String {
    let end = loop {
        match ear.hear().await {
            Ok(bytes) => line.change(|its| its.endpoint.receive(bytes)),
            Err(end) => break end.to_string(),
        }
        loop {
            match line.change(|its| its.endpoint.next(&is_bare)) {
                Ok(Some(event)) => take(event),
                Ok(None) => break,
                Err(why) => {
                    world.fail(who, format!("no HTTP: {why}"));
                    line.change(|its| its.is_over = true);
                    return "nonsense".to_owned();
                }
            }
        }
        line.change(Line::open_windows);
    };
    line.change(|its| its.is_over = true);
    end
}

/// One client, from its connect to its end.
pub async fn caller<P: LocalProviders>(world: &World<P>, number: usize, caller: &Caller) {
    let who = format!("client {number}");
    world.sleep(caller.late).await;
    let play = async {
        let pace = caller.paces.client;
        let header = caller.header.map(|header| header.of(number));
        let header = header.unwrap_or_default();
        let reached = wire::reach(world, &who, pace, &header, caller.tls.as_ref()).await;
        let Some((mut ear, mouth)) = reached else {
            return;
        };
        let line = Line::new(caller.speaks, Kind::Response, caller.tls.is_some());
        let lead = async {
            call_all(world, number, caller, &line).await;
            // One that had no answer may still owe the worker an acknowledgement.
            line.until(|its| its.is_over || its.endpoint.settled_at().is_some())
                .await;
            match caller.parts {
                Parts::GoesAway => line.change(|its| its.endpoint.go_away(0, NO_ERROR)),
                Parts::Resets => settle(&line).await,
                Parts::Ends | Parts::Waits => {}
            }
            line.change(|its| its.hangs_up = true);
        };
        let leading = async {
            future::join(lead, speak(world, &line, (Side::Client, mouth), pace))
                .await
                .1
        };
        let mut hearing = Box::pin(hear_answers(world, &who, number, caller, &line, &mut ear));
        let (mut mouth, is_over) = match future::select(Box::pin(leading), &mut hearing).await {
            Either::Left((mouth, _)) => (mouth, false),
            Either::Right(((), leading)) => (leading.await, true),
        };
        if is_over {
            return;
        }
        if caller.is_left_by_the_worker() {
            hearing.await;
            // The worker may have closed already.
            let _ = mouth.end_at_once().await;
        } else if caller.parts == Parts::Resets {
            drop(hearing);
            wire::reset(ear, mouth);
            world.say(&who, "resets");
        } else {
            if let Err(error) = mouth.end(world).await {
                world.fail(&who, format!("cannot end: {:?}", error.kind()));
            }
            hearing.await;
        }
    };
    world.patiently(&who, play).await;
}

/// Make each wave of calls, once the one before is over.
async fn call_all<P: LocalProviders>(
    world: &World<P>,
    number: usize,
    caller: &Caller,
    line: &Shared<Line>,
) {
    let mut first = 0;
    for wave in &caller.waves {
        let calls = || wave.iter().enumerate().map(|(at, call)| (first + at, call));
        line.change(|its| {
            for (n, call) in calls() {
                let stream = caller.speaks.stream(n);
                let mut fields = vec![("host", host(call.host, number))];
                fields.extend(padding(call.padding));
                let start = [call.method, &format!("/{number}/{n}"), "HTTP/1.1"];
                its.live.insert(stream);
                its.head(stream, start, fields, call.body, false);
            }
            for (n, call) in calls() {
                if let Some(body) = call.body {
                    let stream = caller.speaks.stream(n);
                    its.body(stream, body, tag(number, n), Share::All);
                }
            }
        });
        join_all(calls().map(|(n, call)| see_through(world, number, caller, line, n, call))).await;
        first += wave.len();
    }
}

/// Wait until the call `n` is over, or give up on it.
async fn see_through<P: LocalProviders>(
    world: &World<P>,
    number: usize,
    caller: &Caller,
    line: &Shared<Line>,
    n: usize,
    call: &Call,
) {
    let me = (number, n);
    let is_over = line.until(|its| its.is_over || its.done.contains(&n));
    let code = match call.mishap {
        Some(Mishap::ClientLeaves(code) | Mishap::ClientLeavesInside(code)) => code,
        _ => {
            is_over.await;
            let is_early = !caller.speaks.is_http2() && call.may_be_whole_early();
            if !is_early && call.mishap != Some(Mishap::BackendHangsUp) {
                return;
            }
            // Nothing tells a client of HTTP/1.1 that the worker still waits for the frame that
            // ends the stream of the backend.
            return world.calls.until(|its| its.settled.contains(&me)).await;
        }
    };
    let half = call.reply.body.size / 2;
    let is_time = world.calls.until(|its| match call.mishap {
        Some(Mishap::ClientLeaves(_)) => its.settled.contains(&me),
        _ => its.came.get(&me).is_some_and(|came| *came >= half),
    });
    if let Either::Right(_) = future::select(Box::pin(is_over), Box::pin(is_time)).await {
        line.change(|its| {
            its.give_up(caller.speaks.stream(n), code);
            its.done.insert(n);
        });
        world.calls.change(|its| its.over.insert(me));
        world.say(&asks(number, n), format!("gives up with {code}"));
    }
}

/// Read the answers, and whatever ends the connection.
async fn hear_answers<P: LocalProviders>(
    world: &World<P>,
    who: &str,
    number: usize,
    caller: &Caller,
    line: &Shared<Line>,
    ear: &mut Ear<'_, P>,
) {
    /// The body of an answer, or a page that Sōzu makes itself.
    enum Body {
        Theirs(Tally),
        Page(Vec<u8>),
    }
    let mut bodies: BTreeMap<usize, Body> = BTreeMap::new();
    let speaks = caller.speaks;
    let is_bare = |stream: u32, head: &Head| {
        let call = caller.calls().nth(speaks.number(stream));
        let is_head = call.is_some_and(|call| call.method == "HEAD");
        is_head || matches!(head.status(), 204 | 304)
    };
    let done = |stream: u32| {
        line.change(|its| {
            its.live.remove(&stream);
            its.done.insert(speaks.number(stream));
        });
        let me = (number, speaks.number(stream));
        world.calls.change(|its| its.over.insert(me));
    };
    let take = |event| match event {
        Event::Part(stream, Part::Head(head)) => {
            let n = speaks.number(stream);
            let who = asks(number, n);
            world.say(&who, words(&head));
            world
                .heads
                .change(|its| *its.entry((number, n)).or_default() += 1);
            world.hear_the_id(&who, (number, n), &head);
            if head.status() < 200 {
                return;
            }
            let of = head.fields.iter().find(|(name, _)| name == "x-exchange");
            let body = match of {
                None => Body::Page(Vec::new()),
                Some((_, of)) => {
                    if *of != format!("{number}.{n}") {
                        world.fail(&who, format!("got the answer to {of}"));
                    }
                    Body::Theirs(Tally::new(tag(number, n) + 1))
                }
            };
            bodies.insert(n, body);
        }
        Event::Part(stream, Part::Body(bytes)) => {
            let n = speaks.number(stream);
            match bodies.get_mut(&n).expect("a body has a head") {
                Body::Page(page) => page.extend(bytes),
                Body::Theirs(tally) => {
                    tally.hear(&bytes);
                    let came = tally.size;
                    world.calls.change(|its| its.came.insert((number, n), came));
                }
            }
        }
        Event::Part(stream, Part::End(trailers)) => {
            let n = speaks.number(stream);
            let who = asks(number, n);
            match bodies.remove(&n).expect("an end has a head") {
                Body::Page(page) => {
                    world.say(&who, format!("{:?}", String::from_utf8_lossy(&page)))
                }
                Body::Theirs(tally) => {
                    world.weigh(&who, format!("{tally}, whole{}", tail(&trailers)), &tally);
                }
            }
            done(stream);
        }
        Event::Reset(stream, code) => {
            let n = speaks.number(stream);
            let who = asks(number, n);
            match bodies.remove(&n) {
                Some(Body::Theirs(tally)) => {
                    world.weigh(&who, format!("{tally}, then a reset with {code}"), &tally);
                }
                _ => world.say(&who, format!("a reset with {code}")),
            }
            done(stream);
        }
        Event::GoAway(last, code) => world.say(who, format!("GOAWAY behind {last} with {code}")),
    };
    let end = listen(world, who, line, ear, is_bare, take).await;
    let (is_whole, given_up) = line.change(|its| (its.endpoint.close(), its.done.clone()));
    for (n, body) in bodies.iter().filter(|(n, _)| !given_up.contains(n)) {
        // How much of it came depends on how fast this client reads.
        let who = asks(number, *n);
        match body {
            Body::Theirs(tally) => world.weigh(&who, "cut".to_owned(), tally),
            Body::Page(page) if is_whole => {
                world.say(&who, format!("{:?}", String::from_utf8_lossy(page)));
            }
            Body::Page(_) => world.say(&who, "a page, cut"),
        }
    }
    world.say(who, end);
}

/// One connection of the worker to the backend.
pub async fn callee<P: LocalProviders>(world: &World<P>, calls: &Calls, stream: Stream<P>) {
    let play = async {
        // The first client gives its pace to the backend, which knows nobody yet.
        let pace = calls.callers[0].paces.backend;
        let (mut ear, mouth) = wire::open(world, Side::Backend, stream, pace);
        let line = Line::new(calls.served, Kind::Request, false);
        let answer_all = async {
            let mut answers = FuturesUnordered::new();
            loop {
                let more = line
                    .until(|its| !its.asked.is_empty() || its.is_over)
                    .fuse();
                let mut more = std::pin::pin!(more);
                select_biased! {
                    () = more => {}
                    () = answers.select_next_some() => continue,
                }
                let asked = line.change(|its| std::mem::take(&mut its.asked));
                if asked.is_empty() {
                    // Some wait for that, and the others for nothing any more.
                    while let Some(Some(())) = answers.next().now_or_never() {}
                    break;
                }
                for (client, n, stream) in asked {
                    answers.push(answer(world, calls, &line, (client, n), stream));
                }
            }
        };
        let speak = async {
            let mut mouth = speak(world, &line, (Side::Backend, mouth), pace).await;
            // The worker may have closed already.
            let _ = mouth.end_at_once().await;
        };
        future::join3(hear_calls(world, calls, &line, &mut ear), answer_all, speak).await;
    };
    world.patiently("backend", play).await;
}

/// Read the requests, and whatever ends the connection.
async fn hear_calls<P: LocalProviders>(
    world: &World<P>,
    calls: &Calls,
    line: &Shared<Line>,
    ear: &mut Ear<'_, P>,
) {
    let mut coming: BTreeMap<u32, (usize, usize, Tally)> = BTreeMap::new();
    let mut names: BTreeMap<u32, String> = BTreeMap::new();
    let mut whose = "connections of nobody".to_owned();
    let mut story = String::new();
    let take = |event| match event {
        Event::Part(stream, Part::Head(head)) => {
            let (client, n) = numbers(&head.start[1]);
            whose = format!("connections of {client}");
            let who = serves(client, n);
            world.say(&who, words(&head));
            world.hear_the_id(&who, (client, n), &head);
            names.insert(stream, who);
            coming.insert(stream, (client, n, Tally::new(tag(client, n))));
            line.change(|its| its.live.insert(stream));
        }
        Event::Part(stream, Part::Body(bytes)) => {
            let (.., tally) = coming.get_mut(&stream).expect("a body has a head");
            tally.hear(&bytes);
        }
        Event::Part(stream, Part::End(trailers)) => {
            let (client, n, tally) = coming.remove(&stream).expect("an end has a head");
            world.weigh(
                &serves(client, n),
                format!("{tally}, whole{}", tail(&trailers)),
                &tally,
            );
            let (.., wave) = calls.callers[client].call(n);
            world
                .calls
                .change(|its| *its.waves.entry((client, wave)).or_default() += 1);
            line.change(|its| {
                its.live.remove(&stream);
                its.asked.push((client, n, stream));
            });
        }
        Event::Reset(stream, code) => {
            coming.remove(&stream);
            line.change(|its| its.live.remove(&stream));
            world.say(&names[&stream], format!("a reset with {code}"));
        }
        Event::GoAway(last, code) => story += &format!("GOAWAY behind {last} with {code}, "),
    };
    let end = listen(world, "backend", line, ear, |_, _| false, take).await;
    for (client, n, tally) in coming.values() {
        world.weigh(&serves(*client, *n), "cut".to_owned(), tally);
    }
    let rests = coming.is_empty() && story.is_empty();
    let is_heard =
        end == Ending::End.to_string() && line.change(|its| its.endpoint.is_acknowledged());
    if calls.served.is_http2() && rests && !is_heard {
        world.is_torn.set(true);
    }
    // One that rests may have served somebody else last on the other runtime.
    if !rests || end != Ending::End.to_string() {
        world.say(&whose, story + &end);
    }
}

/// Answer to the call `n` of a client, which came on `stream`.
async fn answer<P: LocalProviders>(
    world: &World<P>,
    calls: &Calls,
    line: &Shared<Line>,
    (client, n): (usize, usize),
    stream: u32,
) {
    let (call, count, wave) = calls.callers[client].call(n);
    let is_there = |its: &Progress| its.waves.get(&(client, wave)) >= Some(&count);
    world.calls.until(is_there).await;
    let others = calls.callers[client].beside(n);
    let is_alone = |its: &Progress| others.clone().all(|n| its.over.contains(&(client, n)));
    match call.mishap {
        Some(Mishap::Silence) => return,
        Some(Mishap::ClientLeaves(_)) => {
            settle(line).await;
            return world
                .calls
                .change(|its| _ = its.settled.insert((client, n)));
        }
        // The worker asks again when this connection was at rest before, and over HTTP/2 the
        // other calls are on this one: they end first.
        Some(Mishap::BackendLeaves(code)) => {
            world.calls.until(is_alone).await;
            return line.change(|its| its.give_up(stream, code));
        }
        // The others are on this connection.
        Some(Mishap::BackendHangsUp) => world.calls.until(is_alone).await,
        _ => {}
    }
    let reply = &call.reply;
    let is_done = call.mishap == Some(Mishap::BackendIsDone);
    let body = (!matches!(reply.status, 204 | 304)).then_some(reply.body);
    let is_bare = call.has_a_bare_answer();
    let tag = tag(client, n) + 1;
    let half = body.filter(|_| !is_bare && (is_done || call.is_cut_inside()));
    let version = "HTTP/1.1";
    if reply.hints {
        let link = ("link", "</style.css>; rel=preload".to_owned());
        let start = [version, "103", "Early Hints"];
        line.change(|its| its.endpoint.head(stream, start, &[link], false));
        if calls.served.is_http2() {
            // The worker drops an interim head of an HTTP/2 backend that the next one finds
            // still there (`reopen_behind_interim_head`, in
            // `crates/kawa/src/protocol/response.rs`).
            let has_it = |its: &BTreeMap<_, usize>| its.contains_key(&(client, n));
            world.heads.until(has_it).await;
        }
    }
    line.change(|its| {
        let mut fields = vec![("x-exchange", format!("{client}.{n}"))];
        fields.extend(padding(reply.padding));
        if is_done {
            match its.speaks {
                Speaks::Http1 => fields.push(("connection", "close".to_owned())),
                Speaks::Http2(_) => its.endpoint.go_away(ANY_STREAM, NO_ERROR),
            }
        }
        let status = reply.status.to_string();
        its.head(
            stream,
            [version, &status, "Whatever"],
            fields,
            body,
            is_bare,
        );
        match half {
            Some(body) => its.body(stream, body, tag, Share::FirstHalf),
            None if is_bare => {}
            None => its.body(stream, reply.body, tag, Share::All),
        }
    });
    // The last bytes may wait for the window of the worker.
    let is_out = |its: &Line| its.is_over || its.endpoint.end_of(stream).is_some();
    match call.mishap {
        Some(Mishap::BackendLeavesInside(code)) => {
            let half = reply.body.size / 2;
            let has_it = |its: &Progress| its.came.get(&(client, n)) >= Some(&half);
            world.calls.until(has_it).await;
            line.change(|its| its.give_up(stream, code));
        }
        Some(Mishap::BackendIsDone) => line.change(|its| {
            if let Some(body) = half {
                its.body(stream, body, tag, Share::Rest);
            }
            its.hangs_up |= !its.speaks.is_http2();
        }),
        Some(Mishap::BackendHangsUp) => {
            line.until(is_out).await;
            line.change(|its| its.hangs_up = true);
            line.until(|its| its.is_over).await;
            return world
                .calls
                .change(|its| _ = its.settled.insert((client, n)));
        }
        _ => {}
    }
    if call.may_be_whole_early() && !calls.callers[client].speaks.is_http2() {
        line.until(is_out).await;
        match is_done {
            // The worker closes such a connection behind its last stream.
            true => line.until(|its| its.is_over).await,
            false => settle(line).await,
        }
        world.calls.change(|its| its.settled.insert((client, n)));
    }
}

fn tail(trailers: &[(String, String)]) -> String {
    let words = |(name, value): &(String, String)| format!(" | {name}: {value}");
    trailers.iter().map(words).collect()
}
