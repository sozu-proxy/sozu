//! What the peers of a worker do, and how a seed draws it.

use std::time::Duration;

use moonpool_walk::Rng;
use rustls::{
    NamedGroup,
    version::{TLS12, TLS13},
};
use sozu_command_lib::proto::command::ListenerType;
use sozu_sim::tls::Offer;

use crate::{
    calls::{self, Calls, Mishap},
    changes::Changes,
    conversation::{Conversation, Does, Front, Refused},
    flows::{BRIEF, Flows},
    losses::{LASTS, Losses},
};

/// What clients and backends do, and the patience of the worker.
///
/// Two right workers have to give the same [`Record`](crate::Record), whatever the network
/// does between them and their peers. So nothing in it depends on who is faster:
///
/// - each client has its own requests, and no client waits for another one;
/// - an exchange that ends the connection is the last one of its client, and leaves no
///   byte of a request unread: a socket that is closed on unread bytes is reset, and a
///   reset may overtake an answer;
/// - nobody counts what came of an answer that its backend cut: the worker closes at once,
///   and drops what a slow client had not made room for. Its head may be in there, so the
///   backend waits until the client has it, unless there is room for it for sure;
/// - a peer resets a connection that has nothing on its way, and nobody compares how the worker
///   finds it out, which depends on whether it is done with the last answer;
/// - who ends a raw stream behind its last byte leaves the other one nothing to say: a
///   worker does not pass on a half-close (`crates/proto/src/protocol/pipe.rs`), and ends
///   the connection once what came is delivered;
/// - over TLS, a client that knows that the worker closes the connection says no goodbye and
///   does not reset: the worker counts the bytes of a goodbye that it finds as it closes, and
///   a reset that comes before the end of its own;
/// - a deadline of the worker elapses because a peer went silent, never because it was
///   slow: all the pauses in a message are thirty times shorter than the shortest of them,
///   for a machine that runs many tests.
#[derive(Clone, Debug)]
pub struct Scenario {
    pub seed: u64,
    pub timeouts: Timeouts,
    pub traffic: Traffic,
}

/// What a socket of the worker holds at least, when no client naps.
pub(crate) const LEAST_ROOM: usize = 4_096;

/// What one may hold of what the worker sends: as much as Linux gives at first to a connection
/// over a network, or less.
pub(crate) const ROOMS: [usize; 3] = [87_040, 16_384, LEAST_ROOM];

/// The deadlines of the listener, in seconds.
#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub front: u32,
    pub back: u32,
    pub request: u32,
}

#[derive(Clone, Debug)]
pub enum Traffic {
    Http(Vec<Client>),
    /// One side of the worker speaks HTTP/2 at least.
    Http2(Calls),
    Tcp(Proxied, Vec<Relay>),
    /// No seed drew it. It only draws the network.
    Written(Conversation),
    /// Orders come while clients are there.
    Changed(Changes),
    /// Clients send datagrams, and one of them asks something over HTTP now and then.
    Flows(Flows),
    /// The same, on a network that loses some of them.
    Losses(Losses),
}

impl Traffic {
    /// Whether somebody speaks HTTP/2.
    pub(crate) fn has_http2(&self) -> bool {
        match self {
            Traffic::Http2(_) => true,
            Traffic::Written(its) => its.speaks_http2 || its.is_served_in_http2,
            _ => false,
        }
    }

    /// Whether a client of HTTP says whose connection it is before anything else.
    pub(crate) fn is_proxied(&self) -> bool {
        match self {
            Traffic::Http(clients) => clients.iter().any(|its| its.header.is_some()),
            Traffic::Http2(calls) => calls.callers.iter().any(|its| its.header.is_some()),
            _ => false,
        }
    }

    /// Whether several clients ask the same backend at the same time, and get the connections
    /// that the others give back.
    pub(crate) fn shares_connections(&self) -> bool {
        match self {
            Traffic::Http(clients) => clients.len() > 1,
            Traffic::Http2(calls) => calls.callers.len() > 1,
            Traffic::Tcp(..)
            | Traffic::Written(_)
            | Traffic::Changed(_)
            | Traffic::Flows(_)
            | Traffic::Losses(_) => false,
        }
    }

    /// Whether a backend stops in the middle of a call, beside others of the same client.
    pub(crate) fn has_a_silent_backend(&self) -> bool {
        self.has_a_mishap(|its| matches!(its, Mishap::Silence | Mishap::SilenceInside))
    }

    /// Whether a client gives up, before its answer, a call that leaves the connection to the
    /// backend open.
    pub(crate) fn has_a_call_given_up(&self) -> bool {
        self.is_served_in_http2() && self.has_a_mishap(|its| matches!(its, Mishap::ClientLeaves(_)))
    }

    /// Whether `is_it` holds for what happens to a call over HTTP/2.
    fn has_a_mishap(&self, is_it: impl Fn(Mishap) -> bool) -> bool {
        let Traffic::Http2(calls) = self else {
            return false;
        };
        let callers = calls.callers.iter();
        let mut all = callers.flat_map(|its| its.waves.iter().flatten());
        all.any(|call| call.mishap.is_some_and(&is_it))
    }

    /// Whether their backend speaks HTTP/2.
    pub(crate) fn is_served_in_http2(&self) -> bool {
        matches!(self, Traffic::Http2(calls) if calls.served.is_http2())
    }

    /// What the worker listens for.
    pub(crate) fn listener(&self) -> ListenerType {
        match self {
            Traffic::Http(clients) if clients.iter().any(|its| its.tls.is_some()) => {
                ListenerType::Https
            }
            Traffic::Http2(calls) if calls.callers.iter().any(|its| its.tls.is_some()) => {
                ListenerType::Https
            }
            // Its first listeners speak HTTP, or the one beside those of datagrams.
            Traffic::Http(_)
            | Traffic::Http2(_)
            | Traffic::Changed(_)
            | Traffic::Flows(_)
            | Traffic::Losses(_) => ListenerType::Http,
            Traffic::Tcp(..) => ListenerType::Tcp,
            Traffic::Written(conversation) => match conversation.front {
                Front::Http => ListenerType::Http,
                Front::Https => ListenerType::Https,
                Front::Tcp(_) => ListenerType::Tcp,
                Front::Udp => ListenerType::Udp,
            },
        }
    }
}

/// Where a TCP connection has a PROXY header, version 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proxied {
    Nowhere,
    /// The client sends one, and the worker keeps it.
    FromClient,
    /// The worker writes one to the backend.
    ToBackend,
    /// The client sends one, and the worker hands it to the backend.
    Through,
    /// The client sends one, and the worker writes another to the backend. It only does so
    /// where the first bytes of the client choose the cluster.
    Replaced,
}

impl Proxied {
    /// Whether clients start with one.
    pub(crate) fn comes_from_clients(self) -> bool {
        match self {
            Proxied::FromClient | Proxied::Through | Proxied::Replaced => true,
            Proxied::Nowhere | Proxied::ToBackend => false,
        }
    }

    /// Whether backends hear one first.
    pub(crate) fn goes_to_backends(self) -> bool {
        match self {
            Proxied::ToBackend | Proxied::Through | Proxied::Replaced => true,
            Proxied::Nowhere | Proxied::FromClient => false,
        }
    }
}

/// What a proxy in front of the worker says of a client, in a header of version 2.
#[derive(Clone, Copy, Debug)]
pub struct Header {
    pub source: Source,
    /// The length of what it says besides the addresses.
    pub additions: usize,
}

#[derive(Clone, Copy, Debug)]
pub enum Source {
    V4,
    V6,
    /// The proxy speaks for itself, so the addresses count for nothing.
    Nobody,
}

/// How a peer uses its side of a connection.
#[derive(Clone, Copy, Debug)]
pub struct Paces {
    pub client: Pace,
    pub backend: Pace,
}

#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// It writes that many bytes, then pauses, and does so a few times.
    pub writes: usize,
    /// The same, for what it reads.
    pub reads: usize,
    pub pause: Duration,
}

impl Pace {
    /// Never a pause.
    pub(crate) const QUICK: Pace = Pace {
        writes: usize::MAX,
        reads: usize::MAX,
        pause: Duration::ZERO,
    };
}

/// One client, on one connection.
#[derive(Clone, Debug)]
pub struct Client {
    /// How long after the others it comes.
    pub late: Duration,
    pub exchanges: Vec<Exchange>,
    pub nap: Option<Nap>,
    pub leave: Leave,
    pub paces: Paces,
    /// `None` without a proxy in front. All the clients of a listener have one, or none.
    pub header: Option<Header>,
    /// `None` in the clear.
    pub tls: Option<Tls>,
}

/// How a client speaks TLS.
#[derive(Clone, Debug)]
pub struct Tls {
    pub offer: Offer,
    pub goodbye: Goodbye,
    /// Its last word in the handshake leaves with the first thing that it says, in one
    /// write.
    pub is_eager: bool,
}

/// What a client that ends its stream says with it (`close_notify`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Goodbye {
    Nothing,
    /// That nothing comes behind, and it ends its TCP stream.
    WithTheEnd,
    /// The same, but its TCP stream stays open until the worker ends its own.
    Alone,
}

impl Default for Tls {
    /// What nobody refuses, and a goodbye.
    fn default() -> Self {
        Tls {
            offer: Offer::to("served"),
            goodbye: Goodbye::WithTheEnd,
            is_eager: false,
        }
    }
}

/// A client stops reading for a while, close to the end of an answer. What is left of it
/// takes most of the room that a small network has, and the next head may not find enough.
#[derive(Clone, Copy, Debug)]
pub struct Nap {
    /// The number of the answer.
    pub answer: usize,
    /// How many bytes of its body are left.
    pub left: usize,
    pub time: Duration,
}

/// How a client ends its connection, when the last answer did not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leave {
    /// It ends its stream once it has its answers.
    End,
    /// It ends its stream behind its last request, and waits for the answers.
    EndEarly,
    /// It resets the connection once it has its answers.
    Reset,
    /// It says nothing more, and waits until the worker has enough.
    Wait,
}

/// One request, and what its backend answers.
#[derive(Clone, Debug)]
pub struct Exchange {
    pub method: &'static str,
    pub host: Host,
    pub body: Body,
    pub expects: Expects,
    /// How long a field of the request is, that says nothing.
    pub padding: usize,
    /// The request says that it is the last one.
    pub last: bool,
    /// The client does not wait for the answers to the requests before.
    pub pipelined: bool,
    /// The client stops in the middle of the head.
    pub unfinished: bool,
    pub answer: Answer,
}

/// Whether the client asks for a `100 Continue` before it sends the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expects {
    Nothing,
    /// It does, and waits for it.
    Waits,
    /// It does, and does not wait. The backend writes it once it has the body, in one
    /// piece with the answer.
    GoesOn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    Served,
    /// Its backend listens on nothing.
    Refused,
    /// No cluster has it.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Body {
    pub framing: Framing,
    pub size: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    None,
    Length,
    /// In chunks of this size.
    Chunked(usize),
    /// Until the connection ends.
    Close,
}

#[derive(Clone, Debug)]
pub struct Answer {
    /// A `103 Early Hints` comes first.
    pub hints: bool,
    /// As [`Exchange::padding`].
    pub padding: usize,
    pub status: u16,
    pub body: Body,
    /// It says that it is the last one of the backend's connection.
    pub last: bool,
    pub fault: Option<Fault>,
    /// It is a `101`, and this is what follows.
    pub switch: Option<Talk>,
}

/// What goes wrong with an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The backend ends its stream once it wrote so much of it, in thousandths. When it is
    /// `heard`, it waits first until the client has the heads in there.
    Cut { at: usize, heard: bool },
    /// The backend writes so much of it, and then nothing.
    Silence(usize),
}

/// One connection to a TCP listener.
#[derive(Clone, Debug)]
pub struct Relay {
    pub talk: Talk,
    pub paces: Paces,
    /// What the client starts with, where [`Proxied`] says that it does.
    pub header: Option<Header>,
    /// How it asks for a backend by its name. All the clients of a listener do, and in the
    /// same way, or none.
    pub asks: Option<Asks>,
}

/// How a client of a TCP listener says who it wants.
#[derive(Clone, Debug)]
pub enum Asks {
    /// The two peers have a session of TLS. The worker reads the name in its first message,
    /// and opens nothing of it.
    InTls(Tls),
    /// With such a message, and what the client has to say comes behind it at once.
    AndGoesOn,
}

/// Two peers that send bytes to each other through the worker.
#[derive(Clone, Copy, Debug)]
pub struct Talk {
    /// How many bytes the client sends, and the backend.
    pub up: usize,
    pub down: usize,
    pub end: End,
}

/// How it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The client ends its stream behind its last byte, and the backend once it has the
    /// end of the client's.
    ClientEarly,
    /// The same, but not before the backend heard something.
    ClientOnceHeard,
    BackendEarly,
    /// The client ends its stream once it received everything.
    Client,
    Backend,
    ClientResets,
    BackendResets,
}

impl Scenario {
    /// HTTP/1.1, as `seed` says.
    pub fn http(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let mood = match rng.below(10) {
            0 => Mood::Silent,
            1..=3 => Mood::Sleepy,
            _ => Mood::Awake,
        };
        let clients = 1 + rng.below(4);
        let mut clients: Vec<_> = (0..clients).map(|_| client(&mut rng, mood)).collect();
        come_through_a_proxy(seed, clients.iter_mut().map(|client| &mut client.header));
        Scenario {
            seed,
            timeouts: timeouts(mood == Mood::Silent),
            traffic: Traffic::Http(clients),
        }
    }

    /// The same traffic as [`Scenario::http`], over TLS.
    pub fn https(seed: u64) -> Self {
        let mut scenario = Self::http(seed);
        let mut rng = Rng::new(seed ^ 0x746c_7321);
        if let Traffic::Http(clients) = &mut scenario.traffic {
            clients
                .iter_mut()
                .for_each(|client| client.tls = Some(tls(&mut rng)));
        }
        scenario
    }

    /// HTTP/2 on one side of the worker at least, one time in two over TLS.
    pub fn http2(seed: u64) -> Self {
        let mut rng = Rng::new(seed ^ 0x6832);
        let mood = match rng.below(10) {
            0 => Mood::Silent,
            _ => Mood::Awake,
        };
        let is_secure = rng.chance(1, 2);
        let mut calls = calls::draw(&mut rng, mood, is_secure);
        let headers = calls.callers.iter_mut().map(|caller| &mut caller.header);
        come_through_a_proxy(seed, headers);
        Scenario {
            seed,
            timeouts: timeouts(mood == Mood::Silent),
            traffic: Traffic::Http2(calls),
        }
    }

    /// `conversation`, over the network that `seed` draws.
    pub fn written(conversation: Conversation, seed: u64) -> Self {
        Scenario {
            seed,
            timeouts: conversation.timeouts,
            traffic: Traffic::Written(conversation),
        }
    }

    /// Orders of every kind while clients speak HTTP/1.1 and TCP, as `seed` says.
    pub fn changed(seed: u64) -> Self {
        // Nobody waits so long: a connection that the worker forgets is stuck.
        let patience = 60;
        Scenario {
            seed,
            timeouts: Timeouts {
                front: patience,
                back: patience,
                request: patience,
            },
            traffic: Traffic::Changed(Changes::draw(&mut Rng::new(seed))),
        }
    }

    /// The same with fewer orders, where clusters check their backends and find some of them
    /// ill.
    pub fn checked(seed: u64) -> Self {
        // A worker takes seconds to know, and on mio nobody makes them shorter.
        let patience = 600;
        Scenario {
            seed,
            timeouts: Timeouts {
                front: patience,
                back: patience,
                request: patience,
            },
            traffic: Traffic::Changed(Changes::draw_with_checks(&mut Rng::new(seed))),
        }
    }

    /// Clients that send datagrams, and orders of every kind meanwhile.
    pub fn with_datagrams(seed: u64) -> Self {
        let flows = Flows::draw(&mut Rng::new(seed));
        // Nobody waits so long: a flow that ends otherwise ends for a reason.
        let (front, back) = if flows.are_brief { BRIEF } else { (60, 60) };
        Scenario {
            seed,
            timeouts: Timeouts {
                front,
                back,
                request: 60,
            },
            traffic: Traffic::Flows(flows),
        }
    }

    /// One whose clients send datagrams that the network may lose.
    pub fn with_losses(seed: u64) -> Self {
        let (front, back) = LASTS;
        Scenario {
            seed,
            timeouts: Timeouts {
                front,
                back,
                request: 60,
            },
            traffic: Traffic::Losses(Losses::draw(&mut Rng::new(seed))),
        }
    }

    /// How many scenarios of this kind play at the same time on real sockets. Most of them
    /// wait for a peer that pauses, or for a probe.
    pub(crate) fn at_once(&self) -> usize {
        match &self.traffic {
            Traffic::Changed(changes) if changes.checks => 100,
            Traffic::Flows(_) => 24,
            _ => 6,
        }
    }

    /// Where its peers exchange datagrams with the worker, if they do: the first bytes of
    /// their addresses. They are the same on both runtimes, because a cluster may choose a
    /// backend by where the client comes from. So two processes that play one scenario at once
    /// on real sockets hear each other.
    pub(crate) fn network(&self) -> Option<[u8; 3]> {
        let among_all = |number: u64| {
            let [.., high, low] = number.to_be_bytes();
            Some([127, 128 | high, low])
        };
        match &self.traffic {
            Traffic::Flows(_) | Traffic::Losses(_) => among_all(self.seed),
            Traffic::Written(its) if matches!(its.front, Front::Udp) => {
                let name = its.name.bytes();
                among_all(name.fold(0, |hash, byte| hash * 31 % 32_749 + u64::from(byte)))
            }
            _ => None,
        }
    }

    fn clients(&self) -> &[Client] {
        match &self.traffic {
            Traffic::Http(clients) => clients,
            _ => &[],
        }
    }

    /// [`Nap::left`] of the first client that naps.
    pub(crate) fn left_by_a_nap(&self) -> Option<usize> {
        self.clients()
            .iter()
            .find_map(|client| Some(client.nap?.left))
    }

    /// Whether an answer ends in its middle, because its backend leaves or says nothing more.
    pub(crate) fn cuts_an_answer(&self) -> bool {
        let mut exchanges = self.clients().iter().flat_map(|client| &client.exchanges);
        exchanges.any(|exchange| {
            let fault = exchange.answer.fault;
            matches!(fault, Some(Fault::Cut { .. } | Fault::Silence(1..)))
        })
    }

    /// Whether a client without TLS resets its connection behind its last answer.
    pub(crate) fn resets_behind_an_answer(&self) -> bool {
        let mut clients = self.clients().iter();
        clients.any(|client| client.leave == Leave::Reset && client.tls.is_none())
    }

    /// Whether a backend never answers a connection.
    pub(crate) fn has_a_backend_that_never_accepts(&self) -> bool {
        matches!(&self.traffic, Traffic::Written(its) if its.refused == Refused::Never)
    }

    /// Whether the worker closes a connection with bytes on their way.
    pub(crate) fn closes_on_bytes(&self) -> bool {
        let Traffic::Written(conversation) = &self.traffic else {
            return false;
        };
        let does = |does: &Does| matches!(does, Does::HearsAClose | Does::HearsAnything);
        conversation.steps.iter().any(|step| step.has(does))
    }

    /// Whether a request may cross the end of the kept connection that it would take.
    pub(crate) fn crosses_an_end(&self) -> bool {
        let Traffic::Written(conversation) = &self.traffic else {
            return false;
        };
        let does = |does: &Does| matches!(does, Does::HearsAHeadAtMost(_));
        conversation.steps.iter().any(|step| step.has(does))
    }

    /// TCP, as `seed` says.
    pub fn tcp(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let proxied = [
            Proxied::Nowhere,
            Proxied::FromClient,
            Proxied::ToBackend,
            Proxied::Through,
        ];
        let mut proxied = *rng.pick(&proxied).expect("four ways");
        let clients = 1 + rng.below(4);
        let all = [Source::V4, Source::V6, Source::Nobody];
        let clients = (0..clients).map(|_| Relay {
            talk: talk(&mut rng, 1),
            paces: paces(&mut rng),
            header: proxied.comes_from_clients().then(|| header(&mut rng, &all)),
            asks: None,
        });
        let mut clients: Vec<_> = clients.collect();
        let ways = [None, Some(true), Some(false)];
        if let Some(in_tls) = *rng.pick(&ways).expect("three ways") {
            for client in &mut clients {
                client.asks = Some(match in_tls {
                    true => Asks::InTls(relayed_tls(&mut rng)),
                    false => Asks::AndGoesOn,
                });
                if !in_tls {
                    // A worker that chooses by name closes when its client leaves before the
                    // backend is there (`SniPreread::front_gone`, in
                    // `crates/proto/src/protocol/tcp_preread/shell.rs`), so who is faster
                    // would decide.
                    match client.talk.end {
                        End::ClientEarly => client.talk.end = End::ClientOnceHeard,
                        End::Client => client.talk.down = client.talk.down.max(1),
                        _ => {}
                    }
                }
            }
            if proxied == Proxied::Through && rng.chance(1, 2) {
                proxied = Proxied::Replaced;
            }
        }
        Scenario {
            seed,
            timeouts: timeouts(false),
            traffic: Traffic::Tcp(proxied, clients),
        }
    }
}

/// What the peers of a scenario are ready to do beside the rest.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mood {
    Awake,
    /// Some go silent. Such a scenario lasts as long as a deadline.
    Silent,
    /// Some nap. The network that suits them is narrow, so nobody sends much.
    Sleepy,
}

/// One time in four, have the clients of HTTP come through a proxy.
fn come_through_a_proxy<'a>(seed: u64, headers: impl Iterator<Item = &'a mut Option<Header>>) {
    let mut rng = Rng::new(seed ^ 0x7078);
    if rng.chance(1, 4) {
        // An HTTP listener serves nobody behind a header that gives no address.
        headers.for_each(|its| *its = Some(header(&mut rng, &[Source::V4, Source::V6])));
    }
}

fn header(rng: &mut Rng, sources: &[Source]) -> Header {
    Header {
        source: *rng.pick(sources).expect("some"),
        // The last one makes the longest header that the worker takes, for IPv6: 232 bytes.
        additions: [0, 0, 5, 180][rng.below(4) as usize],
    }
}

fn timeouts(silent: bool) -> Timeouts {
    match silent {
        true => Timeouts {
            front: 4,
            back: 3,
            request: 3,
        },
        false => Timeouts {
            front: 60,
            back: 30,
            request: 10,
        },
    }
}

fn client(rng: &mut Rng, mood: Mood) -> Client {
    let count = 1 + rng.below(6);
    let mut exchanges: Vec<_> = (0..count).map(|_| exchange(rng)).collect();
    let naps = mood == Mood::Sleepy && count > 1 && rng.chance(2, 3);
    let last = exchanges.last_mut().expect("at least one");
    let mut leave = [Leave::End, Leave::EndEarly, Leave::Reset][rng.below(3) as usize];
    match rng.below(if mood == Mood::Silent { 14 } else { 10 }) {
        // What follows a `101` is no message, and nothing else fills a buffer behind a head.
        _ if naps && rng.chance(1, 3) => switch(rng, last),
        0 => last.last = true,
        1 => last.answer.last = true,
        2 => {
            last.answer.body.framing = Framing::Close;
            last.method = "GET";
            last.answer.status = 200;
        }
        3 => {
            last.answer.fault = Some(Fault::Cut {
                at: rng.below(1000) as usize,
                heard: true,
            });
        }
        4 => without_body(last, Host::Refused),
        5 => without_body(last, Host::Unknown),
        6 => switch(rng, last),
        7..=9 => {}
        10 => last.answer.fault = Some(Fault::Silence(0)),
        11 => last.answer.fault = Some(Fault::Silence(rng.below(1000) as usize)),
        12 => {
            last.unfinished = true;
            without_body(last, Host::Served);
        }
        _ => leave = Leave::Wait,
    }
    if mood == Mood::Sleepy {
        exchanges.iter_mut().for_each(Exchange::shorten);
    }
    let late = Duration::from_micros(rng.below(3_000));
    let nap = naps.then(|| nap(rng, &mut exchanges));
    for exchange in &mut exchanges {
        let has_room = mood != Mood::Sleepy && exchange.answers_with_a_head_that_fits();
        if let Some(Fault::Cut { heard, .. }) = &mut exchange.answer.fault {
            *heard = !has_room;
        }
    }
    Client {
        late,
        nap,
        exchanges,
        leave,
        paces: paces(rng),
        header: None,
        tls: None,
    }
}

/// An offer that the worker takes.
pub(crate) fn tls(rng: &mut Rng) -> Tls {
    let groups = [
        vec![NamedGroup::X25519],
        vec![NamedGroup::secp256r1, NamedGroup::X25519],
        // The worker prefers the second one, and asks for a key of it.
        vec![NamedGroup::X25519, NamedGroup::secp384r1],
    ];
    let protocols = [vec!["http/1.1"], vec![], vec!["h3", "http/1.1"]];
    Tls {
        offer: Offer {
            versions: vec![[&TLS13, &TLS13, &TLS12][rng.below(3) as usize]],
            groups: rng.pick(&groups).expect("some").clone(),
            protocols: rng.pick(&protocols).expect("some").clone(),
            most: [16_384, 1_000, 100][rng.below(3) as usize],
            ..Offer::to("served")
        },
        goodbye: [Goodbye::Nothing, Goodbye::WithTheEnd, Goodbye::Alone][rng.below(3) as usize],
        is_eager: rng.chance(1, 3),
    }
}

/// The same, for a worker that lets it through.
fn relayed_tls(rng: &mut Rng) -> Tls {
    let mut tls = tls(rng);
    // Such a worker does not close behind a last word.
    if tls.goodbye == Goodbye::Alone {
        tls.goodbye = Goodbye::WithTheEnd;
    }
    tls
}

/// One of `exchanges` but the last one, whose client naps before it has the whole answer.
fn nap(rng: &mut Rng, exchanges: &mut [Exchange]) -> Nap {
    // One time in two it is the last but one: what is special comes last.
    let others = exchanges.len() - 1;
    let number = match rng.chance(1, 2) {
        true => others - 1,
        false => rng.below(others as u64) as usize,
    };
    let nap = Nap {
        answer: number,
        left: 200 + rng.below(3_000) as usize,
        time: Duration::from_millis(5 + rng.below(20)),
    };
    let napped = &mut exchanges[number];
    napped.method = if napped.method == "HEAD" {
        "GET"
    } else {
        napped.method
    };
    napped.answer.status = 200;
    napped.answer.body.size += nap.left;
    exchanges[number + 1].answer.hints |= rng.chance(1, 2);
    // The next answers have to come meanwhile.
    for exchange in exchanges {
        exchange.pipelined = true;
        if exchange.expects == Expects::Waits {
            exchange.expects = Expects::GoesOn;
        }
    }
    nap
}

impl Client {
    /// Whether it leaves the last word of TLS to a worker that closes the connection.
    pub(crate) fn waits_for_the_worker(&self) -> bool {
        let closes = self
            .exchanges
            .last()
            .is_some_and(Exchange::is_closed_by_the_worker);
        self.tls.is_some() && closes
    }
}

/// Have `exchange` end in a tunnel.
fn switch(rng: &mut Rng, exchange: &mut Exchange) {
    exchange.method = "GET";
    exchange.body.framing = Framing::None;
    exchange.expects = Expects::Nothing;
    exchange.answer.switch = Some(talk(rng, 0));
}

impl Exchange {
    /// Whether the worker closes the connection of its client behind the answer.
    fn is_closed_by_the_worker(&self) -> bool {
        let is_answered_by_it = self.host != Host::Served || self.answer.fault.is_some();
        let has_no_end = self.answer.body.framing == Framing::Close;
        self.last || self.answer.last || is_answered_by_it || has_no_end || self.unfinished
    }

    /// Whether the head of its answer finds room in the socket of a client that does not
    /// nap: nothing is before it, and it is short.
    fn answers_with_a_head_that_fits(&self) -> bool {
        let has_interim = self.answer.hints || self.expects == Expects::GoesOn;
        !self.pipelined && !has_interim && self.answer.padding + 1_000 < LEAST_ROOM
    }

    /// Take the longest bodies away.
    fn shorten(&mut self) {
        let mut sizes = vec![&mut self.body.size, &mut self.answer.body.size];
        if let Some(talk) = &mut self.answer.switch {
            sizes.extend([&mut talk.up, &mut talk.down]);
        }
        for size in sizes {
            *size = (*size).min(40_000);
        }
    }
}

fn without_body(exchange: &mut Exchange, host: Host) {
    exchange.host = host;
    exchange.method = "GET";
    exchange.body.framing = Framing::None;
    exchange.expects = Expects::Nothing;
}

fn exchange(rng: &mut Rng) -> Exchange {
    let method = *rng
        .pick(&["GET", "GET", "POST", "POST", "PUT", "HEAD", "DELETE"])
        .expect("some");
    let body = match method {
        "POST" | "PUT" => body(rng),
        _ => Body {
            framing: Framing::None,
            size: 0,
        },
    };
    let status = rng.pick(&[200, 200, 200, 201, 204, 304, 404, 500]);
    let status = *status.expect("some");
    Exchange {
        method,
        host: Host::Served,
        body,
        expects: match rng.below(8) {
            0 if body.framing != Framing::None => Expects::Waits,
            1 if body.framing != Framing::None => Expects::GoesOn,
            _ => Expects::Nothing,
        },
        padding: padding(rng),
        last: false,
        pipelined: rng.chance(1, 3),
        unfinished: false,
        answer: Answer {
            hints: rng.chance(1, 6),
            padding: padding(rng),
            status,
            body: self::body(rng),
            last: false,
            fault: None,
            switch: None,
        },
    }
}

/// Most often none. The longest ones fill half a buffer of the worker, so that the next head
/// is cut at its end.
pub(crate) fn padding(rng: &mut Rng) -> usize {
    match rng.below(4) {
        0 => rng.below(8_000) as usize,
        _ => 0,
    }
}

fn body(rng: &mut Rng) -> Body {
    let framing = match rng.below(2) {
        0 => Framing::Length,
        _ => Framing::Chunked(1 + rng.below(40_000) as usize),
    };
    Body {
        framing,
        size: size(rng),
    }
}

/// Often around the size of a buffer of the worker (16 KiB), sometimes more than the network
/// holds.
pub(crate) fn size(rng: &mut Rng) -> usize {
    let size = match rng.below(8) {
        0 => 0,
        1..=3 => rng.below(2_000),
        4 | 5 => 15_000 + rng.below(3_000),
        6 => rng.below(100_000),
        _ => rng.below(600_000),
    };
    size as usize
}

/// `least` is what the client has to send before the backend knows it.
fn talk(rng: &mut Rng, least: usize) -> Talk {
    let ends = [
        End::ClientEarly,
        End::BackendEarly,
        End::Client,
        End::Backend,
        End::ClientResets,
        End::BackendResets,
    ];
    let end = *rng.pick(&ends).expect("six ways");
    let (up, down) = (least + size(rng), size(rng));
    match end {
        End::ClientEarly => Talk { up, down: 0, end },
        End::BackendEarly => Talk {
            up: least,
            down,
            end,
        },
        _ => Talk { up, down, end },
    }
}

pub(crate) fn paces(rng: &mut Rng) -> Paces {
    Paces {
        client: pace(rng),
        backend: pace(rng),
    }
}

fn pace(rng: &mut Rng) -> Pace {
    let mut piece = || match rng.below(3) {
        0 => 1 + rng.below(200) as usize,
        1 => 1 + rng.below(50_000) as usize,
        _ => usize::MAX,
    };
    Pace {
        writes: piece(),
        reads: piece(),
        pause: Duration::from_micros(rng.below(3_000)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sweep that never draws a case says nothing of it. TO SEE THIS RED: give a `Client`
    /// one way less to end.
    #[test]
    fn a_sweep_draws_every_case() {
        let drawn = |draw: fn(u64) -> Scenario| -> String {
            (0..100).map(|seed| format!("{:?}", draw(seed))).collect()
        };
        let http = drawn(Scenario::http);
        let of_http = [
            "leave: End,",
            "leave: EndEarly",
            "leave: Reset",
            "leave: Wait",
            "host: Served",
            "host: Refused",
            "host: Unknown",
            "expects: Waits",
            "expects: GoesOn",
            "framing: Length",
            "framing: Chunked",
            "framing: Close",
            "method: \"HEAD\"",
            "status: 204",
            "status: 304",
            "last: true",
            "pipelined: true",
            "nap: Some(",
            "unfinished: true",
            "hints: true",
            "Cut {",
            "heard: true",
            "heard: false",
            "Silence(",
            "switch: Some(",
            "header: None",
            "source: V4",
            "source: V6",
            "additions: 0",
            "additions: 180",
        ];
        for case in of_http {
            assert!(http.contains(case), "no {case} in HTTP");
        }
        let https = drawn(Scenario::https);
        let of_https = [
            "versions: [TLSv1_2]",
            "versions: [TLSv1_3]",
            "groups: [X25519, secp384r1]",
            "protocols: []",
            "most: 100",
            "goodbye: Nothing",
            "goodbye: WithTheEnd",
            "goodbye: Alone",
            "is_eager: true",
        ];
        for case in of_https {
            assert!(https.contains(case), "no {case} in HTTPS");
        }
        let http2 = drawn(Scenario::http2);
        let of_http2 = [
            "speaks: Http1",
            "speaks: Http2(",
            "served: Http1",
            "served: Http2(",
            "tls: Some(",
            "tls: None",
            "header: Some(",
            "initial_window: 1,",
            "starts_alone: true",
            "padding: Some(",
            "waits_for_the_last_byte: true",
            "has_trailers: true",
            "parts: Ends",
            "parts: GoesAway",
            "parts: Resets",
            "parts: Waits",
            "mishap: Some(ClientLeaves(",
            "mishap: Some(ClientLeavesInside(",
            "mishap: Some(BackendLeaves(",
            "mishap: Some(BackendLeavesInside(",
            "mishap: Some(Silence)",
            "mishap: Some(SilenceInside)",
            "mishap: Some(BackendIsDone)",
            "mishap: Some(BackendHangsUp)",
        ];
        for case in of_http2 {
            assert!(http2.contains(case), "no {case} in HTTP/2");
        }
        let tcp = drawn(Scenario::tcp);
        let of_tcp = [
            "Tcp(Nowhere",
            "Tcp(FromClient",
            "Tcp(ToBackend",
            "Tcp(Through",
            "Tcp(Replaced",
            "end: ClientEarly",
            "end: BackendEarly",
            "end: Client ",
            "end: Backend ",
            "end: ClientResets",
            "end: BackendResets",
            "source: V6",
            "source: Nobody",
            "additions: 180",
            "asks: None",
            "asks: Some(InTls(",
            "asks: Some(AndGoesOn)",
            "end: ClientOnceHeard",
        ];
        for case in of_tcp {
            assert!(tcp.contains(case), "no {case} in TCP");
        }
    }
}
