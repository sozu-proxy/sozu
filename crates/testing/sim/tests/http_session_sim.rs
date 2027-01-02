//! Whole HTTP sessions, between clients and backends that do anything HTTP allows.
//!
//! The worker of `sozu_sim::worker` serves simulated clients and dials simulated
//! backends. Everything between the two is the code of a real worker, which is
//! `sozu_proto::server::Worker` itself: its turns, its accept queue and the sessions that it
//! closes to make room, the orders that it reads from its main process, then
//! `HttpSession` from the first byte of a client, `Mux`, its router, its connections and
//! its deadlines. Only its sockets are simulated, and they give their events as Linux
//! does. Each client and each cluster speaks HTTP/1.1 or HTTP/2. A seed runs one worker
//! after the other, and each has its own limits, timeouts and peers.
//!
//! Two parts of a session have their own harness: `session_start_walk` has what may come
//! before the first request, the PROXY header and the handshake of TLS, and
//! `websocket_pipe_walk` has what follows a `101`. Here nobody asks for an upgrade, and
//! everything is in clear. One trait of TLS is there all the same: some clients say
//! inside their stream that they end, as a `close_notify` does, and the kernel tells
//! nothing of it ([`SimNetwork::say_the_end`]).
//!
//! # The model
//!
//! The model is a proxy that never fails. Each request says which answer its backend
//! will give ([`Exchange`]), so what its client must receive is known when it is
//! asked. Everything else that a client can see needs an [`Excuse`], and that is
//! something that a peer or the network did: a client that went silent, a backend that
//! died before the end of its answer. The model knows nothing of streams or of
//! readiness, and two things of buffers: a head is as long as one at most, and a client
//! that never spoke gives those that it holds to a request that lacks one.
//!
//! # What it holds the worker to
//!
//! - An answer goes to the request that it answers, once, with every byte of both
//!   bodies. One that its backend cut is never presented as whole, and its beginning
//!   comes all the same. One that only the close of the connection ends says so.
//! - A session that can move does: once everybody cooperates, every request ends
//!   without any time passing ([`Harness::settle`]). It does not run for nothing
//!   either.
//! - A client waits at the door only while the worker is full, and can close nobody who
//!   never spoke. The worker closes a session, or a connection that it had no room for,
//!   as many times as it says so ([`World::makes_room`]).
//! - A worker that stops waits for the first request of a client that is opening its
//!   connection, for two seconds at most and as long as this one goes on. It answers what
//!   it has read, and leaves as soon as it can ([`World::is_awaited`]).
//! - A request reaches a second backend only if the first cannot have acted on it.
//! - A connection to a backend carries a second request only when nothing is left of
//!   the first. Any client may send it, once the one before has nothing there, unless
//!   the connection is for one client alone: it told its backend who that is
//!   ([`Exchange::private`]), or its backend said nothing to a request that was given up,
//!   and nothing since ([`Doubt`]).
//! - The connections that the worker keeps for the next request are those that its
//!   clients left so ([`Harness::check_rest`]), each until its time is over. When the
//!   backend ends one, no request of the turn that hears it goes there. With those in
//!   use, a backend has no more of them than it may have ([`World::notice_caps`]).
//! - No byte leaves outside the windows, the limits and the framing of the version
//!   that the peer speaks ([`Endpoint`]).
//! - Each request is logged once, for the cluster that answered it.
//! - A worker that stops leaves an HTTP/1.1 client between two requests the time that its
//!   listener says (`drain_timeout_seconds`), and no more. A request whose head it reads
//!   by then is served as any other one, and the answer says that the connection closes.
//!   The worker is over once these clients and the requests under way are. That time ends
//!   for all of them together, and for good, as soon as another client lacks a buffer, or a
//!   place among the connections of the worker: it closes them before it lets anybody go
//!   for that, and for nothing else.
//! - At the end nothing is left: no session, no buffer, no deadline, no count.

use std::{
    array,
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    ops::Range,
    rc::Rc,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use moonpool_sim::{
    RandomProvider, SimContext, SimRandomProvider, SimulationResult, Workload, assert_reachable,
    assert_sometimes, current_sim_seed,
};
use sozu_command_lib::{
    config::{DEFAULT_MAX_CONNECTION_ATTEMPTS, ListenerBuilder},
    proto::command::{
        Cluster, Header, HeaderPosition, HttpListenerConfig, PathRule, RequestHttpFrontend,
        RulePosition, SocketAddress,
    },
};
use sozu_proto::{admission::GATE_LOOK_DELAY, metrics::names};
use sozu_runtime_moonpool::net::{ConnectionId, ConnectionView, Ending, Phase, SimNetwork};
use sozu_sim::{
    Campaign, Grammar, Run, SwarmConfig,
    http1::Kind,
    peer::{
        Chat, Endpoint, Event, Head, Malformed, Part, Version,
        http1::{self, Http1, chunked},
        http2::{Http2, Settings, Style},
    },
    run_seeds,
    worker::{Limits, Worker},
};

const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "HTTP_SESSION",
    seeds: 256,
    steps: 400,
};

/// The clusters, by the host that names them, and how many backends each has.
const CLUSTERS: [(&str, usize); 2] = [("one.test", 2), ("two.test", 1)];

/// The cluster whose frontend adds one field to every message, and hides another one that
/// every peer writes.
const EDITED: usize = 1;
const ADDED: &str = "x-edge";
const HIDDEN: &str = "x-inside";

/// The field behind a body.
const TRAILER: &str = "x-behind";

/// What the log says of a client whose request was behind an answer that outlived the time
/// that a worker gives when it stops, and that nothing else explains.
const LOSES_THE_NEXT: &str = "gets no answer behind the one that outlived the stop";

/// What the log says when a worker that stops closes the clients that it left open.
const ENDS_THE_GRACE: &str = "who wait for another request make room for somebody";

/// The field of an interim head.
const HINT: &str = "link";

/// The field that makes a head long.
const FILLER: &str = "x-long";

/// The address of every client.
const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));

/// A response that answers nothing. No other one has its status.
const BABBLE: &[u8] = b"HTTP/1.1 202 Accepted\r\nx-exchange: babble\r\ncontent-length: 0\r\n\r\n";

/// A window that holds every answer, over HTTP/2.
const WIDE: u32 = 1 << 24;

const NO_ERROR: u32 = 0;
const PROTOCOL_ERROR: u32 = 1;
const INTERNAL_ERROR: u32 = 2;
const SETTINGS_TIMEOUT: u32 = 4;
const REFUSED_STREAM: u32 = 7;
const CANCEL: u32 = 8;

/// The stream that a worker names when it is about to stop, before it knows which one will
/// be the last (RFC 9113 §6.8).
const EVERY_STREAM: u32 = i32::MAX as u32;

/// So many buffers that every session finds one.
const ENOUGH_BUFFERS: usize = 1000;

/// How early a deadline can come: the wheel has slots of this size.
const TICK: Duration = Duration::from_millis(100);

/// How long the worker waits for an event, at most. It looks once a turn at the connections
/// at rest whose time is over.
const LONGEST_TURN: Duration = Duration::from_secs(1);

/// How long the worker waits for the acknowledgement of its SETTINGS, at least.
const SETTINGS_ACK_TIMEOUT: Duration = Duration::from_millis(4900);

/// What an answer has to bring to a client whose window is shut for the worker to count its
/// patience anew (`FC_STALL_CLEAR_FLOOR`).
const STALL_FLOOR: usize = 16_384;

/// How long a worker that stops waits for its HTTP/2 clients, once it told them.
const GRACE: Duration = Duration::from_secs(5);

/// How long it waits before that for a client that has asked for nothing yet: since the order,
/// and since it last heard of this one (`FIRST_REQUEST_GRACE`, `crates/proto/src/server.rs`).
const PATIENCE: Duration = Duration::from_secs(2);

/// The same for a client that said nothing at all, since its session began.
const FIRST_WORD: Duration = Duration::from_millis(50);

/// How long it waits for the next request of an HTTP/1.1 client that had one, when its listener
/// says nothing.
const IDLE_GRACE: Duration = Duration::from_secs(5);

/// What the clock of the worker can be ahead of the one of the model: each turn takes a
/// microsecond.
const DRIFT: Duration = Duration::from_millis(10);

/// The header of an HTTP/2 frame (RFC 9113 §4.1).
const FRAME_HEADER: usize = 9;

/// How long the worker listens to a client that broke the rules of its connection, and how
/// much it hears, so that the client learns why it is sent away.
const LAST_WORDS: Duration = Duration::from_secs(1);
const LAST_BYTES: usize = 256 * 1024;

/// How many rounds the peers may take to say all that they have to: past that, they move for
/// nothing. The slowest ones say little in a round, since a socket may take 200 bytes at once,
/// and a padded frame may hold 20 bytes of a body in 285.
const MOST_ROUNDS: usize = 100_000;

/// How many streams an HTTP/2 session keeps room for when it has none
/// (`h2_stream_shrink_ratio`).
const SPARE_STREAMS: usize = 2;

/// How a seed ends.
#[derive(Clone, Copy, Debug)]
enum Finale {
    /// The clients go away.
    Leave,
    /// The worker stops, and its peers go on.
    Stop,
    /// Nobody does anything any more.
    Silence,
}

/// The peers of the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Clients,
    Backends,
}

/// What a seed can do at each step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// The worker takes a turn.
    Turn,
    /// Everybody does all they can, until nothing moves.
    Settle,
    /// One side sends and receives until nothing moves. The other one does nothing.
    Rush(Side),
    /// A client connects.
    Connect,
    /// A client asks for one thing or for several, behind what it asked before.
    Ask,
    ClientSends,
    ClientReceives,
    /// A backend accepts a connection.
    Accept,
    BackendSends,
    BackendReceives,
    /// The next request is a special one.
    Next(Twist),
    /// Time passes.
    Sleep,
    /// A client goes away.
    ClientLeaves,
    /// A client sends nothing more, and waits for its answers.
    ClientEnds,
    /// A client gives up on one request, when it can say so.
    ClientCancels,
    /// A client breaks a rule of HTTP/2, on one of its streams or on its connection.
    ClientBreaks,
    /// A backend refuses a connection.
    Refuse,
    /// A connection of a backend dies.
    BackendDies,
    /// A backend finishes what it does on a connection, and takes nothing else there, when
    /// it can say so.
    BackendRetires,
    /// An idle backend sends bytes that nobody asked for.
    BackendBabbles,
    /// The worker loses its route to a backend, or finds it again.
    Route,
    /// A peer lets the worker send more on one stream or on its connection.
    OpenWindow,
    /// A peer changes a setting, or asks whether the worker is there.
    Chat,
    /// A backend leaves the configuration.
    RemoveBackend,
    /// One that left comes back.
    AddBackend,
    /// The limit of connections of a backend changes, or goes.
    Cap,
}

/// What makes a request, or the answer to it, special.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Twist {
    /// Nobody serves its host.
    UnknownHost,
    /// Its head breaks a rule of HTTP.
    Broken,
    /// The first backends that hear of it die.
    Deadly,
    /// Its answer has no body, whatever its fields say.
    Bodiless,
    /// Its bodies are large.
    Large,
    /// Its client waits for a `100 Continue` before it sends the body.
    Expect,
    /// It is the last one of its client's connection, and says so.
    LastOfClient,
    /// Interim responses come before the answer.
    Interim,
    /// The answer does not wait for the end of the request.
    Early,
    /// Nothing but its end says how long the answer is.
    UntilClose,
    /// The answer says that it is the last one of the backend's connection.
    LastOfBackend,
    /// The backend gives up in the middle of the answer.
    Cut,
    /// More bytes come behind the answer.
    Surplus,
    /// A field comes behind each body that has a place for it.
    Trailers,
    /// One of its heads is about as long as a buffer of the worker, or longer.
    LongHead,
    /// It proves who its client is for the whole connection to the backend.
    Private,
}

/// The heads of a request and of its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Request,
    Interim,
    Answer,
}

impl Grammar<42> for Action {
    const SIM: &'static str = "http_session";
    const MANDATORY: usize = 9;
    const TABLE: [(Self, u32); 42] = [
        (Action::Turn, 30),
        (Action::Settle, 2),
        (Action::Connect, 3),
        (Action::Ask, 8),
        (Action::ClientSends, 14),
        (Action::ClientReceives, 10),
        (Action::Accept, 6),
        (Action::BackendSends, 14),
        (Action::BackendReceives, 10),
        (Action::Rush(Side::Clients), 2),
        (Action::Rush(Side::Backends), 2),
        (Action::Next(Twist::UnknownHost), 2),
        (Action::Next(Twist::Broken), 1),
        (Action::Next(Twist::Deadly), 3),
        (Action::Next(Twist::Bodiless), 2),
        (Action::Next(Twist::Large), 2),
        (Action::Next(Twist::Expect), 2),
        (Action::Next(Twist::LastOfClient), 2),
        (Action::Next(Twist::Interim), 2),
        (Action::Next(Twist::Early), 2),
        (Action::Next(Twist::UntilClose), 2),
        (Action::Next(Twist::LastOfBackend), 1),
        (Action::Next(Twist::Cut), 2),
        (Action::Next(Twist::Surplus), 1),
        (Action::Next(Twist::Trailers), 2),
        (Action::Next(Twist::LongHead), 2),
        (Action::Next(Twist::Private), 2),
        (Action::Sleep, 4),
        (Action::ClientLeaves, 1),
        (Action::ClientEnds, 2),
        (Action::ClientCancels, 1),
        (Action::ClientBreaks, 1),
        (Action::Refuse, 1),
        (Action::BackendDies, 2),
        (Action::BackendRetires, 1),
        (Action::BackendBabbles, 1),
        (Action::Route, 1),
        (Action::OpenWindow, 6),
        (Action::Chat, 2),
        (Action::RemoveBackend, 1),
        (Action::AddBackend, 1),
        (Action::Cap, 1),
    ];
}

/// What the peers do while the worker works: all of it, or its beginning only.
const MOVES: [Action; 6] = [
    Action::ClientReceives,
    Action::BackendSends,
    Action::ClientSends,
    Action::Accept,
    Action::BackendReceives,
    Action::OpenWindow,
];

/// How a message says where its body ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
    /// It has no body.
    Bare,
    Length,
    /// In chunks of this size. HTTP/2 has none, and says nothing.
    Chunked(usize),
    /// With the connection. HTTP/2 says nothing.
    Close,
}

#[derive(Clone, Copy, Debug)]
struct Body {
    framing: Framing,
    size: usize,
    /// How long the value of the field behind it is, when there is one.
    trailer: Option<usize>,
}

/// One request, and the answer that its backend will give.
#[derive(Debug)]
struct Exchange {
    client: usize,
    method: &'static str,
    /// The cluster that serves its host.
    cluster: Option<usize>,
    body: Body,
    expects: bool,
    last: bool,
    broken: bool,
    /// The one of its heads that is long, and how much of a buffer it takes.
    long: Option<(Place, usize)>,
    /// How long the field is that makes it so.
    filler: usize,
    /// That head fits in no buffer.
    over: bool,
    /// The connection to its backend is for its client alone from then on: it says who the
    /// client is ([`Twist::Private`]), or the backend may not read all of it.
    private: bool,
    /// How many more backends die when they hear of it.
    deadly: usize,
    answer: Answer,
    /// Where its head starts and ends in what its client writes.
    head: Range<usize>,

    /// Each time that the request reached a backend.
    attempts: Vec<Attempt>,
    /// The tries that no backend saw, at the most: a connection died before the request
    /// arrived.
    misses: usize,
    /// The backends of its cluster that the worker could not reach since. It tries each of
    /// them once, unless time passes.
    unreachable: BTreeSet<SocketAddr>,
    got: Got,
    excuses: BTreeSet<Excuse>,
    /// The clients that have said nothing and held buffers since before the worker read it, or
    /// those that wait for another request of theirs when the worker stops.
    /// The worker closes them before it refuses a request for want of a buffer.
    silent_holders: BTreeSet<ConnectionId>,
    /// The worker had the whole answer when everybody went silent. It waits for the client,
    /// so nothing may take its place.
    in_hand: bool,
    /// How long nothing of it moved. Over HTTP/2, nothing else that its client says counts.
    quiet: Duration,
    /// The same, for its client alone: what moves on the side of its backend does not count.
    still: Duration,
    /// How long the window of its client has been shut on the rest of its answer, at the
    /// most, and how much came all the same. What the client opens and the worker fills at
    /// once does not count, under [`STALL_FLOOR`]. The model does not ask that the worker
    /// had something left to send.
    shut: Option<(Duration, usize)>,
    /// How long ago the worker read the head of the request, and the first head that its
    /// backend answers.
    asked: Duration,
    answered: Duration,
    /// The worker was told to stop before it answered, and had time for the request: the
    /// answer says that the connection closes.
    is_last: bool,
    /// The worker had the head of its answer before it heard that it stops: that answer does
    /// not say that the connection closes.
    begun_before_stop: bool,
    /// Whether the worker had read its head by then.
    read_before_stop: bool,
    /// The worker refused it at once, which gave its client no more time.
    refused: bool,
    /// Its client went away before it ended the stream of the request, which is whole for
    /// the worker all the same ([`Self::whole_at`]).
    unended: bool,
    /// The worker had the head of the answer, and maybe no room for it in the socket of the
    /// client.
    crowded: bool,
    /// The other streams of the client whose frames it was in the middle of by then
    /// ([`World::obstacles`]).
    behind: BTreeSet<u32>,
}

#[derive(Debug)]
struct Answer {
    interim: Vec<u16>,
    /// How long the field is that each interim head carries.
    hint: usize,
    status: u16,
    body: Body,
    early: bool,
    last: bool,
    /// How much of it leaves, in thousandths, and how the backend gives up then.
    cut: Option<(usize, Cut)>,
    surplus: bool,
}

#[derive(Clone, Copy, Debug)]
enum Cut {
    Connection(Ending),
    /// Only this stream, when there are streams.
    Stream(u32),
}

/// How far a request is on one connection of a backend.
#[derive(Debug)]
struct Attempt {
    link: ConnectionId,
    stream: u32,
    /// How much of its body arrived.
    body: usize,
    whole: bool,
    /// Where the heads of the answer are in what the backend writes on the connection, the
    /// final one behind the interim ones.
    heads: Vec<Range<usize>>,
    /// Where its body starts, when nothing but the end of the connection ends it.
    endless: Option<usize>,
    /// Where the backend ended such a body.
    ended: Option<usize>,
    /// The whole answer left before the whole request arrived.
    overtaken: bool,
    /// How much of what the backend sent the worker had read when it sent the request, at
    /// least.
    known: usize,
}

/// A request was given up, and the worker takes the backend for one that may be gone
/// without a word, if it saw no answer begin. The connection is for the client of this
/// request until the worker reads what the backend says next.
#[derive(Clone, Copy, Debug)]
struct Doubt {
    /// How much the worker had read of the connection when it gave up, at least. Once it has
    /// read more, or when the answer had begun, the connection may be for anybody.
    from: Option<usize>,
    /// How much the backend had sent when it heard of it. Once the worker has read more, the
    /// connection is for anybody.
    until: usize,
}

impl Doubt {
    /// Whether the worker, that has read `read` bytes, cannot have heard the backend.
    fn is_sure(&self, read: usize) -> bool {
        self.from.is_some_and(|from| read <= from)
    }
}

/// How far its client is with an answer.
#[derive(Debug, Default)]
struct Got {
    interim: usize,
    /// The status of a response of Sōzu's own, or 0 for the one of the backend.
    head: Option<u16>,
    body: usize,
    whole: bool,
}

/// Why a client may not get the answer of its backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Excuse {
    /// The client went away.
    ClientLeft,
    /// The client broke a rule.
    Broken,
    /// A connection to a backend that carried the request, or would have, failed.
    BackendFailed,
    /// Its backend had just sent bytes that pass for the answer.
    Babble,
    /// Every backend of its cluster refused a connection not long ago.
    NoBackend,
    /// Nobody said anything for as long as a timeout.
    Silence,
    /// The worker closed its session to make room, or had no room for it.
    Evicted,
    /// The worker stops, and did not hold the request by the time that it gives.
    Stopping,
    /// The worker stops, and held the request behind an answer that began before the stop
    /// and ends after the time that it gives. It closes the connection there.
    Outlived,
    /// The worker has few buffers.
    NoBuffer,
    /// Its client address has other connections to its cluster, as many as it may.
    Crowd,
    /// The head of the request fits in no buffer.
    LongRequest,
    /// A head of its answer does not, or found one that other heads had filled.
    LongAnswer,
}

/// The addresses of the backends of a cluster.
fn backends(cluster: usize) -> impl Iterator<Item = SocketAddr> {
    let ports = (0..CLUSTERS[cluster].1).map(move |backend| 100 * (cluster + 1) + backend);
    ports.map(|port| SocketAddr::from(([10, 0, 0, 1], port as u16)))
}

/// The cluster of a backend.
fn cluster_of(backend: SocketAddr) -> usize {
    usize::from(backend.port() / 100) - 1
}

/// What the bodies are made of: each is a piece of this ring, and starts at a place of its
/// own ([`body_bytes`]).
static NOISE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let scatter = |place: u64| (place.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32).pow(2);
    (0..65_521).map(|it| (scatter(it) >> 24) as u8).collect()
});

/// The bytes of a body from `offset`, up to `most` of them. Bytes that come from another
/// body, or that moved, do not pass for the ones that were sent.
fn body_bytes(exchange: usize, answer: bool, offset: usize, most: usize) -> &'static [u8] {
    let start = (2 * exchange + usize::from(answer)) * 7919;
    let bytes = &NOISE[(start + offset) % NOISE.len()..];
    &bytes[..bytes.len().min(most)]
}

/// Check that `got` comes at `offset` of a body.
fn check_bytes(exchange: usize, answer: bool, mut offset: usize, mut got: &[u8]) {
    while !got.is_empty() {
        let sent = body_bytes(exchange, answer, offset, got.len());
        let (piece, rest) = got.split_at(sent.len());
        assert!(
            piece == sent,
            "{exchange}: other bytes than those sent, behind {offset}"
        );
        (offset, got) = (offset + piece.len(), rest);
    }
}

type Fields = Vec<(&'static str, String)>;

/// What the frontend of `cluster` made of the fields of a head. An interim head loses what
/// it hides, and gains nothing.
fn check_edits(cluster: usize, head: &Head, interim: bool) {
    let edited = cluster == EDITED;
    let count = |name| head.fields(name).count();
    assert_eq!(count(HIDDEN), usize::from(!edited), "{head:?}");
    assert_eq!(count(ADDED), usize::from(edited && !interim), "{head:?}");
}

/// How much of a buffer a head takes: all of it over HTTP/1.1, its names and its values over
/// HTTP/2. The worker does not keep the version in front of a status.
fn room(version: Version, start: [&str; 3], fields: &Fields) -> usize {
    let sizes = fields.iter().map(|(name, value)| name.len() + value.len());
    let kept = start.strip_prefix(&["HTTP/1.1"]).unwrap_or(&start[..]);
    match version {
        Version::Http1 => http1::head(&kept.join(" "), fields).len(),
        // The scheme is as long as the name of the host, which becomes `:authority`.
        Version::Http2 => {
            let start = kept[..kept.len() - 1].iter().map(|part| part.len());
            start.chain(sizes).sum()
        }
    }
}

impl Body {
    /// The fields that say how the body ends, and the body.
    fn encode(self, exchange: usize, answer: bool, version: Version) -> (Fields, Vec<u8>) {
        let mut bytes = Vec::with_capacity(self.size);
        while bytes.len() < self.size {
            let left = self.size - bytes.len();
            bytes.extend_from_slice(body_bytes(exchange, answer, bytes.len(), left));
        }
        match self.framing {
            Framing::Bare => (vec![], vec![]),
            Framing::Length => (vec![("content-length", self.size.to_string())], bytes),
            Framing::Chunked(size) if version == Version::Http1 => (
                vec![("transfer-encoding", "chunked".to_owned())],
                chunked(&bytes, size, &self.trailers(exchange, answer)),
            ),
            Framing::Chunked(_) | Framing::Close => (vec![], bytes),
        }
    }

    /// The fields behind it.
    fn trailers(self, exchange: usize, answer: bool) -> Fields {
        let side = if answer { "answer" } else { "request" };
        let value = |size| format!("{side} {} {exchange}", "x".repeat(size));
        let trailer = self.trailer.map(|size| (TRAILER, value(size)));
        trailer.into_iter().collect()
    }

    /// Check the fields that came behind it. HTTP/1.1 has a place for them in chunks only
    /// (RFC 9112 §7.1.2).
    fn check_trailers(self, id: usize, answer: bool, version: Version, got: &[(String, String)]) {
        let place = version == Version::Http2 || self.framing != Framing::Length;
        let mut sent = self.trailers(id, answer);
        sent.retain(|_| place);
        let sent = sent.into_iter();
        let sent: Vec<_> = sent.map(|(name, value)| (name.to_owned(), value)).collect();
        assert_eq!(got, sent, "{id}: other trailers");
    }
}

impl Exchange {
    /// Whether an answer has no body, whatever its fields say.
    fn is_bodiless(&self, status: u16) -> bool {
        self.method == "HEAD" || status == 204 || status == 304
    }

    /// Where the request ends for the worker, in what its client writes. `end` is where its
    /// client ends the stream: behind a `Content-Length: 0`, nobody waits for that.
    fn whole_at(&self, end: Option<usize>) -> Option<usize> {
        let empty = self.body.framing == Framing::Length && self.body.size == 0;
        if empty { Some(self.head.end) } else { end }
    }

    /// Whether the client has all that the head of the answer announces. It needs nothing
    /// else, even when the backend gives up before it says that it is done.
    fn is_all_there(&self) -> bool {
        let announces = self.answer.body.framing == Framing::Length;
        let announces = announces || self.is_bodiless(self.answer.status);
        announces && self.got.body == self.body_owed()
    }

    /// How many bytes of body the client must receive.
    fn body_owed(&self) -> usize {
        match self.is_bodiless(self.answer.status) {
            true => 0,
            false => self.answer.body.size,
        }
    }

    /// Make one of its heads as long as it was planned. The answer is how long the field is
    /// that does it, and how much of a buffer the head takes.
    fn stretch(
        &self,
        place: Place,
        version: Version,
        start: [&str; 3],
        fields: &mut Fields,
    ) -> (usize, usize) {
        let Some((_, size)) = self.long.filter(|(long, _)| *long == place) else {
            return (0, room(version, start, fields));
        };
        fields.push((FILLER, String::new()));
        let room = room(version, start, fields);
        let filler = size.saturating_sub(room);
        fields.last_mut().expect("the one just added").1 = "l".repeat(filler);
        (filler, room + filler)
    }

    /// Whether one of its heads is the long one.
    fn is_long(&self, place: Place) -> bool {
        self.long.is_some_and(|(long, _)| long == place)
    }

    /// Check that a head came whole. One that fits in no buffer cannot.
    fn check_filler(&self, id: usize, place: Place, head: &Head) {
        let long = self.is_long(place);
        assert!(!long || !self.over, "{id}: {place:?} fits in no buffer");
        let filler = if long { self.filler } else { 0 };
        let got = head.field(FILLER).map_or(0, str::len);
        assert_eq!(got, filler, "{id}: {place:?} has lost some of its {FILLER}");
        assert_sometimes!(long, "a head that fills a buffer goes through");
    }

    /// Whether the worker sends it again when a kept connection dies under it, before a
    /// byte of the answer. It keeps the few bytes of one without a body, and nothing that a
    /// buffer could not hold.
    fn can_come_twice(&self) -> bool {
        let few = self.body.framing == Framing::Bare && !self.is_long(Place::Request);
        self.method != "POST" && few
    }

    /// Whether the worker may have tried to serve it as often as it does.
    fn is_given_up(&self) -> bool {
        let tries = self.attempts.len() + self.misses + self.unreachable.len();
        tries >= DEFAULT_MAX_CONNECTION_ATTEMPTS as usize
    }

    fn check_head(&self, id: usize, head: &Head) {
        assert_eq!(head.status(), self.answer.status, "{id}: another status");
        self.check_filler(id, Place::Answer, head);
        if self.answer.body.framing == Framing::Length {
            let length = self.answer.body.size.to_string();
            assert_eq!(
                head.field("content-length"),
                Some(&*length),
                "{id}: {head:?}"
            );
        }
    }

    fn check_body(&mut self, id: usize, bytes: &[u8]) {
        check_bytes(id, true, self.got.body, bytes);
        self.got.body += bytes.len();
        assert!(
            self.got.body <= self.body_owed(),
            "{id} got more than its answer"
        );
    }

    /// Sōzu answered by itself. It needs a reason to. `flooded` says whether a head that fits
    /// in no buffer may have come in place of the answer.
    fn check_default_answer(&self, id: usize, status: u16, streams: bool, flooded: bool) {
        let excused = |excuse| self.excuses.contains(&excuse);
        let silence = excused(Excuse::Silence) && !self.in_hand;
        let allowed = match status {
            400 => excused(Excuse::Broken),
            404 => self.cluster.is_none(),
            408 | 504 => silence,
            413 => excused(Excuse::LongRequest),
            502 => {
                // An HTTP/2 backend that acknowledges nothing breaks its connection.
                excused(Excuse::BackendFailed)
                    || excused(Excuse::Babble)
                    || (streams && (silence || excused(Excuse::LongAnswer)))
            }
            507 => {
                let another = flooded && excused(Excuse::Babble);
                !streams && (excused(Excuse::LongAnswer) || another)
            }
            429 => excused(Excuse::Crowd),
            503 => {
                excused(Excuse::BackendFailed)
                    || excused(Excuse::NoBackend)
                    || silence
                    || (excused(Excuse::NoBuffer) && self.silent_holders.is_empty())
                    || self.is_given_up()
            }
            _ => false,
        };
        assert!(
            allowed,
            "{id}: Sōzu answers {status} without a reason, {self:?}"
        );
    }
}

/// What the worker did with one connection, and when. Its peer learns it later: what the
/// worker writes waits until the peer receives it.
#[derive(Default)]
struct Work {
    /// How long the worker has neither read nor written a byte there. What an HTTP/1.1
    /// client sends behind its request says nothing of the answer ([`World::reads_ahead`]),
    /// and does not count.
    quiet: Duration,
    /// How long it has written none.
    mute: Duration,
    /// Its last words did not all have room.
    choked: bool,
    /// How long its words have lacked room, whatever little left in the meantime.
    cramped: Duration,
    /// The turns whose words the peer has not all received.
    turns: VecDeque<Words>,
    /// What the worker had read there before the last words that the peer has all received.
    heard: usize,
    /// What had come from the peer when the last turn began in which the worker held the
    /// connection, and when the one before began. The worker runs its sessions in the order
    /// of the events, so it only knows of the latter in all of the last turn.
    come: usize,
    known: usize,
}

/// What the worker wrote in one turn.
struct Words {
    /// How much it had written there by the end of it, and read before it.
    written: usize,
    read: usize,
    /// How long ago it had them ready, at the most, if those before were all that it had.
    age: Duration,
    /// The same, if they were behind others that had no room either.
    cramped: Duration,
}

impl Work {
    fn turn(&mut self, before: Option<&ConnectionView>, after: &ConnectionView, ahead: bool) {
        let (read, written) = before.map_or((0, 0), |it| (it.read, it.written));
        if let Some(before) = before.filter(|it| it.held) {
            self.known = std::mem::replace(&mut self.come, before.read + before.unread);
        }
        // What the worker writes once there is room may have waited for it all along, and it
        // may write only in the turn behind the one in which the room came.
        let waits = after.waits_for_room || (self.choked && after.written == written);
        let choked = std::mem::replace(&mut self.choked, waits);
        let age = if choked { self.mute } else { Duration::ZERO };
        if !choked {
            self.cramped = Duration::ZERO;
        }
        if after.written > written || (after.read > read && !ahead) {
            self.quiet = Duration::ZERO;
        }
        if after.written > written {
            self.mute = Duration::ZERO;
            let written = after.written;
            let cramped = self.cramped;
            self.turns.push_back(Words {
                written,
                read,
                age,
                cramped,
            });
        }
    }

    fn time_passes(&mut self, time: Duration) {
        self.quiet += time;
        self.mute += time;
        self.cramped += time;
        for words in &mut self.turns {
            words.age += time;
            words.cramped += time;
        }
    }

    /// The peer received all that the worker wrote before `received`.
    fn reaches(&mut self, received: usize) {
        while let Some(words) = self.turns.pop_front_if(|words| words.written <= received) {
            self.heard = words.read;
        }
    }

    /// How old the words that the peer receives now are, at the most.
    fn age(&self) -> Duration {
        self.turns.front().map_or(Duration::ZERO, |words| words.age)
    }

    /// What the worker had read there before its last words.
    fn last_word(&self) -> usize {
        self.turns.back().map_or(self.heard, |words| words.read)
    }
}

/// Whether a client has a session, and neither side of its connection has ended.
fn is_open(view: &ConnectionView) -> bool {
    view.held && !view.is_outside() && !view.send_ended && !view.peer_ended
}

/// Whether the worker gave up on a peer that acknowledges nothing (RFC 9113 §6.5.3).
fn is_lapsed(unsettled: Duration) -> bool {
    unsettled + TICK >= SETTINGS_ACK_TIMEOUT
}

/// One connection of a client.
struct Client {
    id: ConnectionId,
    version: Version,
    peer: Box<dyn Endpoint>,
    /// What has no whole answer yet, by stream.
    streams: BTreeMap<u32, usize>,
    /// The stream of the next request.
    next: u32,
    /// The bodies that wait for a `100 Continue`, by stream.
    held: BTreeMap<u32, Vec<u8>>,
    /// The requests that may have had their answer before the worker read the whole of
    /// them, or behind a mistake of their client, by stream.
    overtaken: BTreeMap<u32, usize>,
    /// The requests that it gave up on, by stream, and where it says so.
    dropped: BTreeMap<u32, (usize, usize)>,
    work: Work,
    sent: usize,
    /// How much it receives at once until everybody cooperates, at most.
    gulp: usize,
    /// It connects, and never says anything.
    shy: bool,
    /// As a browser does, it opens its windows wide each time it asks for something, over
    /// HTTP/2. The other ones have those of their settings.
    wide: bool,
    /// Nothing more is asked on it.
    closing: bool,
    /// The last stream that the worker says it looks at, over HTTP/2.
    told: Option<u32>,
    /// It broke the rules of its connection, over HTTP/2.
    broken: Option<Broken>,
    /// The client ended its stream. It still receives.
    mute: bool,
    /// The client went away.
    left: bool,
    /// The whole requests that it left without their answers.
    owed: Vec<usize>,
    /// It received the end of the connection.
    ended: bool,
    /// It had asked for nothing when the worker was told to stop.
    opening: bool,
    /// How long the worker has waited for its first request since.
    spared: Duration,
    /// The worker does not wait for that request any more.
    dismissed: bool,
    /// How long a worker that stops kept the connection when it had nothing more to write
    /// there, nor to read.
    lingered: Duration,
    /// How long the worker has waited for the rest of a head, over HTTP/1.1, and for which
    /// one, once there was a first one.
    late: (Duration, Option<usize>),
    /// How long ago it connected.
    age: Duration,
    /// Whether nothing moved for as long as a timeout since the last whole answer.
    silent: bool,
    /// How long its settings have waited to be acknowledged, over HTTP/2.
    unsettled: Duration,
    /// It received a whole answer since.
    served: bool,
    /// The worker closed its session to make room.
    evicted: bool,
    /// For how long it has been outside while the worker had room.
    outside: Duration,
    /// How things stood when the worker let go of the connection, once it did.
    parting: Option<Parting>,
}

/// How things stood between the worker and a client when their connection closed.
#[derive(Clone, Copy, Debug, Default)]
struct Parting {
    /// The last words of the worker had no room.
    choked: bool,
    /// The client had not received the ones before for as long as the worker waits.
    deaf: bool,
    /// The worker was about to stop.
    stopping: bool,
    /// It was, and the client had time left to ask for something, or had none left. It had
    /// nothing under way.
    early: bool,
    late: bool,
    /// It was, and the clients between two requests held buffers all through that turn.
    hoarding: bool,
}

impl Client {
    /// The requests that it waits for, by stream, for all that the worker knows: it may
    /// have given up on one in words that did not leave.
    fn awaits(&self) -> impl Iterator<Item = (u32, usize)> + '_ {
        let unsaid = self.dropped.iter().filter(|(_, (_, at))| *at > self.sent);
        let unsaid = unsaid.map(|(stream, (id, _))| (*stream, *id));
        let streams = self.streams.iter().map(|(stream, id)| (*stream, *id));
        streams.chain(unsaid)
    }

    /// How long ago something last moved that gives the client more time. Over HTTP/2, that
    /// is a piece of a request or of an answer.
    fn idle(&self, number: usize, exchanges: &[Exchange]) -> Duration {
        let its = exchanges.iter().filter(|it| it.client == number);
        let quiet = its.map(|exchange| exchange.quiet).chain([self.age]).min();
        match (self.version, quiet) {
            (Version::Http2, Some(quiet)) => quiet.max(self.work.quiet),
            _ => self.work.quiet,
        }
    }

    /// Whatever came of its silence has arrived, if it received a whole answer since.
    fn forget_silence(&mut self) {
        if self.served {
            (self.served, self.silent) = (false, false);
        }
    }

    /// Whether it said that it gave up on a request. What a backend still takes of it gives
    /// the client no more time.
    fn gave_up(&self, id: usize) -> bool {
        let mut dropped = self.dropped.values();
        dropped.any(|(it, at)| *it == id && *at <= self.sent)
    }

    /// How much the worker may send on a stream, once it has read `read` bytes.
    fn window(&self, stream: u32, read: usize) -> usize {
        let all = self.peer.window(0, read);
        all.min(self.peer.window(stream, read))
    }

    /// Its last answer is whole, and so was the request when the worker answered it. One
    /// that stops does not wait for what the client may still say.
    fn check_linger(&self, number: usize) {
        assert!(
            self.lingered <= TICK * 2 || !self.overtaken.is_empty(),
            "the worker stops, and keeps client {number} for {:?} after its last answer",
            self.lingered
        );
    }

    /// The answer to `exchange` is whole. `read` is what the worker had read when it ended
    /// it, at the latest. Tells whether that was before the end of the request.
    fn note_answer(&mut self, stream: u32, id: usize, exchange: &Exchange, read: usize) -> bool {
        let end = self.peer.end_of(stream);
        let unread = end.is_none_or(|end| end > read);
        let early = match exchange.got.head {
            Some(0) => exchange.attempts.last().is_some_and(|it| it.overtaken),
            // The worker answers as soon as it likes.
            _ => end != Some(exchange.head.end),
        };
        if unread || early || exchange.excuses.contains(&Excuse::Broken) {
            self.overtaken.insert(stream, id);
        }
        unread
    }
}

/// A connection that its client broke.
struct Broken {
    /// How much the client had written by then.
    at: usize,
    /// How long ago the worker read it.
    age: Duration,
    /// The worker had said its last words by then, for another reason.
    too_late: bool,
}

/// One connection to a backend.
struct Link {
    cluster: usize,
    version: Version,
    peer: Box<dyn Endpoint>,
    /// The client whose request came last there, once one came. Its session holds the
    /// connection as long as the request is not over ([`Self::holder`]).
    client: Option<usize>,
    /// Nobody but this client may use it ([`Exchange::private`]).
    private: bool,
    /// Or not until the worker hears the backend.
    doubt: Option<Doubt>,
    /// How much the worker had written there behind each turn that wrote, and how much it
    /// had read before it.
    writes: VecDeque<(usize, usize)>,
    /// How long it has been at rest, for whoever asks next.
    rested: Duration,
    /// The requests that it carries, by stream, until both sides are done with them.
    streams: BTreeMap<u32, usize>,
    /// The highest stream that ever carried one.
    last: u32,
    sent: usize,
    received: usize,
    /// How much of what the backend sent the worker read while the connection was at rest:
    /// no session ran for it.
    heard_at_rest: usize,
    /// How much of it the worker had read when it heard that it stops.
    read_before_stop: usize,
    /// How much it receives at once until everybody cooperates, at most.
    gulp: usize,
    /// Whether the worker took a turn since the backend accepted it.
    known: bool,
    /// How it ends once that many bytes left.
    then: Option<(usize, Ending)>,
    /// How it ends once the backend heard what comes.
    doomed: Option<Ending>,
    /// Why no other request may come, once that many bytes left.
    spoiled: Option<(usize, &'static str)>,
    /// Behind its goodbye, the backend waits for the worker to close it.
    patient: bool,
    spent: Option<Spent>,
    /// The worker took what the backend said out of turn for the answer to a request that
    /// was on its way. Nothing tells it since: each request gets the answer to the
    /// one before.
    misled: bool,
    /// Once the worker has read that much there, a head that fits in no buffer has filled
    /// one, on a connection where it was misled.
    flooded_at: Option<usize>,
    /// A request that this head does not answer had the 507 that it gives. There is one.
    flood_told: bool,
    /// The backend received the end of the connection.
    ended: bool,
    /// The backend ended its stream. It still receives.
    mute: bool,
    /// Nothing moves any more.
    dead: bool,
    /// The backend reset it.
    reset: bool,
    work: Work,
    /// How long ago a piece of a message last moved there, over HTTP/2.
    still: Duration,
    /// How long the settings of the worker have waited to be acknowledged, over HTTP/2.
    unsettled: Duration,
}

impl Link {
    /// Whether it may serve anybody, as far as its backend knows.
    fn is_at_rest(&self) -> bool {
        self.client.is_some() && self.streams.is_empty() && self.is_for_anybody()
    }

    /// Whether the next request there may be that of any client, if there is room for one.
    fn is_for_anybody(&self) -> bool {
        !self.private && self.doubt.is_none() && !self.dead && self.peer.takes_requests()
    }

    /// The client that the requests on their way there are for, when nobody else may send
    /// one. A connection at rest may serve any client next. Over HTTP/2 the worker may have
    /// given up a stream, and the connection with it, before the backend knows: its client
    /// did, or the whole answer came before the end of the request. The worker has `read`
    /// that much there.
    fn holder(&self, clients: &[Client], read: usize) -> Option<usize> {
        let client = self.client?;
        let mut its = self.streams.iter();
        let is_held = match self.version {
            Version::Http1 => its.next().is_some(),
            Version::Http2 => its.any(|(stream, id)| {
                let end = self.peer.end_of(*stream);
                !end.is_some_and(|end| end <= read) && !clients[client].gave_up(*id)
            }),
        };
        is_held.then_some(client)
    }

    /// Whether it may serve anybody, as far as the worker knows, which has `read` that much
    /// there.
    fn is_free(&self, clients: &[Client], read: usize) -> bool {
        self.client.is_some() && self.holder(clients, read).is_none() && self.is_for_anybody()
    }

    /// Whether the backend said goodbye, and every request that it had is over.
    fn is_useless(&self) -> bool {
        self.version == Version::Http2 && self.spoiled.is_some() && self.streams.is_empty()
    }

    /// How long ago something last moved that gives the backend more time. Over HTTP/2, that
    /// is a piece of a request or of an answer.
    fn idle(&self) -> Duration {
        match self.version {
            Version::Http1 => self.work.quiet,
            Version::Http2 => self.still.max(self.work.quiet),
        }
    }

    /// Make a head of an answer as long as it was planned ([`Exchange::stretch`]). The worker
    /// gives up on the answer when the head does not fit in a buffer, and on the connection
    /// too over HTTP/1.1: what comes there is the rest of that head. Where it was misled,
    /// the next request may have left before that head came ([`Link::flooded_at`]).
    fn stretch(
        &mut self,
        exchange: &mut Exchange,
        place: Place,
        start: [&str; 3],
        fields: &mut Fields,
        buffer_size: usize,
    ) {
        if !exchange.is_long(place) {
            return;
        }
        let (filler, room) = exchange.stretch(place, self.version, start, fields);
        exchange.filler = filler;
        exchange.over = room > buffer_size;
        if !exchange.over {
            return;
        }
        exchange.excuses.insert(Excuse::LongAnswer);
        if self.misled {
            // The worker does not keep the version that a head starts with, nor its space.
            let filled = self.peer.written() + start[0].len() + 1 + buffer_size;
            self.flooded_at.get_or_insert(filled);
        } else if self.version == Version::Http1 {
            self.spent = Some(Spent {
                why: LONG_HEAD,
                known_at: Some(0),
            });
        }
    }
}

/// Why a connection takes no other request behind a head that fits in no buffer.
const LONG_HEAD: &str = "a head came on it that fits in no buffer";

/// A connection that can take no other request.
#[derive(Clone, Copy, Debug)]
struct Spent {
    why: &'static str,
    /// How much the worker had written once it had to know.
    known_at: Option<usize>,
}

/// A connection to a backend that left the configuration since. Only the requests that the
/// worker held then may still go there.
struct Retired {
    held: Rc<BTreeSet<usize>>,
    /// How much it had written there.
    written: usize,
    /// How many bytes its sessions had read of each connection.
    read: Rc<BTreeMap<ConnectionId, usize>>,
}

/// The peers of the worker, and what each request became.
struct World {
    network: SimNetwork,
    random: SimRandomProvider,
    config: HttpListenerConfig,
    /// Whether some of them speak HTTP/2.
    http2: bool,
    /// What each cluster speaks.
    versions: [Version; 2],
    /// How many streams a backend of each cluster takes at once, over HTTP/2.
    streams: [u32; 2],
    /// How much the worker can have on its way to a client.
    to_clients: usize,
    /// The largest body.
    largest: usize,
    /// How likely a peer is to receive nothing until everybody cooperates.
    slowness: f64,
    /// Whether the clients take large answers little by little: the backends then wait for
    /// room in the buffers of the worker, and the worker for room in its sockets.
    congested: bool,
    /// How many clients there are at once, at most. More happens to each when they are few.
    crowd: usize,
    /// How often a client connects without a word.
    shyness: f64,
    twists: BTreeSet<Twist>,
    exchanges: Vec<Exchange>,
    clients: Vec<Client>,
    links: BTreeMap<ConnectionId, Link>,
    /// The connections as the last turn of the worker found them.
    before: Rc<BTreeMap<ConnectionId, ConnectionView>>,
    /// How many connections each backend had that were not at rest when that turn began.
    in_use: BTreeMap<SocketAddr, usize>,
    /// Whether that turn is not over, and the peers move in the middle of it.
    interrupts: bool,
    /// How long the connections that nobody answered have waited.
    dialing: BTreeMap<ConnectionId, Duration>,
    /// The backends that refused a connection, and how long ago.
    refusals: BTreeMap<SocketAddr, Duration>,
    limits: Limits,
    /// The backends that refuse the next connection.
    down: BTreeSet<SocketAddr>,
    /// The backends that the worker has no route to.
    lost: BTreeSet<SocketAddr>,
    /// The backends that are out of the configuration.
    removed: BTreeSet<SocketAddr>,
    /// How many connections each backend may have, for those that have a limit.
    caps: BTreeMap<SocketAddr, usize>,
    retired: BTreeMap<ConnectionId, Retired>,
    /// The clients that held buffers when the last turn of the worker ended, and that had
    /// said nothing, or wait for another request of theirs when it stops.
    silent_holders: BTreeSet<ConnectionId>,
    /// The worker stops, and some of them held theirs all through its last turn.
    hoarding: bool,
    /// How long ago the worker was told to stop.
    stopping: Option<Duration>,
    /// When somebody lacked a buffer, or a place, first since then. Nobody has time for another request
    /// any more.
    lacked: Option<Duration>,
    /// Whether it had a turn since, and so knows.
    heard_of_the_stop: bool,
    /// What the peers may do.
    swarm: SwarmConfig<Action, 42>,
    /// How likely one of them is to move at each call that the worker makes to the network.
    haste: f64,
    /// What they do then.
    moves: &'static [Action],
    /// Nobody moves while the worker works.
    calm: bool,
    log: Vec<String>,
    logged: bool,
    verbose: bool,
}

/// Write down what happens, when someone will read it.
macro_rules! log {
    ($world:expr, $($line:tt)*) => {
        if $world.verbose {
            eprintln!($($line)*);
        }
        if $world.logged {
            $world.log.push(format!($($line)*));
        }
    };
}

/// Everything that `bytes` say to `peer`, whose requests are `streams`.
fn hear(
    exchanges: &[Exchange],
    streams: &BTreeMap<u32, usize>,
    peer: &mut dyn Endpoint,
    bytes: &[u8],
) -> Result<Vec<Event>, Malformed> {
    let bodiless = |stream: u32, head: &Head| {
        // A 408 answers a request that did not arrive: Sōzu could not know that it would
        // be a HEAD.
        let exchange = streams.get(&stream).filter(|_| head.status() != 408);
        exchange.is_some_and(|id| exchanges[*id].is_bodiless(head.status()))
    };
    let mut events = Vec::new();
    peer.receive(bytes);
    while let Some(event) = peer.next(&bodiless)? {
        events.push(event);
    }
    Ok(events)
}

/// The choices of the peers.
impl World {
    /// A number of bytes, small more often than not.
    fn piece(&self) -> usize {
        match self.random.random_range(0..6) {
            0 => 1,
            1 => self.random.random_range(1..20),
            2 => self.random.random_range(1..500),
            3 => self.random.random_range(1..20_000),
            _ => usize::MAX,
        }
    }

    /// How much a new connection takes at once. Whatever it leaves keeps the socket of the
    /// worker full.
    fn gulp(&self) -> usize {
        let gulps = [usize::MAX, usize::MAX, 100, 3000];
        match self.random.random_bool(self.slowness) {
            true => 0,
            false => self.pick(&gulps).expect("one of them"),
        }
    }

    fn pick<T: Copy>(&self, choices: &[T]) -> Option<T> {
        (!choices.is_empty()).then(|| choices[self.random.random_range(0..choices.len())])
    }

    fn size(&self, large: bool) -> usize {
        let size = match self.random.random_range(0..6) {
            0 => 0,
            1 => 1,
            _ if large => self.random.random_range(1..self.largest),
            _ => self.random.random_range(1..300),
        };
        // Around the sizes of the buffers and of the frames.
        let edge = self.pick(&[4096, 16_384, 16_393]).expect("a size");
        match large && edge < self.largest && self.random.random_bool(0.3) {
            true => edge - 5 + self.random.random_range(0..10),
            false => size,
        }
    }

    /// One side of a connection. `streams` is how many the other one can open at once.
    fn endpoint(&self, kind: Kind, version: Version, streams: u32) -> Box<dyn Endpoint> {
        if version == Version::Http1 {
            return Box::new(Http1::new(kind));
        }
        let settings = Settings {
            header_table_size: self.pick(&[0, 100, 4096]).expect("a size"),
            max_concurrent_streams: streams,
            initial_window: self.pick(&[0, 1, 100, 65_535, 1 << 20]).expect("a size"),
            max_frame_size: self.pick(&[16_384, 100_000]).expect("a size"),
        };
        let style = Style {
            piece: self.pick(&[20, 500, 16_384]).expect("a size"),
            ends_alone: self.random.random_bool(0.3),
            starts_alone: self.random.random_bool(0.2),
            pauses: self.random.random_bool(0.2),
            padding: self
                .pick(&[None, None, None, Some(0), Some(3), Some(255)])
                .expect("one"),
        };
        Box::new(Http2::new(kind, settings, style))
    }

    fn plan(&mut self, client: usize, cluster: usize) -> Exchange {
        let twists = self.twists.clone();
        let has = |twist| twists.contains(&twist);
        // Several may come together, as long as none keeps the next requests from their
        // backends.
        let stays = |twist: &Twist| {
            let ends = [
                Twist::UnknownHost,
                Twist::Broken,
                Twist::Deadly,
                Twist::LastOfClient,
            ];
            !ends.contains(twist) && self.random.random_bool(0.5)
        };
        self.twists.retain(stays);
        let large = has(Twist::Large);

        let sends = has(Twist::Expect) || self.random.random_bool(0.4);
        let methods: &[&'static str] = match sends {
            true => &["POST", "PUT"],
            false => &["GET", "GET", "GET", "DELETE", "OPTIONS"],
        };
        let mut method = self.pick(methods).expect("a method");
        let framing = |world: &World| match world.random.random_bool(0.5) {
            true => Framing::Length,
            false => Framing::Chunked(world.random.random_range(1..5000)),
        };
        let trailer = |world: &World, version, framing| {
            let place = version == Version::Http2 || matches!(framing, Framing::Chunked(_));
            let trailer = world.pick(&[0, 100, 2000]).filter(|_| place);
            trailer.filter(|_| has(Twist::Trailers))
        };
        let mut body = Body {
            framing: Framing::Bare,
            size: 0,
            trailer: None,
        };
        if sends {
            body.framing = framing(self);
            body.size = self.size(large).max(usize::from(has(Twist::Expect)));
            body.trailer = trailer(self, self.clients[client].version, body.framing);
        }

        let mut status = self.pick(&[200, 200, 201, 404, 500, 503]).expect("one");
        let mut answer_body = Body {
            framing: framing(self),
            size: self.size(large || (self.congested && self.random.random_bool(0.7))),
            trailer: None,
        };
        if has(Twist::Bodiless) {
            match self.random.random_range(0..3) {
                0 if !sends => method = "HEAD",
                1 => status = 304,
                _ => {
                    status = 204;
                    answer_body.framing = Framing::Bare;
                }
            }
        } else if has(Twist::UntilClose) {
            answer_body.framing = Framing::Close;
        }
        // HTTP/1.1 has no place for one behind an answer without a body.
        let version = self.versions[cluster];
        let bodiless = method == "HEAD" || status == 204 || status == 304;
        if !bodiless || version == Version::Http2 {
            answer_body.trailer = trailer(self, version, answer_body.framing);
        }
        let until_close = answer_body.framing == Framing::Close;
        let mut interim = Vec::new();
        if has(Twist::Expect) && self.random.random_bool(0.7) {
            interim.push(100);
        }
        if has(Twist::Interim) {
            interim.extend(self.pick(&[100, 102, 103]));
            interim.extend(self.pick(&[102, 103]));
        }
        let cuts = [
            Cut::Connection(Ending::Fin),
            Cut::Connection(Ending::Reset),
            Cut::Stream(INTERNAL_ERROR),
            Cut::Stream(CANCEL),
            Cut::Stream(REFUSED_STREAM),
        ];
        let cuts = match version {
            Version::Http1 => &cuts[..2],
            Version::Http2 => &cuts[..],
        };
        let cut = self.pick(cuts).filter(|_| has(Twist::Cut));
        // Before its first byte, just before its last one, or anywhere.
        let share = self.pick(&[0, 999, self.random.random_range(0..1000)]);
        let cut = share.zip(cut);
        let last = has(Twist::LastOfBackend) || (cut.is_some() && self.random.random_bool(0.3));

        // As long as a buffer, one byte more, or anything around that and above.
        let edge = self.limits.buffer_size;
        let sizes = [
            edge,
            edge + 1,
            edge - self.random.random_range(0..300),
            edge + self.random.random_range(0..300),
            edge * self.random.random_range(1..4),
        ];
        let places = [Place::Request, Place::Answer, Place::Interim];
        let places = &places[..places.len() - usize::from(interim.is_empty())];
        let long = self.pick(places).zip(self.pick(&sizes));

        // The worker may have closed the connection of a silent client already.
        let asking = &self.clients[client];
        let silent = asking.silent || is_lapsed(asking.unsettled);
        let silent = silent.then_some(Excuse::Silence);
        // The worker may stop, and not look at this one.
        let stopping = self
            .stopping
            .filter(|_| match self.learns_its_last(client) {
                true => self.is_out_of_time(client),
                false => self.first_request(client).is_some() || !self.is_awaited(client),
            });
        // It has to, if this is the next one of a client between two requests.
        let stopping = stopping.filter(|_| !self.may_ask(client));
        let stopping = stopping.map(|_| Excuse::Stopping);
        let refused = self.is_unavailable(cluster).then_some(Excuse::NoBackend);
        let poor = (self.limits.buffers < ENOUGH_BUFFERS).then_some(Excuse::NoBuffer);
        let broken = has(Twist::Broken).then_some(Excuse::Broken);
        // The worker may not know yet that a backend spoke out of turn, that it leaves, that
        // it reset the connection, or that it acknowledges nothing.
        let links = self.links.iter().filter(|(id, link)| {
            let spoiled = link.spoiled.is_some_and(|(at, _)| link.sent >= at);
            let unknown = link.spent.is_some_and(|spent| spent.known_at.is_none());
            let read = self.network.connection(**id).read;
            let holder = link.holder(&self.clients, read);
            holder.is_none_or(|it| it == client)
                && link.cluster == cluster
                && ((spoiled || link.reset) && unknown || !link.dead && is_lapsed(link.unsettled))
        });
        let misled = links.map(|(_, link)| match link.version {
            Version::Http1 if !link.reset => Excuse::Babble,
            _ => Excuse::BackendFailed,
        });
        // The request leaves on any one of them.
        let misled: BTreeSet<Excuse> = misled.collect();
        Exchange {
            client,
            method,
            cluster: (!has(Twist::UnknownHost)).then_some(cluster),
            body,
            expects: has(Twist::Expect),
            last: has(Twist::LastOfClient),
            broken: has(Twist::Broken),
            long: long.filter(|_| has(Twist::LongHead)),
            filler: 0,
            over: false,
            private: has(Twist::Private),
            deadly: match has(Twist::Deadly) {
                true => self.random.random_range(1..3),
                false => 0,
            },
            answer: Answer {
                hint: self
                    .pick(&[1, 1, 3000])
                    .filter(|_| !interim.is_empty())
                    .unwrap_or(0),
                interim,
                status,
                body: answer_body,
                early: has(Twist::Early),
                last: last || until_close,
                cut,
                surplus: has(Twist::Surplus) && !until_close && cut.is_none(),
            },
            head: 0..0,
            attempts: Vec::new(),
            misses: 0,
            unreachable: BTreeSet::new(),
            got: Got::default(),
            excuses: [silent, stopping, refused, poor, broken]
                .into_iter()
                .flatten()
                .chain(misled)
                .collect(),
            in_hand: false,
            // Until the worker has read its head, it gives its client no more time.
            quiet: {
                let its = self.exchanges.iter().filter(|it| it.client == client);
                let quiet = its.map(|exchange| exchange.quiet);
                quiet.chain([asking.age]).min().expect("one at least")
            },
            still: Duration::ZERO,
            shut: None,
            asked: Duration::ZERO,
            answered: Duration::ZERO,
            silent_holders: BTreeSet::new(),
            is_last: self.may_ask(client),
            begun_before_stop: false,
            read_before_stop: false,
            refused: false,
            unended: false,
            crowded: false,
            behind: BTreeSet::new(),
        }
    }
}

/// The clients.
impl World {
    fn connects(&mut self, id: ConnectionId, version: Version) {
        let shy = self.random.random_bool(self.shyness);
        // What nobody says is in no version.
        let version = if shy { Version::Http1 } else { version };
        let manner = if shy { ", and says nothing" } else { "" };
        log!(
            self,
            "client {} connects, {version:?}{manner}",
            self.clients.len()
        );
        self.network.set_send_buffer(id, self.to_clients);
        let mut peer = self.endpoint(Kind::Response, version, 100);
        let wide = self.random.random_bool(0.5);
        if wide {
            peer.open_window(0, WIDE);
        }
        self.clients.push(Client {
            id,
            version,
            peer,
            streams: BTreeMap::new(),
            next: if version == Version::Http2 { 1 } else { 0 },
            held: BTreeMap::new(),
            overtaken: BTreeMap::new(),
            dropped: BTreeMap::new(),
            work: Work::default(),
            sent: 0,
            gulp: match self.congested {
                true => self.pick(&[0, 100, 3000, 20_000]).expect("one of them"),
                false => self.gulp(),
            },
            shy,
            wide,
            closing: false,
            told: None,
            broken: None,
            mute: false,
            left: false,
            owed: Vec::new(),
            ended: false,
            opening: true,
            spared: Duration::ZERO,
            dismissed: false,
            lingered: Duration::ZERO,
            late: (Duration::ZERO, None),
            age: Duration::ZERO,
            silent: false,
            unsettled: Duration::ZERO,
            served: false,
            evicted: false,
            outside: Duration::ZERO,
            parting: None,
        });
    }

    /// How long a worker that stops waits for the next request of an HTTP/1.1 client that had
    /// one. The first one has a rule of its own ([`Self::is_awaited`]).
    fn drain(&self) -> Duration {
        let own = self.config.drain_timeout_seconds;
        let own = own.map_or(IDLE_GRACE, |own| Duration::from_secs(own.into()));
        self.lacked.map_or(own, |lacked| own.min(lacked))
    }

    /// Whether the worker stops, and still waits for these requests. Its clock is a little
    /// ahead: each turn takes some time.
    fn gives_time(&self) -> bool {
        self.stopping
            .is_some_and(|since| since + TICK < self.drain())
    }

    /// Whether the time of this client is the one of [`Self::drain`], over or not: it speaks
    /// HTTP/1.1, has a session, and had a request.
    fn drains(&self, number: usize) -> bool {
        let client = &self.clients[number];
        let view = self.network.connection(client.id);
        let inside = view.held && !view.is_outside();
        let is_http1 = client.version == Version::Http1;
        is_http1 && inside && !self.drain().is_zero() && self.has_asked(number)
    }

    /// Whether a worker that stops still waits for the next request of this client.
    fn may_ask(&self, number: usize) -> bool {
        self.gives_time() && self.drains(number)
    }

    /// Whether the worker waits for the next request of this client, or for the rest of its
    /// head. It answers one at a time over HTTP/1.1, and has nothing more to say about the last.
    fn is_idle(&self, number: usize) -> bool {
        let view = self.network.connection(self.clients[number].id);
        is_open(&view) && self.asks_nothing(number)
    }

    /// The same, although the worker may just have let go of the client.
    fn asks_nothing(&self, number: usize) -> bool {
        let client = &self.clients[number];
        let view = self.network.connection(client.id);
        let mut asked = client.awaits();
        !self.speaks_http2(client)
            && self.has_asked(number)
            && !asked.any(|(_, id)| self.exchanges[id].head.end <= view.read)
            && !client.closing
            && client.owed.is_empty()
            && client.overtaken.is_empty()
            && view.unsent == 0
            && !self.awaits_an_end(number)
    }

    /// Whether this client over HTTP/1.1 had a request, and the worker has read none since
    /// that it owes an answer to. The end of the last answer may still be on its way.
    fn has_had_all(&self, number: usize) -> bool {
        let client = &self.clients[number];
        let view = self.network.connection(client.id);
        let is_owed = |(_, id): (u32, usize)| {
            let is_on_its_way = view.unsent > 0 && self.is_written(id);
            self.exchanges[id].head.end <= view.read && !is_on_its_way
        };
        client.version == Version::Http1 && self.has_asked(number) && !client.awaits().any(is_owed)
    }

    /// Whether the worker knows that a client speaks HTTP/2. It reads nothing before.
    fn speaks_http2(&self, client: &Client) -> bool {
        client.version == Version::Http2 && self.network.connection(client.id).read > 0
    }

    /// The clients that still hold their connection.
    fn present_clients(&self) -> Vec<usize> {
        let clients = self.clients.iter().enumerate();
        let present = clients.filter(|(_, client)| !client.left && !client.ended);
        present.map(|(number, _)| number).collect()
    }

    /// The clients that can ask for something, behind what they asked before.
    fn asking_clients(&self) -> Vec<usize> {
        let mut clients = self.present_clients();
        clients.retain(|client| {
            let client = &self.clients[*client];
            let room = match client.version {
                Version::Http1 => client.held.is_empty(),
                Version::Http2 => client.streams.len() < 12,
            };
            room && !client.closing && !client.shy
        });
        clients
    }

    fn ask(&mut self, client: usize, cluster: usize) {
        let id = self.exchanges.len();
        let mut exchange = self.plan(client, cluster);
        log!(self, "client {client} asks {id}: {exchange:?}");

        let asking = &mut self.clients[client];
        let stream = asking.next;
        let (mut fields, body) = exchange.body.encode(id, false, asking.version);
        let host_cluster = exchange.cluster;
        let host = host_cluster.map_or("nowhere.test", |cluster| CLUSTERS[cluster].0);
        fields.push(("host", host.to_owned()));
        fields.push(("x-exchange", id.to_string()));
        fields.push((HIDDEN, "client".to_owned()));
        if exchange.expects {
            fields.push(("expect", "100-continue".to_owned()));
        }
        if exchange.broken {
            fields.push(("a name", "holds no space".to_owned()));
        }
        if exchange.private {
            fields.push(("authorization", "Negotiate YIIK".to_owned()));
        }
        if exchange.last && asking.version == Version::Http1 {
            fields.push(("connection", "close".to_owned()));
        }
        let start = [exchange.method, &format!("/{id}"), "HTTP/1.1"];
        let (filler, room) = exchange.stretch(Place::Request, asking.version, start, &mut fields);
        exchange.filler = filler;
        exchange.over = room > self.limits.buffer_size;
        if exchange.over {
            exchange.excuses.insert(Excuse::LongRequest);
        }
        let bare = exchange.body.framing == Framing::Bare;
        exchange.head.start = asking.peer.written();
        exchange.head.end = asking.peer.head(stream, start, &fields, bare);
        if asking.wide {
            asking.peer.open_window(stream, WIDE);
        }
        // A frame of its own ends it, so a body comes, empty as it is. Nothing says that a
        // server reads the one of a GET.
        let ends_alone = asking.peer.end_of(stream) != Some(exchange.head.end);
        exchange.private |=
            bare && ends_alone && matches!(exchange.method, "GET" | "DELETE" | "HEAD");
        if exchange.expects {
            asking.held.insert(stream, body);
        } else if !bare {
            let trailers = exchange.body.trailers(id, false);
            asking.peer.body(stream, &body, Some(&trailers));
        }
        if exchange.last && asking.version == Version::Http2 {
            asking.peer.go_away(0, NO_ERROR);
        }
        asking.next += if asking.version == Version::Http2 {
            2
        } else {
            1
        };
        asking.streams.insert(stream, id);
        asking.closing |= exchange.last;
        self.exchanges.push(exchange);
        if let Some(cluster) = host_cluster {
            self.crowds(cluster);
        }
    }

    /// Every client has the same address. One that never reached the cluster may not, when
    /// enough others are there.
    fn crowds(&mut self, cluster: usize) {
        let there = |exchange: &&Exchange| exchange.cluster == Some(cluster);
        let asking = self.exchanges.iter().filter(there);
        let asking = self.served(asking.map(|exchange| exchange.client).collect());
        let limit = self.limits.connections_per_ip;
        if limit == 0 || asking.len() as u64 <= limit {
            return;
        }
        let known = self.clients_of(cluster);
        for exchange in self.exchanges.iter_mut() {
            let waits = exchange.cluster == Some(cluster) && !exchange.got.whole;
            if waits && !known.contains(&exchange.client) {
                exchange.excuses.insert(Excuse::Crowd);
            }
        }
    }

    /// The clients that count for the limit of their address at the cluster: their requests
    /// reached it, and the worker still serves them. One that a worker that stops leaves
    /// between two requests gives its place back, and its next request takes one again.
    fn clients_of(&self, cluster: usize) -> BTreeSet<usize> {
        let exchanges = self.exchanges.iter().enumerate();
        let reached = exchanges.filter(|(id, exchange)| {
            let is_over = exchange.got.whole || self.is_written(*id);
            let gave_back = is_over && self.stopping.is_some() && self.drains(exchange.client);
            exchange.cluster == Some(cluster) && !exchange.attempts.is_empty() && !gave_back
        });
        self.served(reached.map(|(_, exchange)| exchange.client).collect())
    }

    /// Whether the worker took a client in, and did not close its connection since. Before
    /// that the client waits in the queue of the listener, and no deadline runs.
    fn is_served(&self, client: ConnectionId) -> bool {
        let view = self.network.connection(client);
        view.held && !view.is_outside()
    }

    /// Those of these clients that the worker still serves, or will once it lets them in.
    fn served(&self, mut clients: BTreeSet<usize>) -> BTreeSet<usize> {
        clients.retain(|client| self.network.connection(self.clients[*client].id).held);
        clients
    }

    /// The first request of a client.
    fn first_request(&self, number: usize) -> Option<&Exchange> {
        let mut exchanges = self.exchanges.iter();
        exchanges.find(|exchange| exchange.client == number)
    }

    /// Whether the worker knows of a first request of a client. Over HTTP/1.1, it has read the
    /// whole head. Over HTTP/2, a stream opens with its first frame.
    fn has_asked(&self, number: usize) -> bool {
        let client = &self.clients[number];
        let read = self.network.connection(client.id).read;
        let first = self.first_request(number);
        first.is_some_and(|first| match client.version {
            Version::Http1 => first.head.end <= read,
            Version::Http2 => first.head.start + FRAME_HEADER <= read,
        })
    }

    /// The rule: whether a worker that stops has to wait for the first request of a client. It
    /// has the connection, and no other worker can serve this client. A client that says
    /// nothing costs no other one the buffers that its request waits for.
    fn is_awaited(&self, number: usize) -> bool {
        let client = &self.clients[number];
        let view = self.network.connection(client.id);
        let over = |time: Duration, most| time + DRIFT >= most;
        // The worker may look at the first bytes of a client without taking them.
        let quiet = match view.read + view.unread {
            0 => over(client.age, FIRST_WORD) || self.limits.buffers < ENOUGH_BUFFERS,
            _ => over(client.work.quiet, PATIENCE),
        };
        let stopping = self.stopping.expect("it was told to stop");
        let held = view.held && !view.queued;
        held && !quiet && !over(stopping, PATIENCE) && !self.has_asked(number)
    }

    /// Whether a worker that stops waits for somebody to ask something.
    fn awaits_somebody(&self) -> bool {
        (0..self.clients.len()).any(|number| self.is_awaited(number))
    }

    /// Whether a client learns which of its requests a worker that stops looked at, as long as
    /// the worker is there. That is so over HTTP/2. Over HTTP/1.1, it gets one answer at most.
    fn learns_its_last(&self, number: usize) -> bool {
        let client = &self.clients[number];
        let waits = || client.version == Version::Http2 && self.is_awaited(number);
        self.speaks_http2(client) || waits()
    }

    /// Whether a worker that stops may close the connection of an HTTP/2 client that it told.
    fn is_out_of_time(&self, number: usize) -> bool {
        let told = self.stopping.map(|it| it - self.clients[number].spared);
        told.is_some_and(|told| told + TICK >= GRACE)
    }

    /// The requests without a whole answer whose head the worker read. An HTTP/1.1 client
    /// may have sent some behind the one that the worker is busy with.
    fn read_heads(&self) -> BTreeSet<usize> {
        let read = self.exchanges.iter().enumerate().filter(|(_, exchange)| {
            let client = self.clients[exchange.client].id;
            !exchange.got.whole && exchange.head.end <= self.network.connection(client).read
        });
        read.map(|(id, _)| id).collect()
    }

    fn client_sends(&mut self, client: usize, max: usize) -> bool {
        let sender = &mut self.clients[client];
        if sender.mute || sender.ended {
            return false;
        }
        let bytes = sender.peer.out().make_contiguous();
        let sent = self.network.send(sender.id, &bytes[..bytes.len().min(max)]);
        sender.peer.out().drain(..sent);
        sender.sent += sent;
        if sent > 0 {
            log!(self, "client {client} sends {sent}");
        }
        sent > 0
    }

    /// A client that waits for a `100 Continue` sends the body all the same.
    fn release_body(&mut self, client: usize, stream: u32) {
        let client = &mut self.clients[client];
        if let Some(body) = client.held.remove(&stream) {
            let id = client.streams[&stream];
            let trailers = self.exchanges[id].body.trailers(id, false);
            client.peer.body(stream, &body, Some(&trailers));
        }
    }

    fn client_receives(&mut self, number: usize, max: usize) -> bool {
        self.notice_failed_dials();
        // The turn that let go of it may still go on, and the client may learn of it here:
        // note how things stood before what it receives makes room.
        self.notice_parting(number);
        // A request that reached a backend after its last words explains what comes.
        for id in self.live_links() {
            if self.links[&id].mute {
                self.backend_receives(id, usize::MAX);
            }
        }
        let client = &mut self.clients[number];
        let bytes = self.network.receive(client.id, max);
        let ending = self.network.connection(client.id).ending;
        if client.ended || (bytes.is_empty() && ending.is_none()) {
            return false;
        }
        log!(
            self,
            "client {number} receives {}, ending {ending:?}",
            bytes.len()
        );
        let events = hear(&self.exchanges, &client.streams, &mut *client.peer, &bytes);
        let events = events.unwrap_or_else(|error| panic!("client {number} received {error}"));
        self.notice_shut_windows(number);
        for event in events {
            self.client_hears(number, event);
        }
        let silence = self.shortest_timeout();
        let client = &mut self.clients[number];
        let connection = self.network.connection(client.id);
        let received = connection.written - connection.unsent;
        let fresh = client.work.turns.back().is_none_or(|it| it.age < silence)
            && client.idle(number, &self.exchanges) < silence;
        client.work.reaches(received);
        // Whatever came of its silence has arrived too, unless the silence is younger, or some
        // of it had no room and waits for the next turn.
        let all = connection.unsent == 0 && !client.work.choked;
        if fresh && all && ending.is_none() {
            client.forget_silence();
        }
        if let Some(ending) = ending {
            self.client_loses_connection(number, ending);
        }
        true
    }

    /// Note how things stand between the worker and a client that it let go of, and whether
    /// it was sending the client away when it read that the client broke the rules.
    fn notice_parting(&mut self, number: usize) {
        let client = &mut self.clients[number];
        let after = self.network.connection(client.id);
        let Some(before) = self.before.get(&client.id) else {
            return;
        };
        if let Some(broken) = &mut client.broken
            && before.send_ended
        {
            broken.too_late |= (before.read + 1..=after.read).contains(&broken.at);
        }
        if client.parting.is_some() || !before.held || after.held {
            return;
        }
        log!(
            self,
            "client {number} is let go, {:?} after the stop: {before:?}, then {after:?}",
            self.stopping
        );
        let patience = Duration::from_secs(self.config.request_timeout.into());
        let goes_idle = self.goes_idle(number);
        let parting = Parting {
            // The client may have made room in the turn that let it go, after the last
            // write and before the close: the worker never heard of it.
            choked: before.waits_for_room || after.waits_for_room || after.left_without_room,
            deaf: self.clients[number].work.age() + TICK >= patience,
            stopping: self.stopping.is_some(),
            early: goes_idle && self.gives_time(),
            late: goes_idle && !self.gives_time() && !self.drain().is_zero(),
            hoarding: self.hoarding,
        };
        self.clients[number].parting = Some(parting);
    }

    /// Whether the worker, which stops, let go of this client in its last turn, and the client
    /// had nothing under way.
    fn goes_idle(&self, number: usize) -> bool {
        let id = self.clients[number].id;
        let after = self.network.connection(id);
        let was_open = self.before.get(&id).is_some_and(is_open);
        let is_let_go = was_open && !after.held && !after.peer_ended;
        self.stopping.is_some() && is_let_go && self.asks_nothing(number)
    }

    /// What reaches a client that went away resets the connection.
    fn nobody_receives(&self, client: usize) -> bool {
        let id = self.clients[client].id;
        let reached = self.network.connection(id).unsent > 0;
        if reached {
            self.network.reset(id);
        }
        reached
    }

    fn client_hears(&mut self, number: usize, event: Event) {
        let client = &mut self.clients[number];
        match event {
            Event::Part(stream, part) => match (client.streams.get(&stream).copied(), part) {
                (Some(id), part) => self.response_part(number, stream, id, part),
                (None, Part::Head(head)) => {
                    let timeout = head.status() == 408 && client.silent;
                    assert!(
                        timeout,
                        "client {number} asked for nothing and gets {head:?}"
                    );
                    client.closing = true;
                }
                (None, _) => {}
            },
            Event::Reset(stream, code) => {
                log!(self, "client {number} sees the reset of {stream}, {code}");
                let Some(id) = client.streams.remove(&stream) else {
                    // The worker may give up on the rest of a request that has its answer,
                    // but not with an error: the client may throw the answer away (RFC 9113
                    // §8.1).
                    let answered = client.overtaken.remove(&stream);
                    let broken = |id: usize| self.exchanges[id].excuses.contains(&Excuse::Broken);
                    let allowed = match code {
                        NO_ERROR => answered.is_some(),
                        PROTOCOL_ERROR => answered.is_some_and(broken),
                        _ => false,
                    };
                    assert!(allowed, "{stream} was whole, {code}");
                    return;
                };
                client.held.remove(&stream);
                let exchange = &self.exchanges[id];
                // A worker that stops takes no new request, and a backend that leaves does
                // not look at the last ones.
                let stopping = self.stopping.is_some() && exchange.attempts.is_empty();
                let refused = stopping || exchange.excuses.contains(&Excuse::BackendFailed);
                let shut = exchange.shut.map_or(Duration::ZERO, |(shut, _)| shut);
                let starved = code == CANCEL && shut > self.stream_timeout();
                assert!(
                    (refused && code == REFUSED_STREAM) || starved || self.may_be_lost(id),
                    "client {number} sees the reset of {id}, {code}: {exchange:?}"
                );
                // It told a client whose streams it refuses for that, and not one whose
                // stream finds no buffer. A request that is malformed, or longer than a
                // buffer, is refused for what it is.
                let untold = self.stopping.is_some() && self.clients[number].told.is_none();
                let excused = |excuse| exchange.excuses.contains(&excuse);
                let is_at_fault = code == PROTOCOL_ERROR
                    && (excused(Excuse::Broken) || excused(Excuse::LongRequest));
                let hoarded = untold && !is_at_fault && !exchange.silent_holders.is_empty();
                assert!(
                    !hoarded || exchange.excuses.contains(&Excuse::BackendFailed),
                    "client {number} is refused {id}, and others keep their buffers: {exchange:?}"
                );
                assert_sometimes!(code == REFUSED_STREAM, "a client may ask again elsewhere");
                self.check_beginning(number, stream, id);
                let cut = exchange.got.head == Some(0);
                assert_sometimes!(cut, "a client learns that its answer is cut");
                let failed = exchange.excuses.contains(&Excuse::BackendFailed);
                if code == REFUSED_STREAM && exchange.attempts.is_empty() && !failed {
                    self.note_refusal(number, id);
                }
            }
            Event::GoAway(last, code) => {
                log!(
                    self,
                    "client {number} is told to go, {last} was the last, {code}"
                );
                let timeout = code == SETTINGS_TIMEOUT && is_lapsed(client.unsettled);
                let broken = code == PROTOCOL_ERROR && client.broken.is_some();
                assert!(
                    timeout || broken || code == NO_ERROR,
                    "client {number} did nothing wrong"
                );
                client.closing = true;
                client.told = Some(last);
                for (stream, id) in client.streams.split_off(&(last.saturating_add(1))) {
                    let exchange = &self.exchanges[id];
                    assert!(
                        exchange.attempts.is_empty(),
                        "{id} was not looked at, and yet {exchange:?}"
                    );
                    let awaited = code == NO_ERROR
                        && stream == 1
                        && self.stopping.is_some()
                        && !client.dismissed;
                    assert!(
                        !awaited || !exchange.excuses.is_empty(),
                        "a worker that stops waits for the first request, {id}"
                    );
                }
            }
        }
    }

    /// The windows of a client are shut on answers that began to come, since the words
    /// that it receives now at the latest.
    ///
    /// The worker counts from when it encodes the answer, which may then leave a few bytes at
    /// a time: from when the socket ran out of room, but not before it had something to
    /// answer. What the client opens meanwhile is no later start: the worker looks at the
    /// window when it writes, and a few bytes do not start its clock again. The model does not
    /// know when in all that time it encoded this answer. It misses a worker that gives up too
    /// early on one that had to wait for the others.
    fn notice_shut_windows(&mut self, number: usize) {
        let client = &self.clients[number];
        let Some(words) = client.work.turns.front() else {
            return;
        };
        let (age, cramped, read) = (words.age, words.cramped, words.read);
        for (stream, id) in &client.streams {
            let exchange = &mut self.exchanges[*id];
            if client.window(*stream, read) == 0 && exchange.got.head.is_some() {
                let known = match exchange.got.head {
                    Some(0) => exchange.answered,
                    _ => exchange.asked,
                };
                let since = cramped.max(age).min(known);
                let (shut, _) = exchange.shut.get_or_insert((since, 0));
                *shut = age.min(known).max(*shut);
            }
        }
    }

    /// The worker read that a client opened its windows, and left them open: all that it
    /// wrote since has arrived.
    fn notice_open_windows(&mut self) {
        for client in &self.clients {
            let view = self.network.connection(client.id);
            if view.unsent > 0 {
                continue;
            }
            for (stream, id) in &client.streams {
                if client.window(*stream, view.read) > 0 {
                    self.exchanges[*id].shut = None;
                }
            }
        }
    }

    /// The worker refused a request at once: that gave its client no more time.
    fn note_refusal(&mut self, number: usize, id: usize) {
        let silence = self.shortest_timeout();
        let client = &mut self.clients[number];
        let read = self.network.connection(client.id).read;
        self.exchanges[id].refused = true;
        let mut quiet = client.age;
        for exchange in self.exchanges.iter_mut().filter(|it| it.client == number) {
            // Nor did those behind it that the worker has not read.
            if exchange.refused || exchange.head.end > read {
                exchange.quiet = quiet;
            }
            quiet = quiet.min(exchange.quiet);
        }
        client.silent |= client.idle(number, &self.exchanges) >= silence;
    }

    /// Whether the worker read a buffer of a head that fits in none, on a connection where
    /// it was misled.
    fn is_flooded(&self, link: ConnectionId) -> bool {
        let read = self.network.connection(link).read;
        self.links[&link].flooded_at.is_some_and(|at| read >= at)
    }

    /// A client received a piece of the response to one of its requests.
    fn response_part(&mut self, client: usize, stream: u32, id: usize, part: Part) {
        let answered = self.is_answered(id);
        let cluster = self.exchanges[id].cluster;
        // The head that answers another request may give this one its 507.
        let mut links = self.links.iter();
        let flood = links.find(|(link_id, link)| {
            let there = link.client == Some(client) && Some(link.cluster) == cluster;
            there && !link.flood_told && self.is_flooded(**link_id)
        });
        let flood = flood.map(|(link_id, _)| *link_id);
        let exchange = &mut self.exchanges[id];
        let streams = cluster.is_some_and(|it| self.versions[it] == Version::Http2);
        exchange.quiet = self.clients[client].work.age();
        exchange.still = exchange.quiet;
        match part {
            Part::Head(head) if head.status() < 200 => {
                log!(self, "  {id}: interim {}", head.status());
                assert!(exchange.got.head.is_none(), "{id} already has a response");
                let from = head.field("x-exchange");
                if from.is_some_and(|from| *from != id.to_string()) {
                    let babble = exchange.excuses.contains(&Excuse::Babble);
                    assert!(babble, "{id} gets what another request does: {head:?}");
                    return;
                }
                let coming = &exchange.answer.interim[exchange.got.interim..];
                // A 100 comes back without its fields once another interim head has taken
                // its place (`requeue_continue`).
                let replaced = coming.split_last().is_some_and(|(_, it)| it.contains(&100));
                let bare = streams && replaced && head.status() == 100;
                if let Some(cluster) = cluster.filter(|_| from.is_some()) {
                    check_edits(cluster, &head, true);
                }
                assert!(from.is_some() || bare, "{id}: {head:?}");
                let hint = head.field(HINT).map_or(0, str::len);
                assert!(hint == exchange.answer.hint || bare, "{id}: {head:?}");
                if !bare {
                    exchange.check_filler(id, Place::Interim, &head);
                }
                let mut coming = coming.iter();
                let place = coming.position(|status| *status == head.status());
                let lost = place.unwrap_or_else(|| panic!("{id} got another response"));
                let lost = &exchange.answer.interim[exchange.got.interim..][..lost];
                // An HTTP/2 backend does not wait for its client, and the worker keeps one
                // head of each stream. The client may need a 100 all the same, and one is
                // enough: the worker sends one for several that wait.
                let before = exchange.answer.interim[..exchange.got.interim].last();
                let continues = before == Some(&100) || !lost.contains(&100);
                let skipped = lost.is_empty() || (streams && continues);
                assert!(skipped, "{id}: {lost:?} are lost");
                exchange.got.interim += lost.len() + 1;
                assert_sometimes!(exchange.got.interim > 1, "two interim heads come");
                if head.status() == 100 {
                    self.release_body(client, stream);
                }
            }
            Part::Head(head) => {
                assert!(exchange.got.head.is_none(), "{id} already has a response");
                log!(self, "  {id}: {:?}", head.start);
                let own = head.status();
                exchange.got.head = Some(match head.field("x-exchange") {
                    Some(from) if from != id.to_string() => {
                        let babble = exchange.excuses.contains(&Excuse::Babble);
                        assert!(babble, "{id} gets the response of another request, {from}");
                        own
                    }
                    Some(_) => {
                        let lost = &exchange.answer.interim[exchange.got.interim..];
                        assert!(lost.is_empty() || streams, "{id}: {lost:?} are lost");
                        exchange.check_head(id, &head);
                        check_edits(cluster.expect("the one of its backend"), &head, false);
                        0
                    }
                    None => {
                        if self.interrupts {
                            // The worker may have closed them in this turn.
                            exchange.silent_holders.clear();
                        }
                        exchange.check_default_answer(id, own, streams, flood.is_some());
                        if own == 507
                            && !exchange.excuses.contains(&Excuse::LongAnswer)
                            && let Some(link) = flood.and_then(|link| self.links.get_mut(&link))
                        {
                            link.flood_told = true;
                        }
                        assert_sometimes!(own == 400, "a broken request gets a 400");
                        assert_sometimes!(own == 404, "a host that nobody serves gets a 404");
                        assert_sometimes!(own == 408, "a request that never ends gets a 408");
                        assert_sometimes!(own == 413, "a request larger than a buffer gets a 413");
                        assert_sometimes!(own == 429, "one client too many gets a 429");
                        assert_sometimes!(own == 502, "a backend that fails gives a 502");
                        assert_sometimes!(own == 503, "a cluster without a backend gives a 503");
                        assert_sometimes!(own == 504, "a backend that is silent gives a 504");
                        assert_sometimes!(own == 507, "a head larger than a buffer gives a 507");
                        own
                    }
                });
                let mut connection = head.fields("connection");
                let closing = connection.any(|value| value.eq_ignore_ascii_case("close"));
                // Only the close ends an answer without a length nor chunks.
                let http1 = self.clients[client].version == Version::Http1;
                let framed = head.field("content-length").is_some();
                let framed = framed || head.field("transfer-encoding").is_some();
                let endless = http1 && !framed && !exchange.is_bodiless(head.status());
                assert!(
                    closing || !endless,
                    "{id} ends with a close that nobody told: {head:?}"
                );
                assert_sometimes!(endless, "an answer ends with its connection");
                self.clients[client].closing |= closing;
                let exchange = &self.exchanges[id];
                let http1 = self.clients[client].version == Version::Http1;
                // What a backend babbles answers a request in the turn that reads it. The
                // request may have left in that turn too.
                let is_babble = exchange.read_before_stop
                    && exchange.excuses.contains(&Excuse::Babble)
                    && exchange.attempts.last().is_none_or(|attempt| {
                        let link = &self.links[&attempt.link];
                        let babble = link.spoiled.map(|(at, _)| at);
                        babble.is_some_and(|at| at <= link.read_before_stop)
                    });
                assert!(
                    closing || !http1 || !exchange.is_last || is_babble,
                    "client {client} does not know that {id} is its last request: {exchange:?}"
                );
                self.notice_shut_windows(client);
            }
            Part::Body(bytes) => {
                if let Some((shut, came)) = &mut exchange.shut {
                    *came += bytes.len();
                    if *came >= STALL_FLOOR {
                        (*shut, *came) = (exchange.quiet, 0);
                    }
                }
                if exchange.got.head == Some(0) {
                    exchange.check_body(id, &bytes);
                }
            }
            Part::End(trailers) => {
                exchange.got.whole = true;
                if exchange.got.head == Some(0) {
                    log!(self, "  {id}: whole");
                    let retried = exchange.attempts.len() > 1;
                    assert_sometimes!(retried, "a request is answered at its second try");
                    assert_sometimes!(!trailers.is_empty(), "trailers follow an answer");
                    let mute = self.clients[client].mute;
                    assert_sometimes!(mute, "a client that said its last word gets its answer");
                    let stopping = self.stopping.is_some();
                    assert_sometimes!(stopping, "a worker that stops ends an answer");
                    let opening = stopping && self.clients[client].opening;
                    assert_sometimes!(opening, "a worker that stops answers a first request");
                    assert_sometimes!(
                        exchange.is_last,
                        "a worker that stops serves a request that comes in time"
                    );
                    let whole = answered || exchange.is_all_there();
                    assert!(whole, "a cut response passes for whole");
                    assert_eq!(exchange.got.body, exchange.body_owed(), "{id} is short");
                    let version = self.clients[client].version;
                    let bodiless = exchange.is_bodiless(exchange.answer.status);
                    let mut body = exchange.answer.body;
                    if !answered || (bodiless && version == Version::Http1) {
                        // They may be missing, but none may come in their place.
                        body.trailer = body.trailer.filter(|_| !trailers.is_empty());
                    }
                    body.check_trailers(id, true, version, &trailers);
                }
                let client = &mut self.clients[client];
                client.streams.remove(&stream);
                let read = client.work.turns.front().map_or(0, |words| words.read);
                let unread = client.note_answer(stream, id, exchange, read);
                // The worker does not read the rest of a request for nothing, nor does it
                // look at what a backend cut: it ends the connection. A backend that
                // babbles may well have been the first to end, whatever it did after.
                let babble = exchange.excuses.contains(&Excuse::Babble);
                let attempt = exchange.attempts.last();
                let overtaken = attempt.is_some_and(|it| it.overtaken) || (babble && unread);
                assert_sometimes!(overtaken, "an answer comes before the end of its request");
                client.closing |= overtaken || (exchange.got.head == Some(0) && !answered);
                // The end of a request that is already answered may be of no use.
                let held = client.held.remove(&stream).is_some();
                client.served |= client.version == Version::Http1 || !held;
            }
        }
    }

    /// The worker ended the connection of a client.
    fn client_loses_connection(&mut self, number: usize, ending: Ending) {
        let client = &mut self.clients[number];
        let expected = client.closing;
        (client.ended, client.closing) = (true, true);
        client.held.clear();
        let whole = client.peer.close();
        let waiting = std::mem::take(&mut client.streams);
        let (version, lapsed) = (client.version, is_lapsed(client.unsettled));
        // The worker closed behind an answer that says so. It had read whole requests, and
        // every byte that it was told of. It knows nothing of the next request, which resets
        // the connection, and with it what the client had yet to receive (RFC 9112 §9.6). One
        // that stops does not wait for the end of a request that it will not serve, and none
        // waits for ever for the client to receive.
        let read = self.network.connection(client.id).read;
        let Parting {
            deaf,
            stopping,
            early,
            late,
            ..
        } = client.parting.unwrap_or_default();
        assert!(
            !early || client.silent || lapsed,
            "client {number} had time left to ask for something, and is let go"
        );
        assert_sometimes!(
            late && !client.silent && !lapsed && !expected,
            "a worker that stops lets go of an idle client once its time is over"
        );
        let is_last = |stream: &u32| {
            let end = client.peer.end_of(*stream);
            end == Some(read) || (stopping && end.is_some_and(|end| end < read))
        };
        let surprised = read >= client.work.known && waiting.keys().any(is_last);
        let surprised = ending == Ending::Reset && (surprised || deaf);
        if !client.left && self.random.random_bool(0.5) {
            client.left = true;
            self.network.end(client.id);
        }
        log!(
            self,
            "client {number} sees the end, {ending:?}, expected {expected}, whole {whole}"
        );
        if version == Version::Http2 {
            let waiting: Vec<usize> = waiting.into_values().collect();
            self.check_farewell(number, ending, &waiting);
            for id in waiting {
                let exchange = &self.exchanges[id];
                assert!(
                    lapsed || self.may_be_lost(id),
                    "client {number} lost its connection before the answer to {id}: {exchange:?}"
                );
            }
            return;
        }
        let Some((&stream, &oldest)) = waiting.first_key_value() else {
            return self.clients[number].check_linger(number);
        };
        let (answered, may_be_lost) = (self.is_answered(oldest), self.may_be_lost(oldest));
        let exchange = &mut self.exchanges[oldest];
        // The body may have no other end.
        let delimited = match exchange.got.head {
            Some(0) => {
                let framing = exchange.answer.body.framing;
                matches!(framing, Framing::Close | Framing::Chunked(_))
                    && exchange.got.body == exchange.body_owed()
                    && answered
            }
            head => head.is_some(),
        };
        if delimited && whole {
            exchange.got.whole = true;
            let client = &mut self.clients[number];
            client.note_answer(stream, oldest, exchange, client.work.heard);
            client.check_linger(number);
            return;
        }
        // The last response said that no other would come, or nobody knows which one it was:
        // it may answer a request that had yet to come whole.
        if surprised || (expected && exchange.got.head.is_none()) {
            let client = &mut self.clients[number];
            let answered = client.work.last_word();
            let cut = waiting.iter().any(|(stream, id)| {
                let Exchange { broken, head, .. } = &self.exchanges[*id];
                let unread = client.peer.end_of(*stream).is_none_or(|end| end > answered);
                *broken || (head.start < read && unread)
            });
            if !cut {
                client.check_linger(number);
            } else if let Some((stream, id)) = waiting.first_key_value()
                && client.peer.end_of(*stream).is_none_or(|end| end > answered)
            {
                // The worker waits for the rest of the request that it answered, and behind it
                // for the client to leave.
                client.overtaken.insert(*stream, *id);
            }
            return;
        }
        assert!(
            may_be_lost,
            "client {number} lost its connection before the answer to {oldest}: {exchange:?}"
        );
        if exchange.excuses.iter().eq([&Excuse::Outlived]) {
            log!(self, "client {number} {LOSES_THE_NEXT}");
        }
        let cut = exchange.got.head == Some(0);
        let client = &mut self.clients[number];
        client.note_answer(stream, oldest, exchange, client.work.heard);
        self.check_beginning(number, stream, oldest);
        assert_sometimes!(cut, "a connection ends in the middle of an answer");
    }

    /// An HTTP/2 client that loses its connection knows why, and which of the requests that
    /// it still waits for nobody looked at (RFC 9113 §6.8), even if it waits for nothing. One
    /// that ended its stream does not, nor does one that receives nothing. Nor does one whose
    /// time is over before the worker greeted it: a worker that stops greets it for that.
    fn check_farewell(&self, number: usize, ending: Ending, waiting: &[usize]) {
        let client = &self.clients[number];
        let parting = client.parting.unwrap_or_default();
        if !self.speaks_http2(client) || parting.choked {
            return;
        }
        let view = self.network.connection(client.id);
        let (read, greeted) = (view.read, view.written > 0);
        // What the worker says to a client that does not listen may be lost. It says nothing
        // more to one that it was already sending away.
        if let Some(broken) = &client.broken
            && (broken.at..broken.at + LAST_BYTES).contains(&read)
            && broken.age + TICK < LAST_WORDS
            && !client.evicted
            && !broken.too_late
        {
            assert!(client.told.is_some(), "client {number} does not know why");
        }
        let told = client.told.is_some_and(|last| last != EVERY_STREAM);
        let unheard = client.mute || client.left || client.evicted;
        let stranger = !greeted && (client.silent || !parting.stopping);
        assert!(
            told || unheard || stranger || ending == Ending::Reset,
            "client {number} does not know that its connection ends"
        );
        assert_sometimes!(
            client.silent && told,
            "an idle client is told that it leaves"
        );
        let asked = |id: &usize| {
            let exchange = &self.exchanges[*id];
            let excused = |excuse| exchange.excuses.contains(&excuse);
            exchange.head.start < client.sent
                && !excused(Excuse::Silence)
                && !excused(Excuse::ClientLeft)
        };
        let unsure = waiting.iter().find(|id| asked(id));
        assert!(
            client.told != Some(EVERY_STREAM)
                || ending == Ending::Reset
                || client.evicted
                || unsure.is_none(),
            "client {number} does not know whether {unsure:?} was looked at"
        );
    }

    /// The client says that it has nothing more to send, and waits.
    fn client_ends(&mut self, number: usize) {
        let client = &mut self.clients[number];
        if client.mute {
            return;
        }
        // It cannot open them any more.
        if self.random.random_bool(0.7) {
            client.peer.open_window(0, WIDE);
            for stream in client.streams.keys() {
                client.peer.open_window(*stream, WIDE);
            }
        } else if client.version == Version::Http2 {
            for id in client.streams.values() {
                self.exchanges[*id].excuses.insert(Excuse::ClientLeft);
            }
        }
        self.client_sends(number, usize::MAX);
        let client = &mut self.clients[number];
        if !client.peer.out().is_empty() && client.version == Version::Http2 {
            return self.client_leaves(number, Ending::Fin);
        }
        self.client_falls_silent(number);
    }

    /// How much is still to come of the frame that a client is in the middle of, when the
    /// worker drops that frame and still owes the client other answers.
    fn dropped_rest(&self, number: usize) -> Option<usize> {
        let client = &self.clients[number];
        let (stream, rest) = client.peer.frame_at(client.sent)?;
        let is_whole = |(stream, id): (&u32, &usize)| {
            let end = self.exchanges[*id].whole_at(client.peer.end_of(*stream));
            end.is_some_and(|end| end <= client.sent)
        };
        let dropped = stream != 0 && !client.streams.contains_key(&stream);
        (dropped && client.streams.iter().any(is_whole)).then_some(rest)
    }

    /// The requests of a client whose answer may not fit in the windows that it has opened
    /// so far.
    fn narrow_answers(&self, number: usize) -> Vec<usize> {
        let client = &self.clients[number];
        let to_come = |id: usize| {
            let exchange = &self.exchanges[id];
            // It may be a page of the worker instead.
            let size = exchange.body_owed().max(4096);
            size.saturating_sub(exchange.got.body)
        };
        let all: usize = client.awaits().map(|(_, id)| to_come(id)).sum();
        let unsent = self.network.connection(client.id).unsent;
        let open =
            client.peer.is_acknowledged() && all + unsent <= client.peer.window(0, client.sent);
        let fits =
            |stream: u32, id: usize| open && to_come(id) <= client.peer.window(stream, client.sent);
        let streams = client.streams.iter().map(|(stream, id)| (*stream, *id));
        let narrow = streams.filter(|(stream, id)| !fits(*stream, *id));
        narrow.map(|(_, id)| id).collect()
    }

    /// The client ends its stream in the middle of a frame, `rest` bytes before the end of
    /// it. It can open no window any more, but the answers that fit must come.
    fn client_breaks_off(&mut self, number: usize, rest: usize) {
        self.client_sends(number, self.random.random_range(0..rest));
        let narrow = self.narrow_answers(number);
        assert_sometimes!(
            narrow.len() < self.clients[number].streams.len(),
            "a client ends its stream inside a frame that the worker drops, and waits"
        );
        for id in narrow {
            self.exchanges[id].excuses.insert(Excuse::ClientLeft);
        }
        self.client_falls_silent(number);
    }

    /// The stream of the client ends behind what it sent, and the client waits.
    fn client_falls_silent(&mut self, number: usize) {
        log!(self, "client {number} ends its stream");
        let client = &mut self.clients[number];
        (client.mute, client.closing) = (true, true);
        client.held.clear();
        // A request that it gave up on in words that did not leave never ends either.
        let asked: Vec<_> = client.awaits().collect();
        for (stream, id) in asked {
            let exchange = &mut self.exchanges[id];
            let end = client.peer.end_of(stream);
            exchange.unended = end.is_none_or(|end| end > client.sent);
            if exchange.whole_at(end).is_none_or(|end| end > client.sent) {
                exchange.excuses.insert(Excuse::ClientLeft);
            }
        }
        let id = client.id;
        let says = self.says_its_end(number);
        if says {
            self.network.say_the_end(id);
        }
        // The worker looks at the first bytes of a client before it knows what it speaks.
        let known = self.network.connection(id).read > 0;
        if !says || !known || number % 4 == 1 {
            self.network.end(id);
        }
    }

    /// Whether a client says inside its stream that it ends, as one does over TLS. The worker
    /// then reads the end with the last bytes, and learns it from no event.
    fn says_its_end(&self, number: usize) -> bool {
        number % 2 == 1
    }

    fn client_leaves(&mut self, number: usize, ending: Ending) {
        log!(self, "client {number} leaves, {ending:?}");
        let client = &mut self.clients[number];
        (client.left, client.closing) = (true, true);
        client.held.clear();
        let asked: Vec<_> = client.awaits().collect();
        client.streams.clear();
        client.dropped.clear();
        for (stream, id) in asked {
            let exchange = &mut self.exchanges[id];
            exchange.excuses.insert(Excuse::ClientLeft);
            let end = client.peer.end_of(stream);
            exchange.unended = end.is_none_or(|end| end > client.sent);
            let end = exchange.whole_at(end);
            if ending == Ending::Fin && end.is_some_and(|end| end <= client.sent) {
                client.owed.push(id);
            }
        }
        let (id, mute) = (client.id, client.mute);
        match ending {
            Ending::Fin => {
                if self.says_its_end(number) && !mute {
                    self.network.say_the_end(id);
                }
                self.network.end(id);
            }
            Ending::Reset => self.network.reset(id),
        }
    }

    fn client_cancels(&mut self, number: usize) {
        let client = &self.clients[number];
        let streams: Vec<u32> = client.streams.keys().copied().collect();
        if let Some(stream) = self.pick(&streams).filter(|_| !client.mute)
            && self.clients[number].peer.reset(stream, CANCEL)
        {
            log!(self, "client {number} gives up on {stream}");
            let client = &mut self.clients[number];
            client.held.remove(&stream);
            let id = client.streams.remove(&stream).expect("one of them");
            client.dropped.insert(stream, (id, client.peer.written()));
            self.exchanges[id].excuses.insert(Excuse::ClientLeft);
        }
    }

    /// The client breaks a rule of HTTP/2. The worker gives up on the stream, or on the
    /// whole connection, and on nothing else.
    fn client_breaks(&mut self, number: usize) {
        let client = &mut self.clients[number];
        let streams: Vec<u32> = client.streams.keys().copied().collect();
        let stream = match self.random.random_bool(0.7) {
            true => self.pick(&streams),
            false => Some(0),
        };
        let client = &mut self.clients[number];
        let stream = stream.filter(|stream| !client.mute && client.peer.misbehave(*stream));
        let Some(stream) = stream else {
            return;
        };
        log!(self, "client {number} breaks {stream}");
        let mut broken: Vec<usize> = client.streams.get(&stream).copied().into_iter().collect();
        if stream == 0 {
            client.closing = true;
            client.broken.get_or_insert(Broken {
                at: client.peer.written(),
                age: Duration::ZERO,
                too_late: false,
            });
            broken.extend(client.streams.values());
        }
        for id in broken {
            self.exchanges[id].excuses.insert(Excuse::Broken);
        }
    }
}

/// The backends.
impl World {
    fn link(&mut self, id: ConnectionId) -> &mut Link {
        self.links.get_mut(&id).expect("an accepted connection")
    }

    /// The connections that a backend still holds.
    fn live_links(&self) -> Vec<ConnectionId> {
        let live = self.links.iter().filter(|(_, link)| !link.dead);
        live.map(|(id, _)| *id).collect()
    }

    /// The connections that no backend answered yet.
    fn dialed(&self) -> Vec<ConnectionId> {
        let connections = self.network.connections().into_iter();
        connections
            .filter(|(_, view)| view.dialed && view.phase == Phase::Connecting)
            .map(|(id, _)| id)
            .collect()
    }

    /// A backend answers a connection. One that just died refuses it, and starts again.
    fn answer_dial(&mut self, id: ConnectionId) {
        match self.down.remove(&self.network.connection(id).peer) {
            true => self.refuse(id),
            false => self.accept(id),
        }
    }

    fn accept(&mut self, id: ConnectionId) {
        let peer = self.network.connection(id).peer;
        let cluster = cluster_of(peer);
        let version = self.versions[cluster];
        log!(self, "{id:?} is accepted by {peer}, {version:?}");
        self.check_dial(id);
        self.network.establish(id);
        let link = Link {
            cluster,
            version,
            peer: self.endpoint(Kind::Request, version, self.streams[cluster]),
            client: None,
            private: false,
            doubt: None,
            writes: VecDeque::new(),
            rested: Duration::ZERO,
            streams: BTreeMap::new(),
            last: 0,
            sent: 0,
            received: 0,
            heard_at_rest: 0,
            read_before_stop: 0,
            gulp: self.gulp(),
            known: false,
            then: None,
            doomed: None,
            spoiled: None,
            patient: self.random.random_bool(0.5),
            spent: None,
            misled: false,
            flooded_at: None,
            flood_told: false,
            ended: false,
            mute: false,
            dead: false,
            reset: false,
            work: Work::default(),
            still: Duration::ZERO,
            unsettled: Duration::ZERO,
        };
        self.links.insert(id, link);
    }

    fn refuse(&mut self, id: ConnectionId) {
        let peer = self.network.connection(id).peer;
        log!(self, "{id:?} is refused by {peer}");
        self.check_dial(id);
        self.network.refuse(id, ErrorKind::ConnectionRefused);
        self.sets_aside(id);
    }

    /// The worker takes this for a backend that is down.
    fn sets_aside(&mut self, id: ConnectionId) {
        let peer = self.network.connection(id).peer;
        self.refusals.insert(peer, Duration::ZERO);
        self.notice_unreachable(peer);
        self.notice_unavailable(cluster_of(peer));
    }

    /// A connection to this backend failed. Nobody knows which request it was for.
    fn notice_unreachable(&mut self, backend: SocketAddr) {
        let cluster = Some(cluster_of(backend));
        let exchanges = self.exchanges.iter_mut();
        for exchange in exchanges.filter(|it| it.cluster == cluster && !it.got.whole) {
            exchange.unreachable.insert(backend);
        }
    }

    /// The same, for the ones that found no route.
    fn notice_failed_dials(&mut self) {
        for backend in self.network.take_failed_dials() {
            self.notice_unreachable(backend);
        }
    }

    /// A backend leaves the configuration. What its connections carry goes on.
    fn remove(&mut self, backend: SocketAddr) {
        log!(self, "{backend} is removed");
        self.removed.insert(backend);
        let held = Rc::new(self.read_heads());
        let connections = self.network.connections();
        let read = connections.iter().map(|(id, _)| *id);
        let read = Rc::new(read.map(|id| (id, self.read_by_sessions(id))).collect());
        for (id, view) in connections {
            if view.dialed && view.peer == backend {
                self.retired.entry(id).or_insert_with(|| Retired {
                    held: Rc::clone(&held),
                    written: view.written,
                    read: Rc::clone(&read),
                });
            }
        }
        self.notice_unavailable(cluster_of(backend));
    }

    /// It comes back, as another one: the worker knows nothing of it.
    fn add(&mut self, backend: SocketAddr) {
        log!(self, "{backend} comes back");
        self.removed.remove(&backend);
        self.refusals.remove(&backend);
        self.caps.remove(&backend);
    }

    /// What the worker did in a turn with the backends that have a limit. It opens no
    /// connection past the limit, those at rest included. A backend that was removed and
    /// came back does not count the connections of the one before, which end with their
    /// last answer. Each one has those that were in
    /// use when the turn began, and as many more at the most as it dialed, wrote on or
    /// closed since. In the middle of the turn, it may have taken others and have yet to
    /// write there. A cluster whose backends all reached their limit refuses what is asked.
    fn notice_caps(&mut self) {
        let mut full = BTreeSet::new();
        for (backend, cap) in &self.caps {
            let connections = self.network.connections().into_iter();
            let its = connections.filter(|(_, view)| view.dialed && view.peer == *backend);
            let its = its.filter(|(id, _)| !self.retired.contains_key(id));
            let its: Vec<_> = its.collect();
            let written = |id| self.before.get(id).map(|view| view.written);
            let dialed = its.iter().any(|(id, _)| written(id).is_none());
            let held = its.iter().filter(|(_, view)| view.held).count();
            assert!(
                !dialed || held <= *cap,
                "{backend} has {held} connections, and may have {cap}"
            );
            // One that it closed may have been taken for a request that it then gave up.
            let moved = its.iter().filter(|(id, view)| {
                let was_held = self.before.get(id).is_some_and(|view| view.held);
                written(id) != Some(view.written) || was_held && !view.held
            });
            let in_use = self.in_use.get(backend).copied().unwrap_or(0);
            let may_be_taken = if self.interrupts { held } else { 0 };
            if may_be_taken.max(in_use + moved.count()) >= *cap {
                full.insert(*backend);
            }
        }
        for cluster in 0..CLUSTERS.len() {
            let mut backends = backends(cluster);
            let is_out = |it: &SocketAddr| {
                let aside = self.refusals.contains_key(it) || self.lost.contains(it);
                aside || self.removed.contains(it)
            };
            if !full.is_empty() && backends.all(|it| full.contains(&it) || is_out(&it)) {
                for exchange in &mut self.exchanges {
                    if exchange.cluster == Some(cluster) && !exchange.got.whole {
                        exchange.excuses.insert(Excuse::NoBackend);
                    }
                }
            }
        }
    }

    /// Whether the session of a client ran since the worker had read this much of each
    /// connection: it read more of this client, or of a backend that answers it. What it
    /// wrote says nothing, because a timer that ends a request writes to the client and
    /// runs nothing else.
    fn ran_since(&self, client: usize, read: &BTreeMap<ConnectionId, usize>) -> bool {
        let links = self.links.iter();
        let links = links.filter(|(_, link)| link.client == Some(client));
        let mut its = links.map(|(id, _)| *id).chain([self.clients[client].id]);
        its.any(|id| self.read_by_sessions(id) > read.get(&id).copied().unwrap_or(0))
    }

    /// How much of what came on a connection a session read.
    fn read_by_sessions(&self, id: ConnectionId) -> usize {
        let at_rest = (self.links.get(&id)).map_or(0, |link| link.heard_at_rest);
        self.network.connection(id).read - at_rest
    }

    /// The worker loses its route to a backend: a connection to it fails before it leaves.
    /// Or it finds the route again.
    fn route(&mut self, backend: SocketAddr) {
        let error = match self.lost.remove(&backend) {
            true => None,
            false => {
                self.lost.insert(backend);
                Some(ErrorKind::NetworkUnreachable)
            }
        };
        log!(self, "the route to {backend}: {error:?}");
        self.network.fail_dials(backend, error);
        self.refusals.insert(backend, Duration::ZERO);
        self.notice_unavailable(cluster_of(backend));
    }

    fn check_dial(&self, id: ConnectionId) {
        let peer = self.network.connection(id).peer;
        let wrong = self.removed.contains(&peer) && !self.retired.contains_key(&id);
        assert!(
            !wrong,
            "{id:?} goes to {peer}, which left the configuration"
        );
    }

    /// The worker waits for a backend that does not answer until the connect timeout, and
    /// takes it for one that is down.
    fn notice_dead_dials(&mut self) {
        let timeout = Duration::from_secs(self.config.connect_timeout.into());
        let dialed = self.dialed();
        let mut over = std::mem::take(&mut self.dialing);
        self.dialing = over.extract_if(.., |id, _| dialed.contains(id)).collect();
        for (id, waited) in over {
            // Its backend may have answered at the same moment.
            if !self.network.connection(id).held && waited + TICK >= timeout {
                log!(self, "{id:?} is given up");
                self.sets_aside(id);
            }
        }
    }

    /// Whether no backend of the cluster may be tried, for now.
    fn is_unavailable(&self, cluster: usize) -> bool {
        let mut backends = backends(cluster);
        backends.all(|it| {
            let aside = self.refusals.contains_key(&it) || self.lost.contains(&it);
            aside || self.removed.contains(&it)
        })
    }

    /// The configuration changed, or a backend is taken for one that is down.
    fn notice_unavailable(&mut self, cluster: usize) {
        if self.is_unavailable(cluster) {
            for exchange in &mut self.exchanges {
                if exchange.cluster == Some(cluster) && !exchange.got.whole {
                    exchange.excuses.insert(Excuse::NoBackend);
                }
            }
        }
    }

    /// The worker gives up the request of `stream`. When its backend said nothing to it,
    /// the next client must not wait there in its turn ([`Doubt`]). Whether the worker saw
    /// the answer begin, only it knows.
    fn gives_up(&mut self, id: ConnectionId, stream: u32) {
        let exchange = self.link(id).streams.remove(&stream);
        let silent = exchange.filter(|exchange| !self.is_begun(*exchange));
        let known = silent.map(|exchange| {
            let mut attempts = self.exchanges[exchange].attempts.iter();
            let attempt = attempts.find(|it| (it.link, it.stream) == (id, stream));
            attempt.expect("the one that was given up").known
        });
        let link = self.link(id);
        let before = link.doubt.and_then(|doubt| doubt.from);
        link.doubt = Some(Doubt {
            from: known.map(|known| known.max(before.unwrap_or(0))),
            until: link.sent,
        });
        assert_sometimes!(
            silent.is_some(),
            "a request is given up before its answer begins"
        );
    }

    fn backend_receives(&mut self, id: ConnectionId, max: usize) -> bool {
        let bytes = self.network.receive(id, max);
        let ending = self.network.connection(id).ending;
        let link = self.links.get_mut(&id).expect("an accepted connection");
        if link.ended || (bytes.is_empty() && ending.is_none()) {
            return false;
        }
        link.ended = ending.is_some();
        link.received += bytes.len();
        log!(self, "{id:?} receives {}, ending {ending:?}", bytes.len());
        let events = hear(&self.exchanges, &link.streams, &mut *link.peer, &bytes);
        let events = events.unwrap_or_else(|error| panic!("{id:?} received {error}"));
        for event in events {
            match event {
                Event::Part(stream, part) => self.request_part(id, stream, part),
                Event::Reset(stream, code) => {
                    log!(self, "{id:?} sees the reset of {stream}, {code}");
                    self.gives_up(id, stream);
                }
                Event::GoAway(_, code) => {
                    let timeout = code == SETTINGS_TIMEOUT && is_lapsed(self.links[&id].unsettled);
                    assert!(
                        timeout || code == NO_ERROR,
                        "{id:?} did nothing wrong, {code}"
                    );
                }
            }
        }
        while let Some(stream) = self.link(id).peer.crossed_reset() {
            self.gives_up(id, stream);
        }
        let link = self.link(id);
        link.work.reaches(link.received);
        if link.mute && link.peer.is_inside_a_message() {
            self.blame(id);
        }
        if ending.is_some() && !self.links[&id].dead {
            self.network.end(id);
            let link = self.link(id);
            (link.dead, link.mute) = (true, true);
        }
        // It reads what came meanwhile once more, and answers nothing of it either.
        if let Some(ending) = self.link(id).doomed {
            self.backend_ends(id, ending);
        }
        true
    }

    /// A backend received a piece of a request.
    fn request_part(&mut self, link_id: ConnectionId, stream: u32, part: Part) {
        if let Part::Head(head) = part {
            return self.request_head(link_id, stream, &head);
        }
        let link = self
            .links
            .get_mut(&link_id)
            .expect("an accepted connection");
        let Some(&id) = link.streams.get(&stream) else {
            // It said that it would not look at this stream.
            return;
        };
        let exchange = &mut self.exchanges[id];
        let quiet = link.work.age();
        if !self.clients[exchange.client].gave_up(id) {
            exchange.quiet = quiet;
        }
        link.still = link.still.min(quiet);
        let mut attempts = exchange.attempts.iter_mut();
        let attempt = attempts.find(|attempt| (attempt.link, attempt.stream) == (link_id, stream));
        let attempt = attempt.expect("the one on this connection");
        if let Part::Body(bytes) = part {
            check_bytes(id, false, attempt.body, &bytes);
            attempt.body += bytes.len();
            return;
        }
        log!(self, "  {id} is whole at {link_id:?}");
        assert_eq!(attempt.body, exchange.body.size, "{id} reaches it short");
        if let Part::End(trailers) = part {
            let body = exchange.body;
            body.check_trailers(id, false, link.version, &trailers);
            if link.version == Version::Http1 && !trailers.is_empty() {
                // Some servers do not read them, and answer them like one more request.
                link.spent = Some(Spent {
                    why: "it carried the trailers of a request",
                    known_at: Some(0),
                });
            }
        }
        attempt.whole = true;
        if !exchange.answer.early {
            self.answer(link_id, stream, id);
        }
        self.finish(link_id);
    }

    fn request_head(&mut self, link_id: ConnectionId, stream: u32, head: &Head) {
        let id = head.field("x-exchange").and_then(|id| id.parse().ok());
        let id: usize = id.expect("a request that a client sent");
        log!(self, "  {id} reaches {link_id:?}, stream {stream}");
        let link = &self.links[&link_id];
        if let Some(Spent { why, known_at }) = link.spent {
            let late = known_at.is_some_and(|known_at| head.at >= known_at);
            assert!(!late, "{link_id:?} could not take {id}: {why}");
        }
        if let Some(Retired { held, written, .. }) = self.retired.get(&link_id) {
            let before = head.at < *written || held.contains(&id);
            assert!(before, "{id} reaches a backend that is removed");
        }
        assert!(
            link.version == Version::Http2 || link.misled || link.streams.is_empty(),
            "{id} comes behind {:?}, unfinished",
            link.streams
        );
        let exchange = &self.exchanges[id];
        assert!(!exchange.broken, "{id} is not HTTP");
        exchange.check_filler(id, Place::Request, head);
        assert_eq!(exchange.cluster, Some(link.cluster), "{id} is misrouted");
        check_edits(link.cluster, head, false);
        assert_eq!(
            (&*head.start[0], &*head.start[1]),
            (exchange.method, &*format!("/{id}"))
        );
        assert!(
            exchange.attempts.len() < DEFAULT_MAX_CONNECTION_ATTEMPTS as usize,
            "{id} comes again and again"
        );
        // The connection that Sōzu tried first may be the last to be read. Its backend had
        // ended it already then, and serves nothing on it. And a backend that may have no more
        // connections is asked on one that it has.
        let peer = self.network.connection(link_id).peer;
        let is_kept = link.version == Version::Http1 && stream > 0 && !link.mute;
        assert!(
            !is_kept || exchange.attempts.is_empty() || self.caps.contains_key(&peer),
            "{id} comes again on a connection that served already"
        );
        let safe = !self.is_begun(id) && exchange.method != "POST";
        assert!(
            link.mute
                || exchange.attempts.is_empty()
                || safe
                || exchange.excuses.contains(&Excuse::Babble),
            "{id} reaches a second backend, the first may have served it"
        );

        let buffer_size = self.limits.buffer_size;
        let version = self.clients[exchange.client].version;
        let link = self
            .links
            .get_mut(&link_id)
            .expect("an accepted connection");
        while (link.writes.front()).is_some_and(|(written, _)| *written <= head.at) {
            link.writes.pop_front();
        }
        let known = link.writes.front().map_or(0, |(_, read)| *read);
        let exchange = &mut self.exchanges[id];
        let quiet = link.work.age();
        if !self.clients[exchange.client].gave_up(id) {
            exchange.quiet = quiet;
        }
        link.still = link.still.min(quiet);
        let before = link.client.replace(exchange.client);
        if before.is_some_and(|before| before != exchange.client) {
            let held = link.misled || link.streams.is_empty();
            assert!(
                held,
                "{link_id:?} serves {before:?} and {id} at the same time"
            );
            let read = self.network.connection(link_id).read;
            assert!(
                !link.private && !link.doubt.is_some_and(|doubt| doubt.is_sure(read)),
                "{link_id:?} is for {before:?} alone, and serves {id}"
            );
        }
        link.private |= exchange.private;
        link.rested = Duration::ZERO;
        assert_sometimes!(
            before.is_some_and(|before| before != exchange.client),
            "a client gets the connection that another one gave back"
        );
        let babbled = link.spoiled.is_some() && link.version == Version::Http1;
        if babbled {
            exchange.excuses.insert(Excuse::Babble);
            // It left before the worker had to know, so its answer comes behind the bytes
            // that answer nothing.
            link.misled = true;
        }
        let again = link.version == Version::Http1 && stream > 0 && exchange.can_come_twice();
        if (link.mute && !again) || link.spoiled.is_some() {
            exchange.excuses.insert(Excuse::BackendFailed);
        }
        if link.mute || (link.spoiled.is_some() && link.version == Version::Http2) {
            // Nobody will look at it.
            exchange.misses += 1;
            return;
        }
        assert_sometimes!(link.last > 0, "a connection to a backend serves again");
        assert_sometimes!(
            !link.streams.is_empty(),
            "a backend serves two requests at once"
        );
        link.streams.insert(stream, id);
        link.last = stream;
        // An HTTP/2 backend is read on while the client takes nothing. For an HTTP/1.1 one, the
        // worker keeps a buffer of interim heads at most beside the one that what follows
        // needs.
        let slow = (version, link.version) == (Version::Http1, Version::Http2);
        if slow && exchange.is_long(Place::Interim) && exchange.answer.interim.len() > 1 {
            exchange.excuses.insert(Excuse::LongAnswer);
        }
        // One that dies of a request answers nothing behind it, as in `Self::answer`.
        let interim = match link.doomed {
            None => exchange.answer.interim.clone(),
            Some(_) => Vec::new(),
        };
        let mut heads = Vec::new();
        for status in interim {
            let mut fields = vec![
                ("x-exchange", id.to_string()),
                (HIDDEN, "backend".to_owned()),
                (HINT, "h".repeat(exchange.answer.hint)),
            ];
            let start = ["HTTP/1.1", &status.to_string(), "Interim"];
            link.stretch(exchange, Place::Interim, start, &mut fields, buffer_size);
            let before = link.peer.written();
            heads.push(before..link.peer.head(stream, start, &fields, false));
        }
        exchange.attempts.push(Attempt {
            link: link_id,
            stream,
            body: 0,
            whole: false,
            heads,
            endless: None,
            ended: None,
            overtaken: false,
            known,
        });
        if exchange.deadly > 0 {
            exchange.deadly -= 1;
            link.doomed = Some(match self.random.random_bool(0.5) {
                true => Ending::Fin,
                false => Ending::Reset,
            });
            if self.random.random_bool(0.5) {
                self.down.insert(self.network.connection(link_id).peer);
            }
        } else if exchange.answer.early {
            self.answer(link_id, stream, id);
        }
        let limit = self.limits.connections_per_ip;
        let there = self.clients_of(self.links[&link_id].cluster).len() as u64;
        assert!(
            limit == 0 || there <= limit,
            "{there} clients at {link_id:?}"
        );
    }

    /// The backend writes its final response.
    fn answer(&mut self, link_id: ConnectionId, stream: u32, id: usize) {
        let link = self
            .links
            .get_mut(&link_id)
            .expect("an accepted connection");
        let exchange = &mut self.exchanges[id];
        // One that dies of a request answers nothing behind it.
        if link.mute || link.doomed.is_some() {
            return;
        }
        // The next backend fares better than the first one, more often than not.
        if exchange.attempts.len() > 1 && self.random.random_bool(0.7) {
            exchange.answer.cut = None;
        }
        let before = link.peer.written();
        let bodiless = exchange.is_bodiless(exchange.answer.status);

        let status = exchange.answer.status.to_string();
        let start = ["HTTP/1.1", &*status, "Final"];
        let (mut fields, mut body) = exchange.answer.body.encode(id, true, link.version);
        fields.push(("x-exchange", id.to_string()));
        fields.push((HIDDEN, "backend".to_owned()));
        if exchange.answer.last && link.version == Version::Http1 {
            fields.push(("connection", "close".to_owned()));
        }
        let buffer_size = self.limits.buffer_size;
        link.stretch(exchange, Place::Answer, start, &mut fields, buffer_size);
        let answer = &exchange.answer;
        let attempt = exchange
            .attempts
            .last_mut()
            .expect("the one that it answers");
        if let Some((share, Cut::Stream(code))) = answer.cut {
            body.truncate(body.len() * share / 1000);
            let head = before..link.peer.head(stream, start, &fields, false);
            attempt.heads.push(head);
            link.peer.body(stream, &body, None);
            link.peer.reset(stream, code);
            link.streams.remove(&stream);
            exchange.excuses.insert(Excuse::BackendFailed);
            return;
        }
        let trailers = answer.body.trailers(id, true);
        if bodiless {
            body.clear();
        }
        let bare = bodiless && trailers.is_empty();
        let head = before..link.peer.head(stream, start, &fields, bare);
        attempt.heads.push(head);
        if !bare {
            if answer.body.framing == Framing::Close && link.version == Version::Http1 {
                attempt.endless = Some(link.peer.written());
            }
            link.peer.body(stream, &body, Some(&trailers));
        }
        let behind = link.peer.written();
        if let Some((share, cut)) = answer.cut {
            let ending = match cut {
                Cut::Connection(ending) => ending,
                Cut::Stream(_) => Ending::Fin,
            };
            link.then = Some((before + (behind - before) * share / 1000, ending));
        } else if answer.last && link.version == Version::Http1 {
            link.then = Some((behind, Ending::Fin));
            link.spent = Some(Spent {
                why: "its backend said that it would close it",
                known_at: None,
            });
        } else if answer.last {
            self.backend_retires(link_id);
        } else if answer.surplus && link.peer.babble(BABBLE) {
            link.spoiled = Some((behind + 1, "its backend sent more than its answer"));
        }
    }

    fn backend_sends(&mut self, id: ConnectionId, max: usize) -> bool {
        let link = self.links.get_mut(&id).expect("an accepted connection");
        if link.mute {
            return false;
        }
        let left = link.then.map_or(usize::MAX, |(at, _)| at - link.sent);
        let bytes = link.peer.out().make_contiguous();
        let sent = self
            .network
            .send(id, &bytes[..bytes.len().min(max).min(left)]);
        link.peer.out().drain(..sent);
        link.sent += sent;
        if sent > 0 {
            log!(self, "{id:?} sends {sent}");
        }
        let ending = link.then.filter(|(at, _)| link.sent >= *at);
        if let Some((_, why)) = link.spoiled.filter(|(at, _)| link.sent >= *at)
            && link.spent.is_none()
        {
            link.spent = Some(Spent {
                why,
                known_at: None,
            });
            let read = self.network.connection(id).read;
            let (client, cluster) = (link.holder(&self.clients, read), link.cluster);
            let excuse = match link.version {
                Version::Http1 => Excuse::Babble,
                Version::Http2 => Excuse::BackendFailed,
            };
            self.excuse(client, cluster, excuse);
        }
        if let Some((_, ending)) = ending {
            self.backend_ends(id, ending);
        }
        self.finish(id);
        sent > 0 || ending.is_some()
    }

    /// The requests that are on their way to a backend that just spoke out of turn, or
    /// that just said that it leaves, may suffer from it. Neither the client nor the
    /// worker can tell the bytes that answer nothing from an answer. A backend that has no
    /// request yet does not know its client.
    fn excuse(&mut self, client: Option<usize>, cluster: usize, excuse: Excuse) {
        for id in 0..self.exchanges.len() {
            let exchange = &self.exchanges[id];
            let client = client.is_none_or(|client| exchange.client == client);
            let its = client && exchange.cluster == Some(cluster);
            if its && !exchange.got.whole && !self.is_coming(id) {
                self.exchanges[id].excuses.insert(excuse);
            }
        }
    }

    /// Forget the requests that both sides of a connection are done with.
    fn finish(&mut self, link_id: ConnectionId) {
        let link = &self.links[&link_id];
        let served = |attempt: &Attempt| attempt.link == link_id && attempt.whole;
        let mut streams = link.streams.clone();
        let answered = streams.values().filter(|id| self.is_answered(**id));
        for id in answered.copied().collect::<Vec<_>>() {
            let attempts = &mut self.exchanges[id].attempts;
            let attempt = attempts.last_mut().expect("the one that it answers");
            attempt.overtaken |= !attempt.whole;
        }
        streams.retain(|_, id| {
            let exchange = &self.exchanges[*id];
            !(exchange.attempts.iter().any(served) && self.is_answered(*id))
        });
        let link = self.link(link_id);
        link.streams = streams;
        if link.is_useless() && !link.patient {
            link.then.get_or_insert((link.peer.written(), Ending::Fin));
        }
    }

    /// Whether the client of a request may lose what it has not received yet. Sōzu needs
    /// no backend to say that one failed before it answered.
    fn may_be_lost(&self, id: usize) -> bool {
        let exchange = &self.exchanges[id];
        let page = exchange.got.head.is_some_and(|status| status != 0);
        let said = !page && self.is_begun(id);
        let mut excuses = exchange.excuses.iter();
        excuses.any(|excuse| match excuse {
            Excuse::BackendFailed | Excuse::NoBackend | Excuse::Crowd => said,
            // Nothing of such a head leaves, but the ones before it do.
            Excuse::LongAnswer => {
                let first = usize::from(exchange.is_long(Place::Interim));
                said && exchange.answer.interim.len() > first
            }
            // Over HTTP/2, the end of the stream says it.
            Excuse::LongRequest => self.clients[exchange.client].version == Version::Http2,
            // A worker that stops has others to close first.
            Excuse::NoBuffer => {
                let parting = self.clients[exchange.client].parting;
                !parting.is_some_and(|it| it.hoarding)
            }
            _ => true,
        })
    }

    /// Whether the worker read the head of an answer from a backend that did not reset the
    /// connection.
    fn has_head(&self, id: usize) -> bool {
        let attempt = self.exchanges[id].attempts.last();
        self.has_read_head(id) && attempt.is_some_and(|it| !self.links[&it.link].reset)
    }

    /// Whether the worker read the head of an answer. One that came before the reset of its
    /// backend may go to the client, or give way to a page of the worker.
    fn has_read_head(&self, id: usize) -> bool {
        let exchange = &self.exchanges[id];
        exchange.attempts.last().is_some_and(|attempt| {
            let read = self.network.connection(attempt.link).read;
            let head = attempt.heads.get(exchange.answer.interim.len());
            head.is_some_and(|head| read >= head.end)
        })
    }

    /// Whether the worker, which has nothing to do, wrote all of an answer that it began. Its
    /// client may not have read it yet.
    fn is_written(&self, id: usize) -> bool {
        let exchange = &self.exchanges[id];
        let client = self.network.connection(self.clients[exchange.client].id);
        let has_all = exchange.attempts.last().is_none_or(|attempt| {
            let link = &self.links[&attempt.link];
            let end = attempt.ended.or(link.peer.end_of(attempt.stream));
            end.is_some_and(|end| self.network.connection(attempt.link).read >= end)
        });
        has_all && !client.cut_short
    }

    /// What may have kept the worker from writing to a client since its last turn began:
    /// whether there was no room left in the socket, and the streams whose frames it was in
    /// the middle of. It writes no answer until one that it drops is over.
    fn obstacles(&self, client: usize) -> (bool, Vec<u32>) {
        let client = &self.clients[client];
        let after = self.network.connection(client.id);
        let before = self.before.get(&client.id);
        let (unsent, written) = before.map_or((0, 0), |view| (view.unsent, view.written));
        let full = unsent + after.written - written >= self.to_clients;
        let views = before.into_iter().chain([&after]);
        // Nothing comes behind the end of its stream, which ends the frame too.
        let views = views.filter(|view| !client.mute || view.unread > 0);
        let frames = views.filter_map(|view| client.peer.frame_at(view.read));
        let frames = frames.map(|(stream, _)| stream);
        (full, frames.filter(|stream| *stream != 0).collect())
    }

    /// A client that takes what comes has the beginning of an answer before it learns that
    /// the rest will not come.
    fn check_beginning(&self, client: usize, stream: u32, id: usize) {
        let exchange = &self.exchanges[id];
        let failed = |excuse: &Excuse| *excuse == Excuse::BackendFailed;
        let (full, frames) = self.obstacles(client);
        let mut behind = exchange.behind.iter().chain(&frames);
        let dropped =
            |frame: &u32| *frame != stream && !self.clients[client].streams.contains_key(frame);
        assert!(
            exchange.got.head.is_some()
                || exchange.crowded
                || full
                || behind.any(dropped)
                || !self.has_head(id)
                || !exchange.excuses.iter().all(failed),
            "client {client} knows nothing of the answer to {id}, which was cut: {exchange:?}"
        );
    }

    /// Whether all that comes from a client behind what the worker had read of it when this
    /// turn began starts another request than the first one that it owes an answer to. Over
    /// HTTP/1.1, that gives no more time to the client to take the answer, nor to the backend
    /// to send it. The worker is done with an answer that it read whole, unless there is no
    /// room for the rest of it.
    fn reads_ahead(&self, client: &Client) -> bool {
        let before = self.before.get(&client.id);
        let (known, full) = before.map_or((0, false), |view| (view.read, view.waits_for_room));
        let mut streams = client.streams.iter();
        let owed = streams.find(|(_, id)| full || !self.is_read(**id));
        let end =
            owed.and_then(|(stream, id)| self.exchanges[*id].whole_at(client.peer.end_of(*stream)));
        client.version == Version::Http1 && end.is_some_and(|end| end <= known)
    }

    /// Whether a backend began to answer.
    fn is_begun(&self, id: usize) -> bool {
        self.exchanges[id].attempts.iter().any(|attempt| {
            let sent = self.links[&attempt.link].sent;
            attempt.heads.first().is_some_and(|head| sent > head.start)
        })
    }

    /// Whether a backend sent its whole answer.
    fn is_answered(&self, id: usize) -> bool {
        self.exchanges[id].attempts.iter().any(|attempt| {
            let link = &self.links[&attempt.link];
            let end = attempt.ended.or(link.peer.end_of(attempt.stream));
            end.is_some_and(|end| link.sent >= end)
        })
    }

    /// Whether the worker has a whole answer, or can read it: its backend may have ended the
    /// connection behind it, but did not reset it.
    fn is_coming(&self, id: usize) -> bool {
        self.exchanges[id].attempts.iter().any(|attempt| {
            let link = &self.links[&attempt.link];
            let end = attempt.ended.or(link.peer.end_of(attempt.stream));
            end.is_some_and(|end| link.sent >= end) && !link.reset
        })
    }

    /// Whether the worker read a whole answer, and nothing that its client did not take
    /// comes before it.
    fn is_in_hand(&self, id: usize) -> bool {
        let exchange = &self.exchanges[id];
        exchange.got.interim == exchange.answer.interim.len() && self.is_read(id)
    }

    /// Whether the worker read the whole answer of a backend.
    fn is_read(&self, id: usize) -> bool {
        let mut attempts = self.exchanges[id].attempts.iter();
        attempts.any(|Attempt { link, stream, .. }| {
            let read = self.network.connection(*link).read;
            let end = self.links[link].peer.end_of(*stream);
            end.is_some_and(|end| read >= end)
        })
    }

    /// The backend ends the connection.
    fn backend_ends(&mut self, id: ConnectionId, ending: Ending) {
        self.link(id).then = None;
        // What was written before reached the backend.
        self.backend_receives(id, usize::MAX);
        if self.links[&id].mute {
            return;
        }
        log!(self, "{id:?} ends, {ending:?}");
        match ending {
            Ending::Fin => self.network.end(id),
            Ending::Reset => self.network.reset(id),
        }
        let link = self.links.get_mut(&id).expect("an accepted connection");
        // Nothing says that the rest of such a body is missing: it is just shorter. A reset
        // does say it (RFC 9112 §8).
        for exchange in link.streams.values().filter(|_| ending == Ending::Fin) {
            let exchange = &mut self.exchanges[*exchange];
            let attempt = exchange.attempts.last_mut().expect("the one it carries");
            if let Some(start) = attempt.endless.filter(|start| link.sent >= *start) {
                attempt.ended = Some(link.sent);
                exchange.answer.body.size = link.sent - start;
            }
        }
        link.reset = ending == Ending::Reset;
        link.dead |= link.reset;
        link.mute = true;
        link.peer.out().clear();
        link.spent.get_or_insert(Spent {
            why: "its backend ended it",
            known_at: None,
        });
        let carried: Vec<usize> = link.streams.values().copied().collect();
        // One may be on its way that the backend cannot name, or that never arrives.
        let started = link.version == Version::Http2
            || link.reset
            || link.peer.is_inside_a_message()
            || !link.known;
        let (version, sent) = (link.version, link.sent);
        if !link.known {
            // It looks like a refusal.
            self.sets_aside(id);
        }
        for request in carried {
            let exchange = &self.exchanges[request];
            let attempt = exchange.attempts.last().expect("the one it carries");
            let untouched = attempt.heads.first().is_none_or(|head| sent <= head.start);
            let kept = attempt.stream > 0 && version == Version::Http1;
            let again = kept && untouched && exchange.can_come_twice() && !exchange.is_given_up();
            if !again && !self.is_answered(request) {
                let excuses = &mut self.exchanges[request].excuses;
                excuses.insert(Excuse::BackendFailed);
            }
        }
        if started {
            self.blame(id);
        }
    }

    /// A connection dies under the requests that are on their way to its backend, which
    /// cannot name them.
    fn blame(&mut self, id: ConnectionId) {
        let link = &self.links[&id];
        let read = self.network.connection(id).read;
        let (client, cluster) = (link.holder(&self.clients, read), link.cluster);
        let kept = link.version == Version::Http1 && link.client.is_some();
        let arrived: BTreeSet<usize> = link.streams.values().copied().collect();
        for id in 0..self.exchanges.len() {
            let exchange = &self.exchanges[id];
            let client = client.is_none_or(|client| exchange.client == client);
            let there = client && exchange.cluster == Some(cluster);
            if !there || exchange.got.whole || self.is_coming(id) {
                continue;
            }
            let exchange = &mut self.exchanges[id];
            exchange.misses += usize::from(!arrived.contains(&id));
            if !kept || !exchange.can_come_twice() {
                exchange.excuses.insert(Excuse::BackendFailed);
            }
        }
    }

    /// The backend looks at no request that comes from now on.
    fn backend_retires(&mut self, id: ConnectionId) {
        let link = self.links.get_mut(&id).expect("an accepted connection");
        if link.version == Version::Http1 || link.mute || link.spoiled.is_some() {
            return;
        }
        log!(self, "{id:?} retires");
        link.peer.go_away(link.last, NO_ERROR);
        link.spoiled = Some((link.peer.written(), "its backend is about to leave"));
        self.finish(id);
    }

    /// Half of the time, the client whose session has this connection asks for something
    /// just before its backend does what it is about to do there: the worker hears of the
    /// request first.
    fn client_asks_first(&mut self, id: ConnectionId) {
        let (client, cluster) = (self.links[&id].client, self.links[&id].cluster);
        let client = client.filter(|client| self.asking_clients().contains(client));
        let asks = !self.interrupts && self.random.random_bool(0.5);
        if let Some(client) = client.filter(|_| asks) {
            self.ask(client, cluster);
            self.client_sends(client, usize::MAX);
        }
    }

    /// A backend that serves nobody speaks.
    fn backend_babbles(&mut self, id: ConnectionId) {
        self.backend_receives(id, usize::MAX);
        let link = self.links.get_mut(&id).expect("an accepted connection");
        let idle = link.streams.is_empty() && link.client.is_some() && !link.mute;
        if idle && link.peer.out().is_empty() && link.peer.babble(BABBLE) {
            log!(self, "{id:?} babbles");
            link.spoiled = Some((link.sent + 1, "its backend spoke out of turn"));
            self.backend_sends(id, usize::MAX);
        }
    }
}

/// Everybody.
impl World {
    /// Whether something waits for the peer of a connection: bytes, or the end of it unless
    /// the peer `knows` that already.
    fn is_reached(&self, id: ConnectionId, knows: bool) -> bool {
        let connection = self.network.connection(id);
        connection.unsent > 0 || (connection.ending.is_some() && !knows)
    }

    /// The clients that have something to send.
    fn speaking_clients(&self) -> Vec<usize> {
        let mut clients = self.present_clients();
        clients.retain(|client| {
            let client = &self.clients[*client];
            !client.mute && client.peer.has_words()
        });
        clients
    }

    /// The clients that something waits for, without those that receive nothing until
    /// everybody cooperates.
    fn reached_clients(&self) -> Vec<usize> {
        let mut clients: Vec<usize> = (0..self.clients.len()).collect();
        clients.retain(|client| {
            let client = &self.clients[*client];
            let knows = client.left || client.ended;
            // Why the worker let it go is known once the turn is over ([`Self::makes_room`]).
            let settled = !self.interrupts || self.network.connection(client.id).held;
            settled && (client.left || client.gulp > 0) && self.is_reached(client.id, knows)
        });
        clients
    }

    /// The connections on which a backend has something to say.
    fn speaking_links(&self) -> Vec<ConnectionId> {
        let mut links = self.live_links();
        links.retain(|link| {
            let link = &self.links[link];
            !link.mute && (link.peer.has_words() || link.then.is_some())
        });
        links
    }

    /// The connections on which something waits for a backend, without those where it
    /// receives nothing until everybody cooperates.
    fn reached_links(&self) -> Vec<ConnectionId> {
        let mut links = self.live_links();
        links.retain(|id| {
            let link = &self.links[id];
            link.gulp > 0 && self.is_reached(*id, link.ended)
        });
        links
    }

    /// Whether `action` would change something.
    fn can(&self, action: Action) -> bool {
        let there = |cluster| backends(cluster).any(|it| !self.removed.contains(&it));
        match action {
            Action::Turn => !self.network.is_quiet(),
            Action::Settle | Action::Rush(_) | Action::Sleep | Action::Route => true,
            Action::Connect => self.present_clients().len() < self.crowd,
            Action::Ask => !self.asking_clients().is_empty(),
            Action::ClientSends => !self.speaking_clients().is_empty(),
            Action::ClientReceives => !self.reached_clients().is_empty(),
            Action::Accept | Action::Refuse => !self.dialed().is_empty(),
            Action::BackendSends => !self.speaking_links().is_empty(),
            Action::BackendReceives => !self.reached_links().is_empty(),
            Action::Next(twist) => !self.twists.contains(&twist),
            Action::ClientLeaves | Action::ClientEnds => !self.present_clients().is_empty(),
            Action::ClientCancels | Action::ClientBreaks => {
                let mut clients = self.present_clients().into_iter();
                clients.any(|client| self.clients[client].version == Version::Http2)
            }
            Action::BackendDies | Action::BackendRetires | Action::BackendBabbles => {
                !self.live_links().is_empty()
            }
            Action::OpenWindow | Action::Chat => self.http2,
            Action::RemoveBackend => (0..CLUSTERS.len()).any(there),
            Action::AddBackend => !self.removed.is_empty(),
            Action::Cap => (0..CLUSTERS.len()).any(there),
        }
    }

    /// A peer does `action`. Those of the worker are in [`Harness::step`].
    fn act(&mut self, action: Action) {
        let clients = self.present_clients();
        let links = self.live_links();
        let size = self.piece();
        match action {
            Action::Turn
            | Action::Settle
            | Action::Rush(_)
            | Action::Connect
            | Action::Sleep
            | Action::RemoveBackend
            | Action::AddBackend
            | Action::Cap => unreachable!("the harness does it"),
            Action::Next(twist) => {
                self.twists.insert(twist);
            }
            Action::Ask => {
                let client = self.pick(&self.asking_clients());
                let count = self.pick(&[1, 1, 1, 1, 3, 12]).expect("a number");
                let cluster = || self.random.random_range(0..CLUSTERS.len());
                // They may all go to the same one.
                let one = cluster();
                let same = self.random.random_bool(0.5).then_some(one);
                let clusters: Vec<_> = (0..count).map(|_| same.unwrap_or_else(cluster)).collect();
                for cluster in clusters {
                    let client = client.filter(|it| self.asking_clients().contains(it));
                    if let Some(client) = client {
                        self.ask(client, cluster);
                    }
                }
            }
            Action::ClientSends => {
                if let Some(client) = self.pick(&self.speaking_clients()) {
                    // Few clients come there with an answer that can still come: each of them stops.
                    let awaits = |world: &World| {
                        world.narrow_answers(client).len() < world.clients[client].streams.len()
                    };
                    match self.dropped_rest(client) {
                        Some(rest) if awaits(self) || self.random.random_bool(0.3) => {
                            self.client_breaks_off(client, rest);
                        }
                        _ => {
                            let it = &self.clients[client];
                            let next = it.peer.frame_at(it.sent + 1).map_or(0, |(_, rest)| rest);
                            // It may stop inside a frame.
                            let size = match next > 0 && self.random.random_bool(0.3) {
                                true => self.random.random_range(1..next + 1),
                                false => size,
                            };
                            self.client_sends(client, size);
                        }
                    }
                }
            }
            Action::ClientReceives => match self.pick(&self.reached_clients()) {
                Some(client) if self.clients[client].left => {
                    self.nobody_receives(client);
                }
                Some(client) => {
                    let size = size.min(self.clients[client].gulp);
                    self.client_receives(client, size);
                }
                None => {}
            },
            Action::ClientLeaves | Action::BackendDies => {
                let ending = match self.random.random_bool(0.5) {
                    true => Ending::Fin,
                    false => Ending::Reset,
                };
                if action == Action::ClientLeaves {
                    if let Some(client) = self.pick(&clients) {
                        // In the middle of what it was saying, more often than not.
                        self.client_sends(client, size);
                        self.client_leaves(client, ending);
                    }
                } else {
                    // One that waits for a request may well get it at the same time.
                    let kept = links.iter().filter(|id| self.links[id].streams.is_empty());
                    let kept: Vec<ConnectionId> = kept.copied().collect();
                    let links = if self.random.random_bool(0.5) {
                        kept
                    } else {
                        links
                    };
                    if let Some(link) = self.pick(&links) {
                        self.client_asks_first(link);
                        self.backend_ends(link, ending);
                    }
                }
            }
            Action::ClientEnds => {
                if let Some(client) = self.pick(&clients) {
                    self.client_ends(client);
                }
            }
            Action::ClientCancels => {
                if let Some(client) = self.pick(&clients) {
                    self.client_cancels(client);
                }
            }
            Action::ClientBreaks => {
                if let Some(client) = self.pick(&clients) {
                    self.client_breaks(client);
                }
            }
            Action::Accept => {
                if let Some(id) = self.pick(&self.dialed()) {
                    self.answer_dial(id);
                }
            }
            Action::Refuse => {
                if let Some(id) = self.pick(&self.dialed()) {
                    self.refuse(id);
                }
            }
            Action::BackendSends => {
                if let Some(link) = self.pick(&self.speaking_links()) {
                    self.backend_sends(link, size);
                }
            }
            Action::BackendReceives => {
                if let Some(link) = self.pick(&self.reached_links()) {
                    let size = size.min(self.links[&link].gulp);
                    self.backend_receives(link, size);
                }
            }
            Action::BackendRetires => {
                if let Some(link) = self.pick(&links) {
                    self.backend_retires(link);
                }
            }
            Action::BackendBabbles => {
                if let Some(link) = self.pick(&links) {
                    self.client_asks_first(link);
                    self.backend_babbles(link);
                }
            }
            Action::Route => {
                let every: Vec<SocketAddr> = (0..CLUSTERS.len()).flat_map(backends).collect();
                if let Some(backend) = self.pick(&every) {
                    self.route(backend);
                }
            }
            Action::OpenWindow | Action::Chat => {
                let words = [
                    Chat::Ping,
                    Chat::Window(self.pick(&[0, 100, 65_535]).expect("a size")),
                    Chat::TableSize(self.pick(&[0, 100, 4096]).expect("a size")),
                    Chat::Streams(self.pick(&[0, 1, 3, 100]).expect("a limit")),
                ];
                let words = self.pick(&words).expect("something to say");
                let size = self.pick(&[1, 100, 65_535, 1 << 20]).expect("a size");
                let random = self.random.clone();
                let one = |streams: &BTreeMap<u32, usize>| {
                    let open: Vec<u32> = [0].into_iter().chain(streams.keys().copied()).collect();
                    open[random.random_range(0..open.len())]
                };
                let (peer, stream) = match self.random.random_bool(0.5) {
                    true => match self.pick(&clients) {
                        Some(client) => {
                            let client = &mut self.clients[client];
                            (&mut client.peer, one(&client.streams))
                        }
                        None => return,
                    },
                    false => match self.pick(&links) {
                        Some(link) => {
                            let link = self.link(link);
                            (&mut link.peer, one(&link.streams))
                        }
                        None => return,
                    },
                };
                match action {
                    Action::Chat => peer.chat(words),
                    _ => peer.open_window(stream, size),
                };
            }
        }
    }

    /// The worker makes a call, and the peers may move first.
    fn interrupt(&mut self) {
        if self.calm || !self.random.random_bool(self.haste) {
            return;
        }
        let rare = [
            Action::ClientLeaves,
            Action::ClientEnds,
            Action::BackendDies,
            Action::BackendRetires,
        ];
        let action = match self.random.random_bool(0.03) {
            true => self.pick(&rare),
            false => self.pick(self.moves),
        };
        if let Some(action) = action.filter(|action| self.swarm.is_enabled(*action)) {
            log!(self, "meanwhile, {action:?}");
            self.interrupts = true;
            self.notice_caps();
            self.act(action);
            self.interrupts = false;
            assert_reachable!("the peers move while the worker works");
        }
    }

    /// The worker is told to stop. It owes an answer to the requests that it holds, and to
    /// the first one of each client whose connection is opening. It tells its HTTP/2 clients
    /// which ones that is.
    fn stops(&mut self) {
        log!(self, "the worker stops");
        self.stopping = Some(Duration::ZERO);
        for number in 0..self.clients.len() {
            self.clients[number].opening = !self.has_asked(number);
        }
        let held = self.read_heads();
        for number in 0..self.clients.len() {
            if self.may_ask(number) {
                // The answer to one that it holds may have left.
                let streams = self.clients[number].streams.values();
                for id in streams.filter(|id| !held.contains(id)) {
                    self.exchanges[*id].is_last = true;
                }
                continue;
            }
            if !self.learns_its_last(number) {
                for id in self.clients[number].streams.values().skip(1) {
                    self.exchanges[*id].excuses.insert(Excuse::Stopping);
                }
            }
            self.dismiss(number);
        }
    }

    /// Unless a worker that stops still has to wait for the first request of a client, it may
    /// look at none that it has not read yet.
    fn dismiss(&mut self, number: usize) {
        // This is for another rule to say.
        if self.drains(number) {
            return;
        }
        if self.is_awaited(number) {
            return;
        }
        if !self.has_asked(number) {
            let client = &mut self.clients[number];
            let in_vain = !client.dismissed && !client.spared.is_zero();
            assert_sometimes!(in_vain, "a worker that stops waits for a client in vain");
            client.dismissed = true;
        }
        let client = &self.clients[number];
        if !self.speaks_http2(client) {
            let held = self.read_heads();
            for id in client.streams.values().filter(|id| !held.contains(id)) {
                self.exchanges[*id].excuses.insert(Excuse::Stopping);
            }
        }
    }

    /// The worker had its first turn since it was told to stop. The answers that it began by
    /// then did not say that the connection closes.
    fn hears_of_the_stop(&mut self) {
        if self.stopping.is_none() || self.heard_of_the_stop {
            return;
        }
        self.heard_of_the_stop = true;
        for (id, link) in &mut self.links {
            link.read_before_stop = self.network.connection(*id).read;
        }
        for id in 0..self.exchanges.len() {
            let exchange = &self.exchanges[id];
            let client = self.network.connection(self.clients[exchange.client].id);
            let was_read = exchange.head.end <= client.read;
            let has_begun = exchange.got.head.is_some() || self.has_read_head(id);
            let exchange = &mut self.exchanges[id];
            (exchange.begun_before_stop, exchange.read_before_stop) = (has_begun, was_read);
        }
    }

    /// In its last turn the worker closed the sessions of `evicted` clients to make room,
    /// and let `refused` others go that it had no room for.
    fn makes_room(&mut self, evicted: usize, refused: usize) {
        let before = Rc::clone(&self.before);
        let mut gone: Vec<usize> = (0..self.clients.len()).collect();
        gone.retain(|client| {
            let id = self.clients[*client].id;
            before.get(&id).is_some_and(|view| view.held) && !self.network.connection(id).held
        });
        let work = |client: &usize| {
            let view = self.network.connection(self.clients[*client].id);
            (view.read, view.written)
        };
        let unheard = |client: &usize| work(client) == (0, 0);
        // Those that said something make room only where the worker may close them for that.
        // One that said nothing does at any time, even while it is told that it was too slow,
        // and so does one between two requests that a worker left open when it stopped.
        // It has had nothing of a further request.
        let left = |client: &usize| self.has_had_all(*client);
        let silent = |client: &usize| match self.stopping {
            Some(_) => left(client) || unheard(client),
            None => self.limits.evicts || work(client).0 == 0,
        };
        let count = |makes_room: &dyn Fn(&usize) -> bool| {
            gone.iter().filter(|client| makes_room(client)).count()
        };
        assert!(
            count(&silent) >= evicted + refused && count(&unheard) >= refused,
            "{evicted} sessions and {refused} connections make room, not {gone:?}"
        );
        let left = count(&left);
        // Those go when their time is over, a little before or behind it. Until then they may
        // make room, once.
        let has_time = |since| since <= self.drain() + TICK * 2 && !self.drain().is_zero();
        let in_time = self.lacked.is_none() && self.stopping.is_some_and(has_time);
        assert_sometimes!(evicted > 0, "a session is closed to make room");
        assert_sometimes!(refused > 0, "a client finds no room");
        // The one that lacks a buffer may have been between two requests itself, and have begun
        // the next one. Unless that one is whole, it goes with the others at the end of the
        // turn, and the worker does not count it.
        let uncounted = |client: &usize| {
            self.goes_idle(*client) && self.gives_time() && !self.clients[*client].silent
        };
        let ends_the_grace = self.stopping.is_some() && evicted > 0 || gone.iter().any(uncounted);
        if evicted == 0 {
            gone.retain(|client| refused > 0 && unheard(client) || uncounted(client));
        }
        for number in gone {
            log!(self, "client {number} makes room");
            let client = &mut self.clients[number];
            (client.evicted, client.closing) = (true, true);
            for id in client.streams.values() {
                self.exchanges[*id].excuses.insert(Excuse::Evicted);
            }
        }
        if ends_the_grace {
            assert!(
                in_time,
                "it leaves nobody open any more, {:?} after the stop",
                self.stopping
            );
            self.ends_the_grace(left, evicted);
        }
    }

    /// A worker that stops made room for somebody: it closed those that it had left open
    /// between two requests, all of them and nobody else. Of those that went, `left` were.
    fn ends_the_grace(&mut self, left: usize, evicted: usize) {
        log!(self, "{left} clients {ENDS_THE_GRACE}");
        // One more may have run out of time, or have had its answer, in the same turn.
        assert!(
            left >= evicted,
            "{evicted} sessions, but {left} waited for another request"
        );
        let ids = self.clients.iter().map(|client| client.id);
        let was_held = |id: &ConnectionId| self.before.get(id).is_some_and(|view| view.held);
        let present = ids.filter(|id| was_held(id) || self.network.connection(*id).held);
        assert!(
            self.limits.buffers < ENOUGH_BUFFERS || present.count() > self.limits.connections,
            "the worker had room for everybody"
        );
        let drains = (0..self.clients.len()).filter(|number| self.drains(*number));
        let drains: Vec<usize> = drains.collect();
        self.lacked = self.stopping;
        for number in drains {
            assert!(
                !self.is_idle(number),
                "client {number} keeps its buffers, and another one lacked some"
            );
            self.loses_its_time(number);
        }
        assert_sometimes!(
            true,
            "a worker that stops closes its idle clients to make room"
        );
    }

    /// The time of a client for another request is over.
    fn loses_its_time(&mut self, number: usize) {
        let client = &self.clients[number];
        let view = self.network.connection(client.id);
        // An answer that is under way when the time is over ends the connection. When
        // it began before the stop, nothing told the client, who can have asked for
        // something behind it.
        let under_way = client.streams.values().next();
        let is_unannounced = under_way
            .is_some_and(|id| self.exchanges[*id].begun_before_stop && !self.is_written(*id));
        for (place, id) in client.streams.values().enumerate() {
            let exchange = &mut self.exchanges[*id];
            // What is there by now is read.
            let has_come = exchange.head.end <= view.read + view.unread;
            if !has_come {
                exchange.excuses.insert(Excuse::Stopping);
            } else if place > 0 && is_unannounced {
                exchange.excuses.insert(Excuse::Outlived);
            }
        }
    }

    /// How soon the worker may give up on somebody that does nothing.
    fn shortest_timeout(&self) -> Duration {
        let config = &self.config;
        let timeout = [
            config.front_timeout,
            config.back_timeout,
            config.request_timeout,
            config.connect_timeout,
        ];
        let shortest = timeout.into_iter().min().expect("four of them");
        Duration::from_secs(shortest.into()) - TICK
    }

    /// How long the worker keeps an HTTP/2 stream behind a shut window
    /// (`h2_stream_idle_timeout_seconds`).
    fn stream_timeout(&self) -> Duration {
        let own = self.config.h2_stream_idle_timeout_seconds;
        Duration::from_secs(own.unwrap_or(self.config.back_timeout.max(30)).into())
    }

    fn time_passes(&mut self, time: Duration) {
        // How much of that time the settings of the worker waited to be acknowledged.
        let unsettled = |peer: &dyn Endpoint, view: &ConnectionView, time: Duration| {
            let settled = peer.settled_at().is_some_and(|at| at <= view.read);
            let waits = view.held && view.written > 0 && !settled;
            if waits { time } else { Duration::ZERO }
        };
        let silence = self.shortest_timeout();
        for id in self.dialed() {
            *self.dialing.entry(id).or_default() += time;
        }
        let gave_time = self.gives_time();
        if let Some(stopping) = &mut self.stopping {
            *stopping += time;
            for number in 0..self.clients.len() {
                if !self.clients[number].dismissed && !self.has_asked(number) {
                    self.clients[number].spared += time;
                }
                // HTTP/2 clients do not get longer than that.
                let client = &self.clients[number];
                if client.version == Version::Http2 && self.is_out_of_time(number) {
                    for id in client.streams.values() {
                        self.exchanges[*id].excuses.insert(Excuse::Stopping);
                    }
                }
            }
        }
        if gave_time && !self.gives_time() {
            let drains = (0..self.clients.len()).filter(|number| self.drains(*number));
            for number in drains.collect::<Vec<_>>() {
                self.loses_its_time(number);
            }
        }
        // Once the worker has closed a connection, no time that passes explains why.
        let served = self.clients.iter().map(|client| self.is_served(client.id));
        let served: Vec<bool> = served.collect();
        for exchange in &mut self.exchanges {
            if served[exchange.client] {
                exchange.quiet += time;
                exchange.asked += time;
                exchange.answered += time;
                exchange.still += time;
            }
        }
        for client in &self.clients {
            let view = self.network.connection(client.id);
            // An opening that came, and that the worker does not read, is no fault of the
            // client.
            let come = view.read + view.unread;
            for (stream, id) in client
                .streams
                .iter()
                .filter(|_| view.held && !view.is_outside())
            {
                if let Some((shut, _)) = &mut self.exchanges[*id].shut
                    && client.window(*stream, come) == 0
                {
                    *shut += time;
                }
            }
        }
        for (number, client) in self.clients.iter_mut().enumerate() {
            let view = self.network.connection(client.id);
            if !view.held || view.is_outside() {
                continue;
            }
            client.work.time_passes(time);
            client.age += time;
            if self.stopping.is_some() && view.send_ended && view.unread == 0 {
                client.lingered += time;
            }
            client.silent |= client.idle(number, &self.exchanges) >= silence;
            client.unsettled += unsettled(&*client.peer, &view, time);
            if let Some(broken) = client.broken.as_mut().filter(|it| it.at <= view.read) {
                broken.age += time;
            }

            // The first head is due from the start of the connection, a later one from its
            // first byte. No other byte gives it more time.
            let awaited = client.streams.values().next().copied();
            let read = view.read;
            let first = client.next == client.streams.len() as u32;
            let head = awaited.filter(|_| !first);
            let oldest = awaited.map(|id| &mut self.exchanges[id]);
            let due = client.version == Version::Http1
                && oldest.as_ref().map_or(first, |exchange| {
                    read < exchange.head.end && (first || read > exchange.head.start)
                });
            let (waited, before) = client.late;
            let waited = if head == before {
                waited
            } else {
                Duration::ZERO
            };
            let waited = if due { waited + time } else { Duration::ZERO };
            client.late = (waited, head);
            if waited + TICK >= Duration::from_secs(self.config.request_timeout.into()) {
                client.silent = true;
                if let Some(exchange) = oldest {
                    exchange.excuses.insert(Excuse::Silence);
                }
            }
        }
        if self.stopping.is_some() {
            for number in (0..self.clients.len()).filter(|number| served[*number]) {
                self.dismiss(number);
            }
        }
        for (id, link) in &mut self.links {
            link.work.time_passes(time);
            link.still += time;
            // The session of a client that is slow to take its answer keeps the connection,
            // and so does that of a client that left and takes nothing any more, or that
            // gave up on its answer and did not get to say so. So does any session once the
            // worker stops: its connections end with it.
            let client = link.client.map(|client| &self.clients[client]);
            let waits = client.is_some_and(|client| {
                let view = self.network.connection(client.id);
                let unsaid = client.dropped.values().any(|(_, at)| view.read < *at);
                let keeps = client.left || unsaid || self.stopping.is_some();
                !client.streams.is_empty() || keeps && view.held
            });
            let view = self.network.connection(*id);
            // What the backend has yet to read may be the request of another client.
            let unheard = view.unsent > 0;
            // A session keeps one that stopped in the middle of a frame, until the rest comes.
            let is_cut = link.peer.frame_at(view.read).is_some();
            link.rested = match link.is_at_rest() && !waits && !unheard && !is_cut {
                true => link.rested + time,
                false => Duration::ZERO,
            };
            link.unsettled += unsettled(&*link.peer, &self.network.connection(*id), time);
        }
        for id in self.live_links() {
            if is_lapsed(self.links[&id].unsettled) {
                self.blame(id);
            }
        }
        // The longest that a backend stays aside after a refusal.
        self.refusals.retain(|backend, since| {
            *since = match self.lost.contains(backend) {
                true => Duration::ZERO,
                false => *since + time,
            };
            *since < Duration::from_secs(64)
        });
        // Nor does what an HTTP/2 client says of a request that the worker refused.
        let mut still = vec![Duration::MAX; self.clients.len()];
        for exchange in &self.exchanges {
            if !exchange.attempts.is_empty() {
                still[exchange.client] = still[exchange.client].min(exchange.still);
            }
        }
        let moved = |it: &Exchange| it.quiet.max(it.still.min(still[it.client]));
        // The worker knows nothing of the requests behind what it read of an HTTP/2 client.
        // They go with the connection, once all the others have gone silent.
        let reads = self
            .clients
            .iter()
            .map(|client| self.network.connection(client.id).read);
        let reads: Vec<usize> = reads.collect();
        let mut known: Vec<Duration> = self.clients.iter().map(|client| client.age).collect();
        for it in &self.exchanges {
            if it.head.end <= reads[it.client] {
                known[it.client] = known[it.client].min(moved(it));
            }
        }
        // A request may be on its way to a backend that reads no further. It has the time of
        // that connection since the worker read it, whatever else the client sends.
        let unread = self.links.iter().filter(|(id, link)| {
            let view = self.network.connection(**id);
            view.unsent > 0 && link.is_free(&self.clients, view.read)
        });
        let unread: Vec<(usize, Duration)> = unread
            .map(|(_, link)| (link.cluster, link.idle()))
            .collect();
        // A connection to a backend is given up on at its own time, whoever waits for it.
        let connect_timeout = Duration::from_secs(self.config.connect_timeout.into());
        let overdue = self.dialing.iter();
        let overdue = overdue.filter(|(_, waited)| **waited + TICK >= connect_timeout);
        let overdue: BTreeSet<usize> = overdue
            .map(|(id, _)| cluster_of(self.network.connection(*id).peer))
            .collect();
        for id in 0..self.exchanges.len() {
            let exchange = &self.exchanges[id];
            let client = &self.clients[exchange.client];
            if !self.is_served(client.id) {
                continue;
            }
            let dialed = exchange.cluster.is_some_and(|it| overdue.contains(&it));
            let moved = match exchange.head.end <= reads[exchange.client] {
                true => moved(exchange),
                false => known[exchange.client],
            };
            let on_their_way = unread
                .iter()
                .filter(|(it, _)| exchange.cluster == Some(*it));
            let on_their_way = on_their_way.map(|(_, idle)| exchange.asked.min(*idle));
            let links = self.links.values();
            let quiet = links
                .filter(|link| link.client.is_none_or(|client| client == exchange.client))
                .filter(|link| !link.is_at_rest())
                .map(Link::idle)
                .chain(on_their_way)
                .chain([client.work.quiet])
                .chain((client.version == Version::Http2).then_some(moved))
                .max();
            if !exchange.got.whole && (dialed || quiet >= Some(silence)) {
                let in_hand = self.is_in_hand(id);
                let exchange = &mut self.exchanges[id];
                exchange.in_hand |= exchange.excuses.insert(Excuse::Silence) && in_hand;
            }
        }
    }

    /// What the worker had to end by now.
    fn check_deadlines(&self) {
        let over = |waited, limit| waited > limit + TICK * 2;
        let connect_timeout = Duration::from_secs(self.config.connect_timeout.into());
        for (id, waited) in &self.dialing {
            assert!(
                !over(*waited, connect_timeout),
                "{id:?} is not given up after {waited:?}"
            );
        }
        let back_timeout = Duration::from_secs(self.config.back_timeout.into());
        for (id, link) in &self.links {
            assert!(
                !over(link.rested, back_timeout + LONGEST_TURN)
                    || !self.network.connection(*id).held,
                "{id:?} is at rest for {:?}",
                link.rested
            );
        }
        let request_timeout = Duration::from_secs(self.config.request_timeout.into());
        for (number, client) in self.clients.iter().enumerate() {
            let connection = self.network.connection(client.id);
            // The worker has yet to see that a client broke its connection.
            if !connection.held || connection.error.is_some() {
                continue;
            }
            // The answer that says so may have no room to leave, or no end but the one of
            // the connection. Behind it, the worker waits for the client to leave.
            let mut streams = client.streams.values();
            let awaited = streams.next().map(|id| &self.exchanges[*id]);
            let answered = awaited.is_some_and(|exchange| exchange.got.head.is_some());
            assert!(
                !over(client.late.0, request_timeout)
                    || connection.unsent > 0
                    || answered
                    || client.ended,
                "client {number} never ends its request, and stays after {:?}",
                client.late.0
            );
            let Some(stopping) = self.stopping else {
                continue;
            };
            // It waits for a first request, and only then for the end of the answers.
            let patience = match client.opening {
                true => PATIENCE,
                false => Duration::ZERO,
            };
            let asks_nothing = !self.has_asked(number) && !connection.is_outside();
            let is_told = answered || client.ended || connection.send_ended;
            if asks_nothing && !is_told && connection.unsent == 0 {
                let (silence, most) = match (connection.read, connection.unread) {
                    (0, 0) => (client.age, FIRST_WORD),
                    // It looked at the first bytes, and the model does not know when they came.
                    (0, _) => (Duration::ZERO, PATIENCE),
                    _ => (client.work.quiet, PATIENCE),
                };
                let waits_too_long = over(silence, most) && over(stopping, Duration::ZERO);
                assert!(
                    !over(stopping, patience) && !waits_too_long,
                    "client {number} asks for nothing, and the worker that stops waits"
                );
            }
            match client.version {
                Version::Http2 => assert!(
                    !over(stopping, patience + GRACE),
                    "client {number} stays when the worker stops"
                ),
                Version::Http1 if client.ended => {
                    client.check_linger(number);
                    assert!(
                        !over(client.lingered, request_timeout),
                        "client {number} never ends its request, and the worker waits"
                    );
                }
                Version::Http1 => assert!(
                    !over(stopping, self.drain()) || !self.is_idle(number),
                    "client {number} asks for nothing, and stays {stopping:?} after the stop"
                ),
            }
        }
    }

    /// Whether an answer waits behind another one that cannot leave, or for the end of a
    /// request that never comes, or for a body that is not there. Only a timeout ends that.
    // FIXME the worker reads nothing more of a connection once one stream has more than
    // its buffer holds, so what lets the bytes of that buffer leave may be stuck behind, on
    // both sides at once. RFC 9113 §5.2.2 warns of that very case.
    fn is_jammed(&self) -> bool {
        let unread = |id| self.network.connection(id).unread > 0;
        // The worker does not wait for that end, but a backend that speaks HTTP/2 does.
        let mut unended = self.exchanges.iter().filter(|exchange| exchange.unended);
        let endless = unended.any(|exchange| {
            let cluster = exchange.cluster.map(|it| self.versions[it]);
            cluster == Some(Version::Http2)
                && self
                    .network
                    .connection(self.clients[exchange.client].id)
                    .held
        });
        // Behind a backend that babbled, a request gets the answer to the one before: if
        // that is a HEAD, the worker waits for the body that its head announces.
        let misled = self.clients.iter().any(|client| {
            let mut waiting = client.streams.values().map(|id| &self.exchanges[*id]);
            waiting.any(|it| it.excuses.contains(&Excuse::Babble) && it.got.head > Some(0))
                && self.network.connection(client.id).held
        });
        endless
            || misled
            || self.links.iter().any(|(id, link)| {
                let Some(client) = link.client.map(|client| &self.clients[client]) else {
                    return false;
                };
                // It ended its stream, and can open no window any more.
                let mut exchanges = client.streams.values().map(|id| &self.exchanges[*id]);
                let shut = exchanges.any(|it| it.excuses.contains(&Excuse::ClientLeft));
                let gone = (client.mute && shut) || (client.left && !client.owed.is_empty());
                link.version == Version::Http2
                    && client.version == Version::Http2
                    && unread(*id)
                    && (unread(client.id) || gone)
            })
    }

    fn everybody_leaves(&mut self) {
        for client in 0..self.clients.len() {
            if !self.clients[client].left {
                self.client_leaves(client, Ending::Fin);
            }
        }
    }

    /// Everybody does all they can. The answer says whether something moved.
    fn cooperate(&mut self) -> bool {
        const ENOUGH: u32 = 100_000;
        for number in 0..self.clients.len() {
            let held: Vec<u32> = self.clients[number].held.keys().copied().collect();
            for stream in held {
                self.release_body(number, stream);
            }
            let client = &mut self.clients[number];
            client.peer.open_window(0, ENOUGH);
            for stream in client.streams.keys() {
                client.peer.open_window(*stream, ENOUGH);
            }
        }
        let clients_moved = self.rush(Side::Clients, true);
        for id in self.live_links() {
            let link = self.link(id);
            link.peer.open_window(0, ENOUGH);
            for stream in link.streams.keys() {
                link.peer.open_window(*stream, ENOUGH);
            }
        }
        self.rush(Side::Backends, true) || clients_moved
    }

    /// The peers of one side send and receive. Those that receive nothing until everybody
    /// cooperates do so only when `all` do. The answer says whether something moved.
    fn rush(&mut self, side: Side, all: bool) -> bool {
        let mut moved = false;
        if side == Side::Backends {
            for id in self.dialed() {
                self.answer_dial(id);
                moved = true;
            }
            for id in self.live_links() {
                let receives = all || self.links[&id].gulp > 0;
                moved |= receives && self.backend_receives(id, usize::MAX);
                moved |= !self.links[&id].dead && self.backend_sends(id, usize::MAX);
            }
            return moved;
        }
        for number in 0..self.clients.len() {
            if self.clients[number].left {
                moved |= self.nobody_receives(number);
                continue;
            }
            moved |= self.client_sends(number, usize::MAX);
            let receives = all || self.clients[number].gulp > 0;
            moved |= receives && self.client_receives(number, usize::MAX);
            // It goes once it sees the end. An HTTP/2 client that is told to go does as
            // well, once it has all its answers.
            let client = &self.clients[number];
            let told = client.told.is_some_and(|last| last != EVERY_STREAM);
            if !client.left && (client.ended || (told && client.streams.is_empty())) {
                self.client_leaves(number, Ending::Fin);
                moved = true;
            }
        }
        moved
    }

    /// Whether the worker waits for the end of an answer that an HTTP/1.1 client has whole.
    /// One without a body ends with its head there, but an HTTP/2 backend says apart that it
    /// is done, and can send trailers before.
    fn awaits_an_end(&self, number: usize) -> bool {
        let mut exchanges = self.exchanges.iter().rev();
        let last = exchanges.find(|exchange| exchange.client == number && exchange.got.whole);
        // Not behind a page of the worker.
        let last = last.filter(|exchange| exchange.got.head == Some(0));
        let Some(attempt) = last.and_then(|exchange| exchange.attempts.last()) else {
            return false;
        };
        let connection = self.network.connection(attempt.link);
        let link = &self.links[&attempt.link];
        let end = attempt.ended.or(link.peer.end_of(attempt.stream));
        self.clients[number].version == Version::Http1
            && link.version == Version::Http2
            && connection.held
            && end.is_none_or(|end| connection.read < end)
    }

    /// Whether a request fills the buffer of an HTTP/1.1 client: no backend has any of it yet,
    /// or the one that does takes no more. The worker has no room to read more, so it does not
    /// know that nothing follows.
    fn has_no_room(&self, number: usize) -> bool {
        let client = &self.clients[number];
        let read = self.network.connection(client.id).read;
        let is_full = |it: &Exchange| match it.attempts.last() {
            Some(attempt) => self.network.connection(attempt.link).waits_for_room,
            None => it.is_long(Place::Request) || read >= it.head.start + self.limits.buffer_size,
        };
        let mut its = self.exchanges.iter().filter(|it| it.client == number);
        client.version == Version::Http1 && its.any(|it| !it.got.whole && is_full(it))
    }

    /// A client that ended its stream, and waits for nothing that can still come, must see
    /// the end of its connection. Nothing else happens on it. The worker keeps nothing for
    /// one that went away either.
    fn check_ends(&self) {
        for (number, client) in self.clients.iter().enumerate() {
            let connection = self.network.connection(client.id);
            if connection.is_outside() {
                continue;
            }
            let ends = client.awaits();
            let ends = ends.map(|(it, id)| self.exchanges[id].whole_at(client.peer.end_of(it)));
            let mut whole = ends.flatten().filter(|end| *end <= client.sent);
            let full = self.has_no_room(number);
            let awaits = self.awaits_an_end(number);
            let waits = connection.unread > 0 || whole.next().is_some() || awaits || full;
            assert!(
                !client.mute || client.ended || client.left || waits,
                "client {number} ended its stream, and waits for the end of the connection"
            );
            let gone = client.left && connection.unread == 0 && client.owed.is_empty();
            // One that closes its connection looks like one that only ended its stream.
            let looks_there = awaits && connection.phase == Phase::Established;
            assert!(
                !gone || !connection.held || full || looks_there,
                "client {number} went away, nobody owes it anything, and its session stays"
            );
        }
    }
}

/// The worker and the world around it.
struct Harness {
    worker: Worker,
    world: Rc<RefCell<World>>,
    /// The sessions that the worker closed to make room, and the connections that it let
    /// go for want of it: see [`MAKES_ROOM`].
    made_room: [i64; 3],
}

/// The counters of the sessions closed to make room, then those of the connections let go.
const MAKES_ROOM: [&str; 3] = [
    "sessions.evicted",
    "listener.connection_capped",
    "accept_queue.timeout",
];

impl Harness {
    fn new(ctx: &SimContext, run: Run, logged: bool) -> Self {
        let random = SimRandomProvider::new();
        let pick = |choices: &[usize]| choices[random.random_range(0..choices.len())];
        // One seed in two has no timeout that comes before a worker is done stopping.
        let shortest = pick(&[0, 1, 2, 3]);
        let seconds = || u32::try_from(pick(&[1, 5, 10, 60][shortest..])).expect("a small number");
        let address = SocketAddress::new_v4(192, 0, 2, 1, 80);
        let mut config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("a valid listener");
        config.front_timeout = seconds();
        config.back_timeout = seconds();
        config.request_timeout = seconds();
        config.connect_timeout = seconds();
        let drains = [None, None, Some(0), Some(2), Some(8)];
        config.drain_timeout_seconds = drains[random.random_range(0..drains.len())];

        let sizes = [200, 3000, 20_000, 200_000];
        let congested = random.random_bool(0.25);
        let (to_backends, received) = (pick(&sizes), pick(&sizes));
        let to_clients = pick(match congested {
            true => &[200, 200, 3000, 20_000],
            false => &sizes,
        });
        let network = SimNetwork::new(to_backends, received);
        // A buffer of a worker that speaks HTTP/2 holds a whole frame.
        let http2 = random.random_bool(0.9);
        // Or it speaks it to its backends only, and then takes the buffers of a client
        // before its first word.
        config.h2c_prior_knowledge = Some(http2 && random.random_bool(0.8));
        let version = || match http2 && random.random_bool(0.5) {
            true => Version::Http2,
            false => Version::Http1,
        };
        let versions = CLUSTERS.map(|_| version());
        let streams = CLUSTERS.map(|_| pick(&[1, 3, 100]) as u32);
        let limits = Limits {
            buffers: pick(&[8, ENOUGH_BUFFERS, ENOUGH_BUFFERS, ENOUGH_BUFFERS]),
            // Of which the pool makes no more.
            buffer_size: if http2 { 16_400 } else { 4096 },
            connections: pick(&[4, 50, 50, 50]),
            evicts: random.random_bool(0.5),
            connections_per_ip: pick(&[0, 0, 1, 2]) as u64,
        };
        let seed = current_sim_seed();
        let worker = Worker::new(network.clone(), config.clone(), limits.clone(), seed);
        // An empty value hides the field.
        let edits = [(ADDED, "sozu"), (HIDDEN, "")].into_iter();
        let edits = edits.map(|(name, value)| Header {
            position: HeaderPosition::Both.into(),
            key: name.to_owned(),
            val: value.to_owned(),
        });
        for (cluster, (host, _)) in CLUSTERS.into_iter().enumerate() {
            worker.add_cluster(Cluster {
                cluster_id: host.to_owned(),
                http2: Some(versions[cluster] == Version::Http2),
                ..Default::default()
            });
            worker.add_frontend(RequestHttpFrontend {
                cluster_id: Some(host.to_owned()),
                address,
                hostname: host.to_owned(),
                path: PathRule::prefix(String::from("/")),
                position: RulePosition::Tree.into(),
                headers: edits.clone().filter(|_| cluster == EDITED).collect(),
                ..Default::default()
            });
            for backend in backends(cluster) {
                worker.add_backend(host, &backend.to_string(), backend);
            }
        }
        let swarm = match run.swarm {
            true => SwarmConfig::draw(ctx, seed),
            false => SwarmConfig::full(),
        };
        let mut world = World {
            network: network.clone(),
            random: random.clone(),
            config,
            http2,
            versions,
            streams,
            to_clients,
            largest: (to_backends.min(to_clients).min(received) * 20).clamp(20_000, 1_000_000),
            slowness: [0.0, 0.0, 0.2, 0.5][random.random_range(0..4)],
            congested,
            crowd: pick(&[1, 2, 6, 50]),
            shyness: [0.0, 0.0, 0.3, 0.6][random.random_range(0..4)],
            twists: BTreeSet::new(),
            exchanges: Vec::new(),
            clients: Vec::new(),
            links: BTreeMap::new(),
            before: Rc::default(),
            in_use: BTreeMap::new(),
            interrupts: false,
            dialing: BTreeMap::new(),
            refusals: BTreeMap::new(),
            limits: limits.clone(),
            down: BTreeSet::new(),
            lost: BTreeSet::new(),
            removed: BTreeSet::new(),
            caps: BTreeMap::new(),
            retired: BTreeMap::new(),
            silent_holders: BTreeSet::new(),
            hoarding: false,
            stopping: None,
            lacked: None,
            heard_of_the_stop: false,
            swarm,
            haste: [0.0, 0.0, 0.05, 0.3][random.random_range(0..4)],
            moves: [&MOVES[..], &MOVES[..1], &MOVES[..2]][random.random_range(0..3)],
            calm: false,
            log: Vec::new(),
            logged,
            verbose: run.verbose,
        };
        log!(
            world,
            "timeouts: front {}s, back {}s, request {}s, connect {}s, drain {:?}; {limits:?}",
            world.config.front_timeout,
            world.config.back_timeout,
            world.config.request_timeout,
            world.config.connect_timeout,
            world.drain(),
        );
        let world = Rc::new(RefCell::new(world));
        let peers = Rc::downgrade(&world);
        network.meanwhile(move |_| {
            if let Some(peers) = peers.upgrade() {
                peers.borrow_mut().interrupt();
            }
        });
        Harness {
            worker,
            world,
            made_room: [0; 3],
        }
    }

    fn step(&mut self, ctx: &SimContext) {
        let world = self.world.borrow();
        let mut draws = (0..20).map(|_| world.swarm.pick(ctx));
        let action = draws.find(|action| world.can(*action));
        let action = action.unwrap_or(Action::Turn);
        drop(world);
        match action {
            Action::Turn => {
                self.turn();
            }
            Action::Settle => self.settle(),
            Action::Rush(side) => self.rush(side),
            Action::Connect => self.connect(ctx),
            Action::Sleep => {
                let time = match ctx.random().random_range(0..4) {
                    0 => Duration::from_millis(ctx.random().random_range(1..500)),
                    1 => Duration::from_millis(ctx.random().random_range(500..70_000)),
                    // The next deadline comes, and no other.
                    _ => {
                        self.run_dry();
                        self.worker.wait(Duration::from_secs(70))
                    }
                };
                self.sleep(time);
                if ctx.random().random_bool(0.3) {
                    self.clients_listen();
                }
            }
            Action::RemoveBackend | Action::AddBackend => {
                let mut world = self.world.borrow_mut();
                let every = (0..CLUSTERS.len()).flat_map(backends);
                let (there, gone): (Vec<_>, Vec<_>) =
                    every.partition(|backend| !world.removed.contains(backend));
                let cluster = |backend| CLUSTERS[cluster_of(backend)].0;
                if action == Action::RemoveBackend {
                    if let Some(backend) = world.pick(&there) {
                        let id = backend.to_string();
                        self.worker.remove_backend(cluster(backend), &id, backend);
                        world.remove(backend);
                    }
                } else if let Some(backend) = world.pick(&gone) {
                    let id = backend.to_string();
                    self.worker.add_backend(cluster(backend), &id, backend);
                    world.add(backend);
                }
            }
            Action::Cap => {
                let mut world = self.world.borrow_mut();
                let every = (0..CLUSTERS.len()).flat_map(backends);
                let there: Vec<_> = every.filter(|it| !world.removed.contains(it)).collect();
                let Some(backend) = world.pick(&there) else {
                    return;
                };
                let cap = world.pick(&[1, 2, 5]);
                let cap = cap.filter(|_| world.random.random_bool(0.7));
                log!(world, "{backend} may have {cap:?} connections");
                let cluster = CLUSTERS[cluster_of(backend)].0;
                let id = backend.to_string();
                self.worker.cap_backend(cluster, &id, backend, cap);
                world.caps.remove(&backend);
                world.caps.extend(cap.map(|cap| (backend, cap)));
            }
            action => self.world.borrow_mut().act(action),
        }
    }

    /// How many connections each backend has that are not at rest.
    fn in_use(&self) -> BTreeMap<SocketAddr, usize> {
        let mut in_use = BTreeMap::new();
        for cluster in self.worker.backends().borrow().backends.values() {
            for backend in cluster.backends() {
                let backend = backend.borrow();
                *in_use.entry(backend.address).or_default() += backend.connections_in_use();
            }
        }
        in_use
    }

    fn connect(&mut self, ctx: &SimContext) {
        let world = self.world.borrow();
        if world.present_clients().len() >= world.crowd {
            return;
        }
        drop(world);
        let port = 1000 + self.world.borrow().clients.len();
        let peer = SocketAddr::from((CLIENT, port as u16));
        let http2 = self.world.borrow().config.h2c_prior_knowledge == Some(true);
        let version = match http2 && ctx.random().random_bool(0.5) {
            true => Version::Http2,
            false => Version::Http1,
        };
        if let Some(id) = self.worker.connect(peer) {
            self.world.borrow_mut().connects(id, version);
        }
    }

    /// Whether the worker has this connection to a backend at rest.
    fn is_idle(&self, connection: &ConnectionView) -> bool {
        (connection.token).is_some_and(|token| self.worker.is_idle_connection(token))
    }

    /// One turn of the worker. The answer says whether there was more to do than to look
    /// at the deadlines.
    fn turn(&mut self) -> bool {
        let mut world = self.world.borrow_mut();
        let before = Rc::new(world.network.connections().into_iter().collect());
        world.before = Rc::clone(&before);
        let links = world.links.iter();
        let accepted: Vec<ConnectionId> = links.clone().map(|(id, _)| *id).collect();
        let written = |world: &World, id: ConnectionId| {
            world.links[&id].received + world.network.connection(id).unsent
        };
        let spent = links
            .filter(|(_, link)| !link.misled && link.spent.is_some_and(|it| it.known_at.is_none()));
        let spent: Vec<(ConnectionId, usize)> =
            spent.map(|(id, _)| (*id, written(&world, *id))).collect();
        world.in_use = self.in_use();
        let links = world.links.keys();
        let at_rest: Vec<(ConnectionId, ConnectionView)> = links
            .map(|id| (*id, world.network.connection(*id)))
            .filter(|(_, view)| self.is_idle(view))
            .collect();
        drop(world);

        let was_busy = self.worker.turn();
        let made_room = self.worker.counts_of(MAKES_ROOM);
        let [evicted, capped, late] = array::from_fn(|i| made_room[i] - self.made_room[i]);
        self.made_room = made_room;
        let world = &mut *self.world.borrow_mut();
        world.hears_of_the_stop();
        world.makes_room(evicted as usize, (capped + late) as usize);
        if was_busy {
            log!(world, "turn");
        }
        for (id, before) in at_rest {
            let view = world.network.connection(id);
            let link = world.links.get_mut(&id).expect("a connection that it had");
            if !view.held || self.is_idle(&view) {
                link.heard_at_rest += view.read - before.read;
            }
            // An HTTP/2 connection may still answer what came before its end.
            if link.version == Version::Http1 && (before.peer_ended || before.error.is_some()) {
                assert!(
                    !view.held && view.written == before.written,
                    "{id:?} ended at rest before this turn, and a request went there"
                );
                assert_reachable!("a backend ends a connection at rest");
            }
        }
        world.notice_dead_dials();
        world.notice_failed_dials();
        world.notice_caps();
        world.notice_open_windows();
        for id in accepted {
            let view = world.network.connection(id);
            let (wrote, known) = (before.get(&id)).map_or((0, 0), |it| (it.written, it.read));
            let link = world.link(id);
            link.known = true;
            if view.written > wrote {
                link.writes.push_back((view.written, known));
            }
            let is_heard = link
                .doubt
                .take_if(|doubt| view.read > doubt.until)
                .is_some();
            assert_sometimes!(is_heard, "a backend speaks again behind a request given up");
        }
        let held: usize = world
            .clients
            .iter()
            .map(|client| self.worker.buffers_of(client.id))
            .sum();
        assert_eq!(
            held,
            self.worker.buffers_in_use(),
            "the sessions do not hold what they say"
        );
        // A worker that stops closes those that it left open between two requests, and no
        // other one.
        let holders = (0..world.clients.len()).filter(|number| match world.stopping {
            None => self.worker.is_silent_holder(world.clients[*number].id),
            Some(_) => world.may_ask(*number) && world.is_idle(*number),
        });
        let holders = holders.map(|number| world.clients[number].id);
        let holders: BTreeSet<ConnectionId> = holders.collect();
        world.hoarding = world.stopping.is_some() && !world.silent_holders.is_disjoint(&holders);
        for exchange in &mut world.exchanges {
            let client = world.clients[exchange.client].id;
            let known = before.get(&client).map_or(0, |view| view.read);
            let read = world.network.connection(client).read;
            exchange.silent_holders.retain(|id| holders.contains(id));
            if known < exchange.head.end && exchange.head.end <= read {
                exchange.asked = Duration::ZERO;
                exchange.silent_holders = world
                    .silent_holders
                    .intersection(&holders)
                    .copied()
                    .collect();
                if !exchange.refused {
                    exchange.quiet = Duration::ZERO;
                }
            }
            let mut attempts = exchange.attempts.iter();
            if attempts.any(|Attempt { link, heads, .. }| {
                let known = before.get(link).map_or(0, |view| view.read);
                let read = world.network.connection(*link).read;
                (heads.first()).is_some_and(|head| (known + 1..=read).contains(&head.end))
            }) {
                exchange.answered = Duration::ZERO;
            }
        }
        world.silent_holders = holders;
        // Whoever is between two requests by now leaves its place to others.
        if world.stopping.is_some() {
            (0..CLUSTERS.len()).for_each(|cluster| world.crowds(cluster));
        }
        for client in &world.clients {
            let known = before.get(&client.id).map_or(0, |view| view.read);
            let read = world.network.connection(client.id).read;
            for (stream, id) in &client.streams {
                if client.peer.moves(*stream, known..read) {
                    world.exchanges[*id].still = Duration::ZERO;
                }
            }
        }
        for (id, link) in &mut world.links {
            let known = before.get(id).map_or(0, |view| view.read);
            let read = world.network.connection(*id).read;
            // What comes for a request that nobody waits for any more does not count.
            let mut awaited = link.streams.iter().filter(|(_, id)| {
                let client = &world.clients[world.exchanges[**id].client];
                client.streams.values().any(|it| it == *id)
            });
            if awaited.any(|(stream, _)| link.peer.moves(*stream, known..read)) {
                link.still = Duration::ZERO;
            }
        }
        for number in 0..world.clients.len() {
            let (full, frames) = world.obstacles(number);
            if !full && frames.is_empty() {
                continue;
            }
            let streams = world.clients[number].streams.iter();
            let waiting = streams.map(|(stream, id)| (*stream, *id));
            let waiting: Vec<_> = waiting.filter(|(_, id)| world.has_head(*id)).collect();
            for (stream, id) in waiting {
                let exchange = &mut world.exchanges[id];
                exchange.crowded |= full;
                let others = frames.iter().filter(|frame| **frame != stream);
                exchange.behind.extend(others);
            }
        }
        for number in 0..world.clients.len() {
            world.notice_parting(number);
        }
        let silence = world.shortest_timeout();
        let clients = world.clients.iter();
        let choked: Vec<bool> = clients.clone().map(|it| it.work.choked).collect();
        let ahead: Vec<bool> = clients.map(|client| world.reads_ahead(client)).collect();
        let clients = world.clients.iter_mut().zip(ahead);
        let clients = clients.map(|(it, ahead)| (it.id, &mut it.work, ahead));
        let links = world.links.iter_mut();
        let links = links.map(|(id, it)| (*id, &mut it.work, false));
        for (id, work, ahead) in clients.chain(links) {
            work.turn(before.get(&id), &world.network.connection(id), ahead);
        }
        // There was nothing left of its last words after all.
        for (number, choked) in choked.into_iter().enumerate() {
            let client = &world.clients[number];
            let all = world.network.connection(client.id).unsent == 0 && !client.work.choked;
            if choked && all && client.idle(number, &world.exchanges) < silence {
                world.clients[number].forget_silence();
            }
        }
        let known = |link: &Link| link.spent.is_some_and(|it| it.known_at.is_some());
        let links = world.links.iter();
        let flooded = links.filter(|(id, link)| !known(link) && world.is_flooded(**id));
        let flooded: Vec<ConnectionId> = flooded.map(|(id, _)| *id).collect();
        for id in flooded {
            let known_at = Some(written(world, id));
            let why = LONG_HEAD;
            world.link(id).spent = Some(Spent { why, known_at });
        }
        for (id, before) in spent {
            let written = written(world, id);
            let read = world.network.connection(id).read;
            let link = world.link(id);
            // It says that it leaves behind an answer that has no room yet.
            let unread = link.spoiled.is_some_and(|(at, _)| read < at) && !link.mute;
            if link.version == Version::Http2 && unread {
                continue;
            }
            link.misled = link.spoiled.is_some()
                && link.version == Version::Http1
                && (written > before || link.peer.is_inside_a_message());
            if !link.misled {
                let spent = link.spent.as_mut().expect("it was there before the turn");
                spent.known_at = Some(written);
            }
            assert_sometimes!(link.misled, "bytes that answer nothing pass for an answer");
        }
        was_busy
    }

    /// The worker runs until it has nothing to do. The answer says whether it had.
    fn run_dry(&mut self) -> bool {
        for turn in 0..1000 {
            if !self.turn() && !self.worker.is_due() {
                return turn > 0;
            }
        }
        panic!("the worker never rests");
    }

    fn sleep(&mut self, time: Duration) {
        log!(self.world.borrow_mut(), "{time:?} pass");
        self.run_dry();
        let mut left = time;
        while !left.is_zero() {
            let step = self.worker.wait(left);
            self.worker.advance(step);
            self.world.borrow_mut().time_passes(step);
            self.clients_queue(step);
            left -= step;
            self.run_dry();
            self.world.borrow().check_deadlines();
        }
    }

    /// A worker that has room looks at the queue of its listener, and at its own, once in a
    /// while, whatever closed the door.
    fn clients_queue(&mut self, time: Duration) {
        let has_room = self.worker.has_room();
        let world = &mut *self.world.borrow_mut();
        for (number, client) in world.clients.iter_mut().enumerate() {
            let outside = world.network.connection(client.id).is_outside();
            client.outside = match outside && has_room {
                true => client.outside + time,
                false => Duration::ZERO,
            };
            assert!(
                client.outside <= GATE_LOOK_DELAY + TICK,
                "client {number} is left outside for {:?}, and there is room",
                client.outside
            );
            assert_sometimes!(outside, "a client waits until there is room");
        }
    }

    /// The peers of one side go on until nothing moves.
    fn rush(&mut self, side: Side) {
        log!(self.world.borrow_mut(), "the {side:?} rush");
        for round in 0.. {
            assert!(round < MOST_ROUNDS, "they never settle");
            let moved = self.world.borrow_mut().rush(side, false);
            if !self.run_dry() && !moved {
                return;
            }
        }
    }

    /// Everybody does all they can, until nothing moves. Every request ends.
    fn settle(&mut self) {
        let mut world = self.world.borrow_mut();
        let was_calm = std::mem::replace(&mut world.calm, true);
        log!(world, "settle");
        drop(world);
        self.clients_listen();
        for round in 0.. {
            assert!(round < MOST_ROUNDS, "it never settles");
            let moved = self.world.borrow_mut().cooperate();
            if self.run_dry() || moved {
                continue;
            }
            if !self.world.borrow().is_jammed() {
                break;
            }
            log!(self.world.borrow_mut(), "jammed");
            self.sleep(Duration::from_secs(5));
        }
        self.check_rest();
        self.world.borrow_mut().calm = was_calm;
    }

    /// The clients receive what is on its way to them, and do nothing else.
    fn clients_listen(&mut self) {
        for round in 0.. {
            assert!(round < MOST_ROUNDS, "it never settles");
            let mut world = self.world.borrow_mut();
            let mut moved = false;
            for client in 0..world.clients.len() {
                moved |= match world.clients[client].left {
                    true => world.nobody_receives(client),
                    false => world.client_receives(client, usize::MAX),
                };
            }
            drop(world);
            if !self.run_dry() && !moved {
                break;
            }
        }
        self.world.borrow().check_ends();
    }

    /// What must be true once everybody did all they could, and nothing moves.
    fn check_rest(&self) {
        let world = self.world.borrow();
        let connection = |id| world.network.connection(id);
        for (number, client) in world.clients.iter().enumerate() {
            if connection(client.id).is_outside() {
                continue;
            }
            if let Some(oldest) = client.streams.values().next() {
                panic!(
                    "client {number} waits for ever for the answer to {oldest}: {:?}",
                    world.exchanges[*oldest]
                );
            }
            assert!(
                !client.left || !connection(client.id).held,
                "client {number} went away, and its session stays"
            );
            if client.left || client.ended {
                continue;
            }
            assert!(
                client.peer.is_acknowledged(),
                "client {number} waits for ever for an acknowledgement"
            );
            assert!(!client.mute, "client {number} waits for ever for the end");

            // A client that has its answer may never end its request.
            let mut overtaken = client.overtaken.keys();
            if overtaken.any(|stream| client.peer.end_of(*stream).is_none()) {
                continue;
            }
            let links = world.links.iter().filter(|(id, link)| {
                let its = link.client.is_none_or(|client| client == number);
                let its = its && !link.is_at_rest();
                its && link.version == Version::Http2 && connection(**id).held
            });
            let room = match client.version {
                Version::Http1 => 2,
                Version::Http2 => 2 * SPARE_STREAMS + 1,
            };
            let held = self.worker.buffers_of(client.id);
            assert!(
                held <= room + links.count(),
                "client {number} asks for nothing, and holds {held} buffers"
            );
        }
        for (id, retired) in &world.retired {
            let Some(link) = world.links.get(id).filter(|it| it.streams.is_empty()) else {
                continue;
            };
            // Its session learns of the removal when it runs next. One at rest has none.
            let client = link.client;
            let ran = client.is_some_and(|it| world.ran_since(it, &retired.read));
            assert!(
                !(ran || link.is_at_rest()) || !connection(*id).held,
                "{id:?} is kept, and its backend is removed"
            );
        }
        // Its client may have left before the request did.
        let unused = |link: &Link| link.client.is_none() && link.is_for_anybody();
        let links = world.links.iter().filter(|(id, _)| connection(**id).held);
        let (at_rest, others): (Vec<_>, Vec<_>) =
            links.partition(|(_, link)| link.is_at_rest() || unused(link));
        let at_rest: Vec<ConnectionId> = at_rest.iter().map(|(id, _)| **id).collect();
        let unsure = others.iter().filter(|(id, link)| {
            let doubt = link.doubt.filter(|_| !link.private);
            doubt.is_some_and(|doubt| !doubt.is_sure(connection(**id).read))
        });
        let most = at_rest.len() + unsure.count();
        let idle = self.worker.idle_connections();
        assert!(
            (at_rest.len()..=most).contains(&idle),
            "{idle} connections are at rest, not {at_rest:?}, that no client holds"
        );
        let counted = self.worker.counts_of([names::backend::POOL_IDLE]);
        assert_eq!(
            counted,
            [idle as i64],
            "the gauge says how many are at rest"
        );
        assert_sometimes!(idle > 1, "several connections are at rest");
        for (id, link) in world.links.iter().filter(|(_, link)| link.is_useless()) {
            let said = link.spoiled.is_some_and(|(at, _)| link.sent >= at);
            assert!(
                !said || !connection(*id).held,
                "{id:?} is kept, and its backend said goodbye"
            );
            assert_sometimes!(link.patient, "a backend that leaves waits to be left");
        }
    }

    /// Clients ask for large answers, which fill the worker, and take them as it works.
    fn downloads_begin(&mut self, ctx: &SimContext) {
        log!(self.world.borrow_mut(), "downloads begin");
        self.connect(ctx);
        let mut world = self.world.borrow_mut();
        world.twists = BTreeSet::from([Twist::Large]);
        for client in world.present_clients() {
            world.act(Action::Ask);
            world.client_sends(client, usize::MAX);
        }
        (world.haste, world.moves) = (0.3, &MOVES[..1]);
        drop(world);
        self.rush(Side::Backends);
    }

    /// Several clients come at once, and most of them say at once what they want. The worker
    /// may have no room for the last ones.
    fn newcomers_come(&mut self, ctx: &SimContext) {
        let mut world = self.world.borrow_mut();
        log!(world, "newcomers");
        world.crowd += 8;
        let known = world.clients.len();
        drop(world);
        for _ in 0..ctx.random().random_range(1..8) {
            self.connect(ctx);
        }
        let mut world = self.world.borrow_mut();
        for client in known..world.clients.len() {
            if ctx.random().random_bool(0.8) && world.asking_clients().contains(&client) {
                world.ask(client, ctx.random().random_range(0..CLUSTERS.len()));
                let size = world.piece();
                world.client_sends(client, size);
            }
        }
        drop(world);
        self.turn();
    }

    /// The seed ends in one of several ways, and nothing is left after any.
    fn end(&mut self, ctx: &SimContext) {
        let finales = [Finale::Leave, Finale::Stop, Finale::Stop, Finale::Silence];
        let mut world = self.world.borrow_mut();
        let finale = world.pick(&finales).expect("one of them");
        log!(world, "the end: {finale:?}");
        drop(world);
        match finale {
            Finale::Leave => {
                self.settle();
                self.world.borrow_mut().everybody_leaves();
                self.settle();
                assert_eq!(self.worker.sessions(), (0, 0), "sessions are left");
            }
            Finale::Stop => {
                if ctx.random().random_bool(0.5) {
                    self.downloads_begin(ctx);
                }
                if ctx.random().random_bool(0.5) {
                    self.newcomers_come(ctx);
                }
                self.world.borrow_mut().stops();
                self.worker.stop();
                for _ in 0..ctx.random().random_range(0..50) {
                    self.step(ctx);
                }
                if ctx.random().random_bool(0.5) {
                    self.sleep(GRACE + TICK * 3);
                }
                self.world.borrow_mut().calm = true;
                // It looks at its sessions again once in a while. Some clients may have asked
                // for nothing yet.
                for _ in 0..3 {
                    self.settle();
                    let awaits = self.world.borrow().awaits_somebody();
                    self.sleep(if awaits { PATIENCE } else { TICK * 2 });
                }
                // Only the clients that have time left may hold it.
                let world = self.world.borrow();
                let count = |stays: &dyn Fn(usize) -> bool| {
                    (0..world.clients.len()).filter(|it| stays(*it)).count()
                };
                let idle = count(&|it| world.is_idle(it));
                // A client cannot always tell that its last answer was whole.
                let most = count(&|it| world.drains(it) && world.has_had_all(it));
                let gives_time = world.gives_time();
                let since = world.stopping.expect("it stops");
                let left = (world.drain() + TICK * 2).saturating_sub(since);
                drop(world);
                let held = self.worker.sessions().0;
                let is_right = (idle..=most).contains(&held) || (held == 0 && !gives_time);
                assert!(
                    is_right,
                    "a session holds the stop: {held}, and {idle} to {most} are idle"
                );
                if held > 0 {
                    self.sleep(left);
                    self.settle();
                }
                assert_eq!(self.worker.sessions(), (0, 0), "a session holds the stop");
                assert!(self.worker.is_over(), "it holds nobody, and goes on");
            }
            Finale::Silence => {}
        }
        self.world.borrow_mut().calm = true;
        // Longer than all that a session waits for, one thing after the other: a connection
        // to a backend fails after a minute at most, and a request may dial five times.
        self.sleep(Duration::from_secs(600));
        self.check_nothing_left();
    }

    fn check_nothing_left(&self) {
        let mut connections = self.world.borrow().network.connections();
        connections.retain(|(_, connection)| connection.held);
        let left = self.worker.sessions();
        assert_eq!(left, (0, 0), "sessions are left: {connections:?}");
        assert_eq!(self.worker.buffers_in_use(), 0, "buffers are left");
        self.worker.check_nothing_waits();
        assert_eq!(self.worker.count("http.infinite_loop.error"), 0);
        for backends in self.worker.backends().borrow().backends.values() {
            for backend in backends.backends() {
                let backend = backend.borrow();
                assert_eq!(backend.active_connections, 0, "{backend:?}");
                assert_eq!(backend.active_requests, 0, "{backend:?}");
                assert_eq!(backend.request_latency.held(), 0, "{backend:?}");
                assert_eq!(backend.request_latency.due(), 0, "{backend:?}");
            }
        }
        for (cluster, _) in CLUSTERS {
            let counts = self.worker.counts(CLIENT, cluster);
            assert!(!counts, "a client still counts for {cluster}");
        }
        let gauges = self.worker.gauges();
        assert!(gauges.is_empty(), "gauges are not back at 0: {gauges:?}");
        self.check_logs();
    }

    /// Each request is logged once, with the answer that its client had, and for the
    /// cluster that gave that answer. A cluster gives a 503 or not, so that one is left out.
    fn check_logs(&self) {
        const STATUSES: [u16; 6] = [200, 201, 204, 304, 404, 500];
        let logged = self.worker.logged(&STATUSES);
        let mut begun = BTreeMap::new();
        let mut received = BTreeMap::new();
        for exchange in &self.world.borrow().exchanges {
            // What its cluster answers, how many times, and what the client sees then.
            let (answer, answers, head) = match exchange.cluster {
                Some(cluster) => {
                    let begins = |attempt: &&Attempt| !attempt.heads.is_empty();
                    let answers = exchange.attempts.iter().filter(begins).count();
                    let answer = (CLUSTERS[cluster].0, exchange.answer.status);
                    (answer, answers, 0)
                }
                None => (("", 404), 1, 404),
            };
            *begun.entry(answer).or_default() += answers;
            let got = &exchange.got;
            let babble = exchange.excuses.contains(&Excuse::Babble);
            if got.whole && got.head == Some(head) && !babble {
                *received.entry(answer).or_default() += 1;
            }
        }
        for cluster in CLUSTERS.map(|(cluster, _)| cluster).into_iter().chain([""]) {
            for status in STATUSES {
                let count = |counts: &BTreeMap<_, usize>| {
                    counts.get(&(cluster, status)).copied().unwrap_or(0) as i64
                };
                let logs = logged.get(&(cluster.to_owned(), status)).copied();
                let logs = logs.unwrap_or(0);
                assert!(
                    (count(&received)..=count(&begun)).contains(&logs),
                    "{logs} requests are logged with {status} for {cluster:?}: it gave {} such \
                     answers, and clients had {}",
                    count(&begun),
                    count(&received)
                );
            }
        }
    }
}

struct HttpSessions {
    run: Run,
    /// What each seed did.
    logs: Option<Arc<Mutex<Vec<Vec<String>>>>>,
}

#[async_trait]
impl Workload for HttpSessions {
    fn name(&self) -> &'static str {
        "http_session_sim"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let mut log = Vec::new();
        let mut left = self.run.steps;
        // One worker after the other. Most of what goes wrong when one ends does not need
        // that it lived long.
        while left > 0 {
            let longest = [30, 100, 400][ctx.random().random_range(0..3)];
            let steps = ctx.random().random_range(1..longest).min(left);
            left -= steps;
            let mut harness = Harness::new(ctx, self.run, self.logs.is_some());
            if self.run.verbose {
                // RUST_LOG says how much of what Sōzu logs comes with it.
                harness.worker.log();
                let swarm = harness.world.borrow().swarm;
                let line = swarm.log_line(current_sim_seed(), self.run.swarm);
                eprintln!("{line}");
            }
            for _ in 0..steps {
                harness.step(ctx);
            }
            harness.end(ctx);
            let world = &mut *harness.world.borrow_mut();
            assert_sometimes!(
                world.exchanges.iter().any(|exchange| exchange.got.whole),
                "a client receives a whole response"
            );
            log.append(&mut world.log);
        }
        if let Some(logs) = &self.logs {
            let mut logs = logs.lock().expect("no run panics with the lock");
            logs.push(log);
        }
        Ok(())
    }
}

fn budget(_steps: usize) -> Duration {
    Duration::from_secs(1)
}

#[test]
fn http_session_seed_sweep() {
    CAMPAIGN.sweep(budget, |run| HttpSessions { run, logs: None });
}

#[test]
fn a_seed_always_does_the_same() {
    let run = Run {
        steps: 400,
        verbose: false,
        swarm: true,
        counted: false,
    };
    let logs = Arc::default();
    for _ in 0..2 {
        let logs = Some(Arc::clone(&logs));
        run_seeds((0..8).collect(), budget(0), HttpSessions { run, logs });
    }
    let logs = logs.lock().expect("no run panics with the lock");
    let (first, second) = logs.split_at(8);
    assert_eq!(first, second);
}

/// The one request that a worker may lose when it stops, although it had it in time. Its client
/// sent it behind another one, whose answer began before the stop, and so without a word about
/// the close, and ended after the deadline: the worker ends the connection there, because that
/// deadline bounds the stop. The campaign excuses nothing else ([`Excuse::Outlived`]).
///
/// The seed is a schedule that comes to it. A change of the model draws another schedule:
/// take then a seed of the campaign that fails without that excuse.
#[test]
fn a_request_behind_an_answer_that_outlives_the_stop_is_lost() {
    run_to(0x426, LOSES_THE_NEXT);
}

/// A worker that stops lacks a buffer for a request, and closes the clients that it left open
/// between two of theirs ([`World::ends_the_grace`]). The sweep seldom comes to it. This seed
/// does, and the request is lost if the worker keeps them.
///
/// A change of the model draws another schedule: take then a seed of the campaign that fails
/// when `Admission::may_lack_buffers` (`crates/proto/src/admission/mod.rs`) answers `false`
/// during a stop.
#[test]
fn idle_clients_leave_their_buffers_to_a_request_when_the_worker_stops() {
    run_to(0x10f3, ENDS_THE_GRACE);
}

/// Run this seed, which must come to what the log tells with a line that ends so.
fn run_to(seed: u64, case: &str) {
    let run = Run {
        steps: 400,
        verbose: false,
        swarm: true,
        counted: false,
    };
    let logs = Arc::default();
    let workload = HttpSessions {
        run,
        logs: Some(Arc::clone(&logs)),
    };
    run_seeds(vec![seed], budget(0), workload);
    let logs = logs.lock().expect("no run panics with the lock");
    let mut lines = logs.iter().flatten();
    assert!(
        lines.any(|line| line.ends_with(case)),
        "the seed does not come to that case any more"
    );
}

/// Reads that are ahead of the answer give an HTTP/1.1 client no more time. All the rest
/// that the worker does there still gives some.
#[test]
fn a_request_behind_another_one_does_not_end_the_silence() {
    let network = SimNetwork::new(1024, 1024);
    let client = SocketAddr::new(CLIENT, 1);
    let (id, _stream) = network.accept(client, client);
    let before = network.connection(id);
    let turn = |read, written, ahead| {
        let mut after = before.clone();
        (after.read, after.written) = (read, written);
        let mut work = Work::default();
        work.time_passes(TICK);
        work.turn(Some(&before), &after, ahead);
        work.quiet
    };
    assert_eq!(turn(0, 0, false), TICK, "nothing happened");
    assert_eq!(turn(9, 0, true), TICK, "it read another request");
    assert_eq!(turn(9, 0, false), Duration::ZERO, "it read this request");
    assert_eq!(turn(0, 9, true), Duration::ZERO, "it wrote the answer");
    assert_eq!(turn(9, 9, true), Duration::ZERO, "it did both");
}
