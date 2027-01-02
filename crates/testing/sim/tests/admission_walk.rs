//! A random walk ([`moonpool_walk`]) over the admission of a worker
//! ([`sozu_proto::admission`]): which connections get a session, which sessions
//! are closed to make room, and how many connections a source may hold.
//!
//! # What must hold
//!
//! 1. The sessions the worker counts are the ones that are open, never more
//!    than `max_connections`, and listeners and UDP flows take none of the room.
//!    Nor do the backend connections at rest, which no session holds: they close
//!    before a client waits or is refused, and leave the slab no larger than
//!    sessions alone can make it.
//! 2. A connection the worker accepted gets its session in the same turn, as
//!    long as the worker has what a session takes. When it has not, the
//!    connection is refused, or waits for a later turn, `accept_queue_timeout`
//!    at most. One that its listener has nowhere to send is closed, and those
//!    behind it do not wait for that. None is forgotten, or served by another
//!    listener than the one that accepted it. When an accept fails, the worker
//!    tries again after [`ACCEPT_RETRY_DELAY`].
//! 3. A session is closed for another client only when that one lacks room, and
//!    when it gives back some of what is missing: those whose client has sent
//!    nothing first, oldest first, and one that has spoken only with
//!    `evict_on_queue_full`, once no silent one can help. No session is closed
//!    for a connection that is then refused, or left to wait.
//!
//!    With that setting, a connection does not cost a new client its session,
//!    as long as closing sessions that have spoken makes the room: one accepted
//!    in the last [`TIME_TO_SPEAK`], which may still speak. The worker does that
//!    for one session in ten of what it can hold, and past that the oldest
//!    silent one goes first again.
//! 4. **The gate always opens again.** A connection that finds no room closes
//!    the gate, and the next ones wait in the kernel. When nothing happens
//!    outside any more, nobody is left waiting while there is room, or while
//!    closing the sessions that may be closed would make some. While someone
//!    waits behind a closed gate, the worker looks again within
//!    [`GATE_LOOK_DELAY`], and it does not spin. A worker that may close no
//!    session keeps its gate closed until it is under 90 % of its connections.
//! 5. **A client that has spoken finds the buffers it needs** as long as
//!    sessions that may be closed for it hold some, whatever makes its session
//!    run: what it sends, its backend, or a turn that had no time for it. A
//!    client that needs none has no one closed.
//!
//!    A worker that stops closes nobody for another client, with one exception. It
//!    may have left the connections open that are between two requests: the first
//!    client that lacks room, the accept queue included, has them all closed, and it
//!    leaves none open any more. One that is between two requests once it ran, that client
//!    or one whose answer ended, closes for the next client that lacks room, or at the end
//!    of the turn. A TCP connection of the queue, which gets no session then, has none
//!    closed.
//! 6. An event is for one socket. It is delivered to the session of that socket,
//!    or dropped if the socket closed since the poll that returned it. A backend
//!    connection that went from one session to rest, or from there to another
//!    session, takes its events along.
//! 7. The connections counted for a source are the ones a recount finds, and
//!    nothing is left once they are closed.
//! 8. The metrics say what happened.
//! 9. A worker that stops waits for its sessions, and for no connection at rest.
//!
//! # How it is driven
//!
//! [`Worker`] stands for `Server` and for the kernel: it does in the same order
//! what a turn of the event loop does (`Server::run`,
//! `crates/proto/src/server.rs`), with the pieces that `Server` is made of
//! ([`sozu_proto::turn`]) and sockets that are numbers. A poll returns everything
//! that happened since the last one, in any order, and a socket that closes
//! frees a slab key that the next one takes at once. What the worker should do is
//! judged on [`Client`], which follows each connection from outside.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    convert::Infallible,
    fmt::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    rc::{Rc, Weak},
    sync::Arc,
    time::{Duration, Instant},
};

use moonpool_walk::{Cx, Model, Phase, Rng, Walk, sometimes};
use slab::Slab;
use sozu_command_lib::{
    logging::LOGGER,
    proto::command::{QueryMetricsOptions, filtered_metrics::Inner, response_content::ContentType},
    ready::Ready,
    state::ClusterId,
};
use sozu_proto::{
    AcceptError, Protocol, ProxySession, Token,
    admission::{
        ACCEPT_RETRY_DELAY, Admission, BUFFERS_PER_SESSION, Connection, Evictions, GATE_LOOK_DELAY,
        IdleGrace, ListenToken, SessionManager, Step, TIME_TO_SPEAK, WorkerFacts,
    },
    metrics::{METRICS, names},
    server::ListenSession,
    turn::{self, SessionQueue, SharedSession},
};
use sozu_sim::Campaign;

/// `SOZU_ADMISSION_SIM_SEED`, `SOZU_ADMISSION_SIM_SEEDS` and
/// `SOZU_ADMISSION_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "ADMISSION",
    seeds: 256,
    steps: 600,
};

const SILENT_EVICTED: &str = "a silent session makes room for a connection";
const ACTIVE_EVICTED: &str = "a session that has spoken makes room for a connection";
const NEW_CLIENT_KEPT: &str = "a new client keeps its session, and one that has spoken goes";
const NEW_CLIENT_EVICTED: &str = "too many new clients have not spoken, and one of them goes";
const SEVERAL_ROUNDS: &str = "a connection takes several rounds of evictions";
const SPARED_BY_THE_POOL: &str = "an older silent session is spared, for it holds no buffer";
const DEFERRED: &str = "a connection waits for the next turn";
const REFUSED: &str = "a connection is refused for want of room";
const EXPIRED: &str = "a connection waited too long";
const UNSERVABLE: &str = "a connection with nowhere to go is in front of others";
const NOT_WATCHED: &str = "`epoll` refuses a socket that is in front of others";
const OPENED_TO_EVICT: &str = "a closed gate opens to have a session closed";
const HELD_BACK: &str = "a client that has spoken waits for buffers";
const HELD_TWICE: &str = "a session that waits for buffers gets another event";
const BEHIND_AN_UPLOAD: &str = "a stream behind an upload needs buffers";
const YIELDED: &str = "a session goes on with a client it had no time for";
const SILENT_GAVE_BUFFERS: &str = "a silent session gives its buffers to a client that has spoken";
const ACTIVE_GAVE_BUFFERS: &str = "an idle session gives its buffers to a client that has spoken";
const NO_BUFFERS: &str = "a client that has spoken finds no buffers";
const POOL_SHORT: &str = "the buffer pool is what is short";
const SLAB_SHORT: &str = "the slab is what is short";
const ROOM_WITHOUT_CLOSE: &str = "room comes back while every session stays";
const REUSED_TOKEN: &str = "an event is for a token another session took";
const REDIALED: &str = "an event is for a token its session gave to another backend";
const ACCEPT_FAILED: &str = "an accept fails with connections in the backlog";
const ORPHANED: &str = "a listener goes with connections in the queue";
const AT_LIMIT: &str = "a source reaches its limit on a cluster";
const PAUSED: &str = "a client connects while the listeners are paused";
const IDLE_CLOSED: &str = "a stop closes its idle connections for a client that lacks room";
const IDLE_CLOSED_TO_SERVE: &str = "a stop closes them for what a client sent";
const IDLE_LEFT: &str = "a stop leaves a connection open between two requests";
const STOPPED: &str = "a soft stop finds connections in the queue";
const CAME_TO_REST: &str = "an event is for a backend connection that no session holds any more";
const CHANGED_SESSION: &str = "an event is for a backend connection that another session took";
const LOST_AT_REST: &str = "a backend closes a connection at rest";
const TRIMMED: &str = "connections at rest close for clients that wait";
const STOPPED_AT_REST: &str = "a worker stops with connections at rest";

/// `Worker::poll_timeout`: how long a poll waits when nothing happens.
const POLL_TIMEOUT: Duration = Duration::from_secs(1);

/// How long it waits in a worker that is told to stop.
const CLOSING_TICK: Duration = Duration::from_millis(100);

/// The channel, the timer and the metrics socket.
const SYSTEM_SLOTS: usize = 3;

const LISTENERS: [Protocol; 3] = [
    Protocol::TCPListen,
    Protocol::HTTPListen,
    Protocol::HTTPSListen,
];

const CLUSTERS: usize = 3;

/// The second and the third are in the same subnet.
const SOURCES: [IpAddr; 4] = [
    IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
    IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
    IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2)),
    IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 1, 0, 0, 0, 1)),
];

/// What the metrics of a worker say of its admissions.
const COUNTED: [&str; 6] = [
    names::accept_queue::BACKPRESSURE,
    names::accept_queue::TIMEOUT,
    names::client::CONNECTIONS,
    names::listener::CONNECTION_CAPPED,
    names::sessions::EVICTED,
    names::sessions::EVICTED_SILENT,
];

/// The number of a client, and of its connection.
type Id = u64;

/// Something that happens outside the worker, or the check that nothing is
/// owed when nothing does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// Clients connect, one or a burst.
    Connect,
    /// A client sends something, or all those of its source do.
    Speak,
    /// A client sends more than its session can keep and opens streams behind
    /// that, maybe while a backend takes what it sent before.
    Upload,
    /// A client closes its connection, or all those of its source do.
    HangUp,
    /// An HTTP/2 client opens streams, which take buffers.
    OpenStreams,
    /// An HTTP/2 client cancels a stream.
    CancelStream,
    /// A backend takes some of what a client uploads or answers it, or does so
    /// for all its clients.
    Answer,
    /// A backend closes a connection to the worker, or all of them.
    LoseBackend,
    /// UDP flows start or end: they take slab slots, and none of the room that
    /// connections have.
    Flow,
    /// Descriptors run out, or what `epoll` can watch, or the pool lends less
    /// than it said, or a client gives up before it is accepted.
    Fail,
    /// A listener is added, removed, stopped or started, or a TCP one gets a
    /// cluster or loses it.
    ChangeListener,
    /// The limits per source change, or what a cluster speaks.
    ChangeClusters,
    /// A new worker takes the listeners over, or gives them back.
    Pause,
    /// The worker is told to stop once its sessions are done. A new one then
    /// takes its place, with other settings.
    Stop,
    /// The machine is slow.
    Wait,
    /// Nothing happens outside until the worker is at rest.
    Rest,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Settings(Settings),
    Turn { at: Duration, events: usize },
    Listener(u64, &'static str),
    Connects { client: Id, listener: u64 },
    Spoke(Id),
    HungUp(Id),
    Accepted(Id),
    AcceptFailed(u64),
    Served(Id, Token),
    Unserved(Id, &'static str),
    Evicted(Vec<Id>),
    Deferred,
    Closed(Id),
    Dropped(Token),
    HeldBack(Id),
    Yielded(Id),
    CameToRest(Id, u64),
    Resumed(Id, u64),
    ClosedAtRest(u64, &'static str),
    Buffers(usize),
    Paused(bool),
    Stopping,
}

/// What an operator chose.
#[derive(Clone, Debug)]
struct Settings {
    max_connections: usize,
    buffers: usize,
    evict_on_queue_full: bool,
    accept_queue_timeout: Duration,
    /// Whether a stop leaves the connections open that are between two requests.
    leaves_idle: bool,
    /// The mean number of things that happen between two turns.
    pace: u64,
}

/// What a client sends, which its session reads in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sent {
    /// A request, or the end of a TLS handshake.
    Request,
    /// So many new HTTP/2 streams.
    Streams(usize),
    /// The end of an HTTP/2 stream.
    Cancel,
    /// More of a body than a buffer holds: the session reads no further until a
    /// backend has taken some of it.
    Upload,
}

/// The socket of an accepted connection. Dropping it closes the connection.
#[derive(Debug)]
struct Socket {
    client: Id,
    closed: Rc<RefCell<Vec<Id>>>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.closed.borrow_mut().push(self.client);
    }
}

/// What a session tells the worker. [`Session`] says what it does.
struct Entry {
    protocol: Protocol,
    token: Token,
    silent_since: Option<Instant>,
    last_event: Instant,
    pool_buffers: usize,
    /// What it told that serving its client may take from the pool, depending
    /// on whether a backend speaks HTTP/2.
    buffers_to_serve: [usize; 2],
    /// The slab keys of its connections to backends.
    backends: Vec<usize>,
    /// What [`Session::is_left_idle`] said.
    is_left_idle: bool,
    /// The worker it takes these keys from, which counts it against its source.
    sessions: Weak<RefCell<SessionManager>>,
    /// `None` once it is closed.
    socket: Option<Socket>,
}

impl ProxySession for Entry {
    fn protocol(&self) -> Protocol {
        self.protocol
    }

    fn frontend_token(&self) -> Token {
        self.token
    }

    fn silent_since(&self) -> Option<Instant> {
        self.silent_since
    }

    fn last_event(&self) -> Instant {
        self.last_event
    }

    fn pool_buffers(&self) -> usize {
        self.pool_buffers
    }

    fn is_kept_idle(&self) -> bool {
        self.is_left_idle
    }

    fn buffers_to_serve(&self, http2_backends: bool) -> usize {
        self.buffers_to_serve[usize::from(http2_backends)]
    }

    fn close(&mut self) {
        let socket = self.socket.take();
        drop(socket.expect("a session closes once"));
        let sessions = self.sessions.upgrade().expect("a worker has sessions");
        let mut sessions = sessions.borrow_mut();
        for backend in self.backends.drain(..) {
            sessions.slab.remove(backend);
        }
        sessions.untrack_all_cluster_ip(self.token);
    }

    // The walk runs the sessions ([`Worker::ready`], [`Worker::run`]).

    fn update_readiness(&mut self, _: Token, _: Ready) {
        unreachable!("the walk gives a session its events");
    }

    fn ready(&mut self, _: SharedSession) -> bool {
        unreachable!("the walk runs the sessions");
    }

    fn timeout(&mut self, _: Token) -> bool {
        unreachable!("the walk arms no timer");
    }

    fn shutting_down(&mut self) -> bool {
        assert!(
            self.is_left_idle,
            "only a connection that the stop left idle is asked to close"
        );
        true
    }

    fn print_session(&self) {}
}

/// Sessions the worker comes back to, and their clients.
#[derive(Default)]
struct Later {
    sessions: SessionQueue,
    clients: BTreeSet<Id>,
}

impl Later {
    /// Returns whether the session was there already.
    fn push(&mut self, client: Id, session: &SharedSession) -> bool {
        self.sessions.push(session);
        !self.clients.insert(client)
    }
}

/// A descriptor `epoll` watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Fd {
    Listener(u64),
    Client(Id),
    /// A connection to a backend, by its own number.
    Backend(u64),
}

struct Listener {
    token: ListenToken,
    protocol: Protocol,
    /// Whether it has a socket.
    active: bool,
    /// Whether it has somewhere to send its connections, which a TCP listener
    /// without a cluster has not.
    has_cluster: bool,
    /// The connections the kernel completed and the worker has not accepted.
    backlog: VecDeque<Id>,
}

/// A client and its connection, seen from outside.
#[derive(Debug)]
struct Client {
    source: SocketAddr,
    listener: u64,
    /// What it sent that the worker has not read.
    unread: VecDeque<Sent>,
    /// It closed its connection.
    gone: bool,
    place: Place,
}

#[derive(Debug)]
enum Place {
    /// The kernel completed the connection.
    Backlog,
    /// The worker accepted it at this time.
    Queued(Duration),
    Served(Session),
}

#[derive(Debug)]
struct Session {
    token: Token,
    /// A connection where the client speaks first, and has not.
    silent: bool,
    since: Duration,
    last_event: Duration,
    stage: Stage,
    backends: Vec<Backend>,
    /// It was told that its client sent something, and has not read it all.
    readable: bool,
    /// It was told that its client hung up.
    hung_up: bool,
    /// It was told of events on these backend connections.
    backend_events: Vec<u64>,
    /// It keeps an upload that no backend has taken, and reads no further.
    paused: bool,
    /// A stop found it between two requests, and left it open for one more.
    left: bool,
}

/// What a session speaks with its client, and the buffers it takes for that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Bytes both ways, in the two buffers it took when it was accepted.
    Tcp,
    /// Before the end of the TLS handshake: it holds no buffer.
    Handshake,
    /// One request after the other, in its two buffers.
    Http1,
    /// A buffer for the connection, and two for each stream slot, `idle` ones
    /// included, which wait for the next streams.
    Http2 { open: usize, idle: usize },
}

/// A connection to a backend, of a session or at rest.
#[derive(Clone, Copy, Debug)]
struct Backend {
    /// Its slab key.
    key: usize,
    number: u64,
    cluster: usize,
    /// Whether it speaks HTTP/2, which takes a buffer.
    http2: bool,
    /// Whether the backend closed it.
    lost: bool,
}

/// What a session was promised before it runs.
#[derive(Clone, Copy, Debug)]
struct Promise {
    /// The buffers that serving its client may take, as it told them. They are
    /// there unless nobody is left to close.
    buffers: usize,
    /// Those it held.
    holds: usize,
}

impl Session {
    /// The buffers closing it gives back.
    fn buffers(&self) -> usize {
        let own = match self.stage {
            Stage::Handshake => 0,
            Stage::Tcp | Stage::Http1 => BUFFERS_PER_SESSION,
            Stage::Http2 { open, idle } => 1 + BUFFERS_PER_SESSION * (open + idle),
        };
        own + self.backends.iter().filter(|b| b.http2).count()
    }

    /// Whether a stop left it open, and it still serves nothing.
    fn is_left_idle(&self) -> bool {
        self.left && self.backends.is_empty()
    }

    /// The slab slots closing it gives back.
    fn slots(&self) -> usize {
        1 + self.backends.len()
    }

    /// The most buffers that what its client sent, and it has not read, may
    /// take. `http2_backends` tells whether a backend speaks HTTP/2.
    fn buffers_to_serve(&self, http2_backends: bool) -> usize {
        if !self.readable {
            return 0;
        }
        let to_a_backend = http2_backends && self.backends.is_empty();
        match self.stage {
            Stage::Tcp => 0,
            Stage::Http1 | Stage::Http2 { idle: 1.., .. } => usize::from(to_a_backend),
            Stage::Http2 { idle: 0, .. } => BUFFERS_PER_SESSION + usize::from(to_a_backend),
            // The client may choose HTTP/2 and open a stream at once.
            Stage::Handshake => 1 + BUFFERS_PER_SESSION + usize::from(to_a_backend),
        }
    }
}

/// The connections counted on each cluster for an address, or for a subnet.
#[derive(Default)]
struct Held(BTreeSet<(usize, IpAddr, Id)>);

impl Held {
    fn count(&self, cluster: usize, source: IpAddr) -> u64 {
        let from = (cluster, source, Id::MIN);
        self.0.range(from..=(cluster, source, Id::MAX)).count() as u64
    }

    /// Whether a limit refuses one more connection, `client`'s. One that is
    /// counted already is not counted twice.
    fn is_full(&self, limit: u64, cluster: usize, source: IpAddr, client: Id) -> bool {
        limit != 0
            && !self.0.contains(&(cluster, source, client))
            && self.count(cluster, source) >= limit
    }

    fn forget(&mut self, client: Id) {
        self.0.retain(|(_, _, id)| *id != client);
    }
}

struct Worker {
    // The code under test.
    admission: Admission<Socket>,
    sessions: Rc<RefCell<SessionManager>>,

    settings: Settings,
    start: Instant,
    now: Duration,
    /// How long the next poll may block.
    poll_timeout: Duration,
    /// Something happened that the next poll reports: a command, a timer.
    awake: bool,
    /// When the last poll returned.
    turn_start: Duration,
    stopping: bool,
    /// Whether a client lacked room since the worker was told to stop.
    lacked: bool,
    /// Another worker is taking the listeners over.
    paused: bool,
    free_buffers: usize,
    /// The sessions of the slab.
    entries: BTreeMap<Id, Rc<RefCell<Entry>>>,
    /// Those that wait for buffers until every event of the poll was delivered,
    /// `Worker::starved_sessions`.
    starved: Later,
    /// Those that had no time for their clients, `Worker::yielded_sessions`.
    yielded: Later,
    /// The connections to backends that no session holds, the one that came back
    /// first in front. `idle_pool_walk` is about the choice among them.
    at_rest: VecDeque<Backend>,
    /// What the slab holds for each of them, `IdleBackends`.
    pool: SharedSession,
    /// When an accept failed, the first since the worker last tried again.
    accept_failed_at: Option<Duration>,

    // The kernel.
    listeners: BTreeMap<u64, Listener>,
    ready: BTreeSet<Fd>,
    /// `accept(2)` finds no descriptor until then.
    no_descriptor_until: Duration,
    /// `epoll_ctl(2)` takes no new socket until then.
    no_watch_until: Duration,
    /// The pool does not lend the next session the buffers it said it had.
    next_buffers_fail: bool,
    udp_listener: Token,
    flows: Vec<Token>,
    closed: Rc<RefCell<Vec<Id>>>,

    // What happens outside.
    clients: BTreeMap<Id, Client>,
    next_number: u64,
    /// The connections accepted, served and closed so far.
    moves: u64,
    /// How often each thing that a metric counts happened.
    counts: BTreeMap<&'static str, i64>,
    clusters: Vec<ClusterId>,
    /// Whether the backends of each cluster speak HTTP/2.
    http2_backends: [bool; CLUSTERS],
    /// The limits of each cluster, per address and per subnet, when it has its
    /// own.
    overrides: Vec<(Option<u64>, Option<u64>)>,
    held_by_ip: Held,
    held_by_subnet: Held,
}

impl Worker {
    fn number(&mut self) -> u64 {
        self.next_number += 1;
        self.next_number
    }

    /// Read the clock: two readings always differ.
    fn clock(&mut self) -> Instant {
        self.now += Duration::from_micros(1);
        self.start + self.now
    }

    fn served(&self) -> impl Iterator<Item = (Id, &Session)> {
        self.clients
            .iter()
            .filter_map(|(id, client)| match &client.place {
                Place::Served(session) => Some((*id, session)),
                _ => None,
            })
    }

    fn session(&mut self, client: Id) -> Option<&mut Session> {
        match &mut self.clients.get_mut(&client)?.place {
            Place::Served(session) => Some(session),
            _ => None,
        }
    }

    /// The session of `client`, as the slab holds it.
    fn in_the_slab(&self, client: Id) -> SharedSession {
        self.entries[&client].clone()
    }

    fn queued(&self) -> impl Iterator<Item = Id> {
        self.clients
            .iter()
            .filter(|(_, client)| matches!(client.place, Place::Queued(_)))
            .map(|(id, _)| *id)
    }

    // ── What the operator reads in the documentation ─────────────────────

    /// The slab slots that are not those of listeners, of UDP flows nor of
    /// connections at rest.
    fn slots(&self) -> usize {
        let sessions: usize = self.served().map(|(_, s)| s.slots()).sum();
        SYSTEM_SLOTS + sessions
    }

    /// The slab slots under which one more session fits.
    fn most_slots(&self) -> usize {
        10 + 2 * self.settings.max_connections
    }

    /// The slab entries, whatever they are for, that leave room for a connection at rest:
    /// each one is a descriptor, and a worker may be allowed no more than those.
    fn most_descriptors(&self) -> usize {
        2 * self.settings.max_connections
    }

    /// Whether one more session fits, under every cap.
    fn has_room(&self) -> bool {
        self.has_room_without(|_| false)
    }

    /// Whether one more session would fit once the ones `closed` picks are.
    fn has_room_without(&self, closed: impl Fn(&Session) -> bool) -> bool {
        let (mut sessions, mut slots, mut buffers) = (0, self.slots(), self.free_buffers);
        for (_, session) in self.served() {
            if closed(session) {
                slots -= session.slots();
                buffers += session.buffers();
            } else {
                sessions += 1;
            }
        }
        sessions < self.settings.max_connections
            && slots < self.most_slots()
            && buffers >= BUFFERS_PER_SESSION
    }

    /// Whether a session may be closed to make room for another client.
    fn may_be_evicted(&self, session: &Session) -> bool {
        if self.stopping {
            return session.is_left_idle();
        }
        session.silent || self.settings.evict_on_queue_full
    }

    /// Whether a poll had the time to show what the client sent.
    fn was_read(&self, session: &Session) -> bool {
        !session.silent || session.since < self.turn_start
    }

    /// Whether the client has not spoken, and was accepted too short a time ago
    /// for that to mean anything.
    fn is_new(&self, session: &Session) -> bool {
        session.silent && self.turn_start.saturating_sub(session.since) < TIME_TO_SPEAK
    }

    /// The sessions the worker can hold, which its buffers may limit.
    fn most_sessions(&self) -> usize {
        let backed = self.settings.buffers / BUFFERS_PER_SESSION;
        self.settings.max_connections.min(backed)
    }

    /// How many new clients keep their session when another connection comes:
    /// none where sessions that have spoken may not be closed, or would not make
    /// the room.
    fn new_clients_kept(&self) -> usize {
        let enough = self.settings.evict_on_queue_full
            && !self.stopping
            && self.has_room_without(|session| !session.silent);
        if enough { self.most_sessions() / 10 } else { 0 }
    }

    /// Whether a client that waits is owed a session, now that nothing else
    /// happens: a worker that is full takes new ones again under 90 % of its
    /// connections, and closes sessions to make room for them.
    fn owes_a_session(&self) -> bool {
        if self.stopping {
            return false;
        }
        if self.has_room() && self.is_well_under_the_cap() {
            return true;
        }
        self.served().any(|(_, s)| self.may_be_evicted(s))
            && self.has_room_without(|s| self.may_be_evicted(s))
    }

    /// Whether a worker that was full takes connections again without closing
    /// any session.
    fn is_well_under_the_cap(&self) -> bool {
        self.served().count() < (self.settings.max_connections * 90 / 100).max(1)
    }

    /// Whether closing another session would give `client` a buffer. It may
    /// have an active one closed when it holds no more than a new one,
    /// `holds` being what it held before it spoke.
    fn owes_buffers(&self, client: Id, holds: usize) -> bool {
        self.served().any(|(id, session)| {
            id != client
                && session.buffers() > 0
                && self.may_be_evicted(session)
                && (self.stopping || session.silent || holds <= BUFFERS_PER_SESSION)
        })
    }

    fn waiting(&self) -> Vec<Id> {
        self.clients
            .iter()
            .filter(|(_, client)| match client.place {
                Place::Backlog => self.listeners[&client.listener].active,
                Place::Queued(_) => true,
                Place::Served(_) => false,
            })
            .map(|(id, _)| *id)
            .collect()
    }

    // ── What closes a connection ─────────────────────────────────────────

    /// These connections, and no other, were closed since the last call.
    fn expect_closed(&mut self, expected: &[Id], why: &'static str, cx: &mut Cx<'_, Self>) {
        let mut closed = std::mem::take(&mut *self.closed.borrow_mut());
        closed.sort_unstable();
        assert_eq!(closed, expected, "the connections closed: {why}");
        for client in closed {
            cx.record(Event::Unserved(client, why));
            self.moves += 1;
            self.clients.remove(&client);
        }
    }

    /// `Worker::shut_down_sessions_by_frontend_tokens`, for one session.
    fn close(&mut self, client: Id, cx: &mut Cx<'_, Self>) {
        let gone = self.clients.remove(&client).expect("a client to close");
        let Place::Served(session) = gone.place else {
            panic!("client {client} has no session to close");
        };
        cx.record(Event::Closed(client));
        self.moves += 1;
        self.entries.remove(&client);
        let was_open = self.sessions.borrow().can_accept;
        let left = turn::close(&self.sessions, &HashSet::from([session.token]));
        assert_eq!(left, 0, "client {client} is gone and holds slab slots");
        let is_open = self.sessions.borrow().can_accept;
        assert!(
            was_open || !is_open || self.is_well_under_the_cap(),
            "the gate opens too soon after a session closed: {}",
            self.describe()
        );
        self.free_buffers += session.buffers();
        self.ready.remove(&Fd::Client(client));
        for backend in &session.backends {
            self.ready.remove(&Fd::Backend(backend.number));
        }
        self.held_by_ip.forget(client);
        self.held_by_subnet.forget(client);
        assert_eq!(self.closed.borrow_mut().pop(), Some(client));
    }

    // ── A turn of the event loop ─────────────────────────────────────────

    fn facts(&self) -> WorkerFacts {
        WorkerFacts {
            turn_start: self.start + self.turn_start,
            free_buffers: self.free_buffers,
            pool_capacity: self.settings.buffers,
            http2_backends: self.http2_backends.contains(&true),
            shutting_down: self.stopping,
        }
    }

    fn turn(&mut self, cx: &mut Cx<'_, Self>) {
        let mut wait = self.poll_timeout;
        if std::mem::take(&mut self.awake) || !self.ready.is_empty() {
            wait = wait.min(Duration::from_micros(cx.rng().below(10_000)));
        }
        self.now += wait;
        self.clock();
        self.turn_start = self.now;
        self.sessions.borrow_mut().slab.begin_turn();
        let yielded = std::mem::take(&mut self.yielded);

        let mut events: Vec<(Token, Fd, Option<Id>)> = std::mem::take(&mut self.ready)
            .into_iter()
            .map(|fd| (self.token_of(fd), fd, self.client_of(fd)))
            .collect();
        shuffle(&mut events, cx.rng());
        cx.record(Event::Turn {
            at: self.now,
            events: events.len(),
        });
        for (token, fd, client) in events {
            self.dispatch(token, fd, client, cx);
        }

        let starved = std::mem::take(&mut self.starved);
        self.resume(starved, HELD_BACK, cx);
        assert!(
            self.starved.sessions.is_empty(),
            "a session that waited for buffers waits again"
        );
        self.resume(yielded, YIELDED, cx);
        self.accept_from_parked_listeners(cx);
        let deferred = self.create_sessions(cx);
        self.tend(cx);
        if self.stopping {
            self.close_idle_sessions(cx);
        }
        self.choose_poll_timeout(deferred);
    }

    /// `Worker::reset_loop_time_and_get_timeout`. Whoever the worker owes a
    /// session behind a closed gate does not wait for long. A connection kept
    /// for the next turn, or a session with work left, does not wait at all.
    fn choose_poll_timeout(&mut self, deferred: bool) {
        let now = self.start + self.now;
        let work_left = !self.yielded.sessions.is_empty();
        let timeout = turn::wait(now, None, Some(POLL_TIMEOUT), self.stopping, work_left);
        let timeout = timeout.expect("no longer than the poll timeout");
        let accepting = !self.paused && !self.stopping;
        let asked = self
            .admission
            .poll_timeout(now, accepting, &self.sessions.borrow());
        assert!(
            deferred || asked.is_none() || accepting,
            "the worker wakes up for clients that it may not serve: {}",
            self.describe()
        );
        self.poll_timeout = asked.map_or(timeout, |asked| timeout.min(asked));
        let most = if deferred || !self.yielded.clients.is_empty() {
            Duration::ZERO
        } else if self.is_owed_behind_the_gate() {
            GATE_LOOK_DELAY
        } else {
            POLL_TIMEOUT
        };
        assert!(
            self.poll_timeout <= most,
            "the next poll may block for {:?}, more than {most:?}: {}",
            self.poll_timeout,
            self.describe()
        );
    }

    /// Whether a client the worker has not accepted waits for the closed gate,
    /// and is owed a session.
    fn is_owed_behind_the_gate(&self) -> bool {
        let behind = |client: &Client| {
            matches!(client.place, Place::Backlog) && self.listeners[&client.listener].active
        };
        !self.sessions.borrow().can_accept
            && !self.paused
            && self.clients.values().any(behind)
            && self.owes_a_session()
    }

    /// The token `fd` is registered under.
    fn token_of(&self, fd: Fd) -> Token {
        match fd {
            Fd::Listener(number) => Token(self.listeners[&number].token.0),
            Fd::Client(client) => match &self.clients[&client].place {
                Place::Served(session) => session.token,
                place => panic!("client {client} is not registered: {place:?}"),
            },
            Fd::Backend(number) => {
                let (_, backend) = self.backend(number).expect("an open backend connection");
                Token(backend.key)
            }
        }
    }

    /// The client whose session `fd` belongs to.
    fn client_of(&self, fd: Fd) -> Option<Id> {
        match fd {
            Fd::Listener(_) => None,
            Fd::Client(client) => Some(client),
            Fd::Backend(number) => self.backend(number).and_then(|(client, _)| client),
        }
    }

    /// `Worker::ready_if_same_socket`, for an event of `fd`, which `client` had
    /// under `token` when the poll returned.
    fn dispatch(&mut self, token: Token, fd: Fd, client: Option<Id>, cx: &mut Cx<'_, Self>) {
        let delivered = self.sessions.borrow().slab.was_polled(token);
        // Between two events of one poll, sockets closed and others took their
        // slab keys.
        let under_the_token = client
            .and_then(|client| self.session(client))
            .and_then(|session| session.backends.iter().find(|b| b.key == token.0))
            .map(|backend| backend.number);
        let still_there = match fd {
            Fd::Listener(number) => self.listeners.contains_key(&number),
            Fd::Client(client) => self.clients.contains_key(&client),
            Fd::Backend(number) => self.backend(number).is_some(),
        };
        if !still_there && self.sessions.borrow().slab.contains(token.0) {
            sometimes!(under_the_token.is_none(), REUSED_TOKEN);
            sometimes!(under_the_token.is_some(), REDIALED);
        }
        assert_eq!(
            delivered, still_there,
            "the event of {fd:?} under {token:?} is for that socket, and for no other one"
        );
        if !delivered {
            cx.record(Event::Dropped(token));
            return;
        }
        match fd {
            Fd::Listener(number) => {
                let listener = self.listeners[&number].token;
                let now = self
                    .admission
                    .listener_ready(listener, &self.sessions.borrow());
                if now {
                    self.accept(number, cx);
                }
            }
            Fd::Client(client) => self.ready(client, None, cx),
            Fd::Backend(number) => {
                let (holder, backend) = self.backend(number).expect("it is still there");
                let owner = match holder {
                    Some(holder) => self.in_the_slab(holder),
                    None => Rc::clone(&self.pool),
                };
                assert!(
                    Rc::ptr_eq(&self.sessions.borrow().slab[token.0], &owner),
                    "the event of {fd:?} is for the one who holds it, {holder:?}"
                );
                sometimes!(holder.is_none() && client.is_some(), CAME_TO_REST);
                sometimes!(holder.is_some() && holder != client, CHANGED_SESSION);
                match holder {
                    Some(client) => self.ready(client, Some(number), cx),
                    None if backend.lost => {
                        sometimes!(true, LOST_AT_REST);
                        self.at_rest.retain(|b| b.number != number);
                        self.close_at_rest(backend, "its backend closed it", cx);
                    }
                    None => {}
                }
            }
        }
    }

    /// The backend connection `number` and the client whose session holds it, or
    /// nobody when it is at rest. `None` once it is closed.
    fn backend(&self, number: u64) -> Option<(Option<Id>, Backend)> {
        let held = self.served().flat_map(|(id, session)| {
            let backends = session.backends.iter();
            backends.map(move |backend| (Some(id), *backend))
        });
        held.chain(self.at_rest.iter().map(|backend| (None, *backend)))
            .find(|(_, backend)| backend.number == number)
    }

    /// `Worker::ready`: the session is told of an event, on the connection of its
    /// client or on `backend`, and runs now or after the others.
    fn ready(&mut self, client: Id, backend: Option<u64>, cx: &mut Cx<'_, Self>) {
        let now = self.clock();
        let at = self.now;
        let gone = self.clients[&client].gone;
        let session = self.session(client).expect("a session");
        session.last_event = at;
        match backend {
            Some(number) => {
                if !session.backend_events.contains(&number) {
                    session.backend_events.push(number);
                }
            }
            None => {
                session.silent = false;
                session.readable = true;
                session.hung_up = gone;
            }
        }
        let silent = session.silent;
        self.tell(client);
        let entry = Rc::clone(&self.entries[&client]);
        entry.borrow_mut().last_event = now;
        if !silent {
            entry.borrow_mut().silent_since = None;
        }
        let must_wait = self
            .admission
            .may_lack_buffers(&*entry.borrow(), self.facts());
        if must_wait {
            cx.record(Event::HeldBack(client));
            let waits_already = self.starved.push(client, &self.in_the_slab(client));
            sometimes!(waits_already, HELD_TWICE);
        } else {
            self.run(client, cx);
            self.settle(client);
        }
    }

    /// `Worker::resume`: each session the worker comes back to is served in this
    /// turn, once, unless it was closed since.
    fn resume(&mut self, later: Later, what: &'static str, cx: &mut Cx<'_, Self>) {
        let Later {
            sessions: queue,
            mut clients,
        } = later;
        let sessions = Rc::clone(&self.sessions);
        for (token, _) in queue.still_open(&sessions) {
            let client = self.served().find(|(_, session)| session.token == token);
            let (client, _) = client.expect("a closed session is not served");
            assert!(
                clients.remove(&client),
                "the worker comes back to client {client}, which waits for nothing"
            );
            sometimes!(true, what);
            self.serve(client, cx);
        }
        clients.retain(|client| self.clients.contains_key(client));
        assert!(
            clients.is_empty(),
            "nobody comes back to clients {clients:?}: {what}"
        );
    }

    /// `Worker::serve`: close the sessions that hold the buffers this one may
    /// need, then run it.
    fn serve(&mut self, client: Id, cx: &mut Cx<'_, Self>) {
        let entry = Rc::clone(&self.entries[&client]);
        let http2_backends = self.facts().http2_backends;
        let needs = entry.borrow().buffers_to_serve(http2_backends);
        self.lacked |= self.stopping && self.free_buffers < needs;
        let mut evictions = Evictions::default();
        loop {
            let round = self.admission.evictions_to_serve(
                &*entry.borrow(),
                self.facts(),
                &self.sessions.borrow(),
            );
            let Some((tokens, round)) = round else {
                break;
            };
            self.evict(&tokens, Some(client), cx);
            evictions += round;
        }
        evictions.report("to make room for a request");
        self.run(client, cx);
        self.settle(client);
    }

    /// `Worker::settle`: a stopping worker may close the session that just ran for another
    /// client, if it serves nothing now.
    fn settle(&mut self, client: Id) {
        if self.stopping && self.session(client).is_some_and(|s| s.is_left_idle()) {
            self.admission.left_idle_by_a_run();
        }
    }

    /// `ProxySession::ready`: the session handles what it was told.
    fn run(&mut self, client: Id, cx: &mut Cx<'_, Self>) {
        let http2_backends = self.facts().http2_backends;
        let session = self.session(client).expect("a session");
        if session.hung_up {
            self.let_rest(client, 1, cx);
            return self.close(client, cx);
        }
        let mut promise = Promise {
            buffers: session.buffers_to_serve(http2_backends),
            holds: session.buffers(),
        };
        assert!(
            !self.stopping
                || self.free_buffers >= promise.buffers
                || self.entries[&client].borrow().silent_since().is_some()
                || !self.owes_buffers(client, promise.holds),
            "client {client} may lack buffers, and others stay open for one more request: {}",
            self.describe()
        );
        let session = self.session(client).expect("a session");
        // Its other work took all the time one turn has for it.
        if session.readable && cx.rng().chance(1, 16) {
            cx.record(Event::Yielded(client));
            self.yielded.push(client, &self.in_the_slab(client));
            return;
        }
        let events = std::mem::take(&mut session.backend_events);
        self.read(client, &mut promise, cx);
        for number in events {
            let Some(session) = self.session(client) else {
                return;
            };
            // Gone with the stream it served.
            if session.backends.iter().all(|b| b.number != number) {
                continue;
            }
            self.hear(client, number, &mut promise, cx);
        }
        self.read(client, &mut promise, cx);
    }

    /// The session reads its client, as far as it can.
    fn read(&mut self, client: Id, promise: &mut Promise, cx: &mut Cx<'_, Self>) {
        while let Some(session) = self.session(client)
            && session.readable
            && !session.paused
        {
            let record = self.clients.get_mut(&client).expect("a client");
            let Some(sent) = record.unread.pop_front() else {
                self.session(client).expect("a session").readable = false;
                break;
            };
            self.handle(client, sent, promise, cx);
        }
        if self.session(client).is_some() {
            self.tell(client);
        }
    }

    /// The session takes the buffers that what its client sent needs, and goes
    /// to a backend.
    fn handle(&mut self, client: Id, sent: Sent, promise: &mut Promise, cx: &mut Cx<'_, Self>) {
        let session = self.session(client).expect("a session");
        if session.stage == Stage::Handshake {
            // The client chose the protocol.
            let (stage, buffers) = if cx.rng().chance(1, 2) {
                (Stage::Http2 { open: 0, idle: 0 }, 1)
            } else {
                (Stage::Http1, BUFFERS_PER_SESSION)
            };
            if !self.take_buffers(client, buffers, promise, cx) {
                return self.close(client, cx);
            }
            self.set_stage(client, stage);
        }
        match sent {
            Sent::Request => {}
            Sent::Streams(streams) => self.open_streams(client, streams, promise, cx),
            Sent::Cancel => return self.cancel_stream(client, cx),
            Sent::Upload => {
                let session = self.session(client).expect("a session");
                session.paused = !session.backends.is_empty();
                return;
            }
        }
        if cx.rng().chance(1, 2) {
            self.route(client, promise, cx);
        }
    }

    fn open_streams(
        &mut self,
        client: Id,
        streams: usize,
        promise: &mut Promise,
        cx: &mut Cx<'_, Self>,
    ) {
        for _ in 0..streams {
            let stage = self.session(client).expect("a session").stage;
            let Stage::Http2 { open, idle } = stage else {
                return;
            };
            if idle > 0 {
                let (open, idle) = (open + 1, idle - 1);
                self.set_stage(client, Stage::Http2 { open, idle });
            } else if self.take_buffers(client, BUFFERS_PER_SESSION, promise, cx) {
                let open = open + 1;
                self.set_stage(client, Stage::Http2 { open, idle });
            } else {
                // The others are refused too, and the client may try again.
                return;
            }
        }
    }

    /// `client` takes buffers from the pool. Those it was promised are there as
    /// long as a session that may be closed holds some.
    fn take_buffers(
        &mut self,
        client: Id,
        buffers: usize,
        promise: &mut Promise,
        cx: &mut Cx<'_, Self>,
    ) -> bool {
        let promised = buffers <= promise.buffers;
        if self.free_buffers < buffers {
            sometimes!(promised, NO_BUFFERS);
            assert!(
                !promised || !self.owes_buffers(client, promise.holds),
                "client {client} finds {} buffers of {buffers}, and sessions that may be closed \
                 hold some: {}",
                self.free_buffers,
                self.describe()
            );
            return false;
        }
        self.free_buffers -= buffers;
        // Streams opened at once may take what was found for the first.
        promise.buffers = if promised {
            promise.buffers - buffers
        } else {
            0
        };
        cx.record(Event::Buffers(self.free_buffers));
        true
    }

    fn set_stage(&mut self, client: Id, stage: Stage) {
        self.session(client).expect("a session").stage = stage;
        self.tell(client);
    }

    /// What the session of `client` tells of its buffers and of its slab slots.
    fn tell(&mut self, client: Id) {
        let entry = Rc::clone(&self.entries[&client]);
        let session = self.session(client).expect("a session");
        let mut entry = entry.borrow_mut();
        entry.pool_buffers = session.buffers();
        entry.buffers_to_serve = [false, true].map(|http2| session.buffers_to_serve(http2));
        entry.backends = session.backends.iter().map(|backend| backend.key).collect();
        entry.is_left_idle = session.is_left_idle();
    }

    /// Route a request: count the connection against the limits of its source
    /// on the cluster, then connect to a backend.
    fn route(&mut self, client: Id, promise: &mut Promise, cx: &mut Cx<'_, Self>) {
        let ip = self.clients[&client].source.ip();
        let token = self.session(client).expect("a session").token;
        let cluster = cx.rng().index(CLUSTERS).expect("a cluster");
        let (per_ip, per_subnet) = self.overrides[cluster];
        let refused = self.sessions.borrow().cluster_connection_at_limit(
            token,
            &self.clusters[cluster],
            &ip,
            per_ip,
            per_subnet,
        );
        let default = {
            let sessions = self.sessions.borrow();
            let per_ip = sessions.max_connections_per_ip;
            (per_ip, sessions.max_connections_per_subnet)
        };
        let ip_limit = per_ip.unwrap_or(default.0);
        let subnet_limit = per_subnet.unwrap_or(default.1);
        let subnet = subnet_of(ip);
        let expected = self.held_by_ip.is_full(ip_limit, cluster, ip, client)
            || self
                .held_by_subnet
                .is_full(subnet_limit, cluster, subnet, client);
        assert_eq!(
            refused, expected,
            "client {client} from {ip} on cluster {cluster}, with limits {per_ip:?} and {per_subnet:?}"
        );
        sometimes!(refused, AT_LIMIT);
        if refused {
            // HTTP/2 answers 429 and goes on, the others close.
            if cx.rng().chance(1, 2) {
                self.close(client, cx);
            }
            return;
        }
        self.sessions.borrow_mut().track_cluster_connection(
            token,
            self.clusters[cluster].clone(),
            ip,
            per_subnet,
        );
        self.held_by_ip.0.insert((cluster, ip, client));
        // Nothing is counted for a limit that is off.
        if subnet_limit != 0 {
            self.held_by_subnet.0.insert((cluster, subnet, client));
        }
        self.dial(client, cluster, promise, cx);
    }

    /// A session connects to a backend: one more slab slot, that holds the same
    /// session.
    fn dial(&mut self, client: Id, cluster: usize, promise: &mut Promise, cx: &mut Cx<'_, Self>) {
        let http2_backend = self.http2_backends[cluster];
        let session = self.session(client).expect("a session");
        let http2 = session.stage != Stage::Tcp && http2_backend;
        // An HTTP/1.1 backend takes one request at a time: each stream of an
        // HTTP/2 client may need a connection of its own.
        let useful = match session.stage {
            Stage::Http2 { open, .. } if !http2 => open.max(1),
            _ => 1,
        };
        let to_the_cluster = |backend: &&Backend| backend.cluster == cluster;
        if session.backends.iter().filter(to_the_cluster).count() >= useful {
            return;
        }
        if http2 && !self.take_buffers(client, 1, promise, cx) {
            // The client gets a 503.
            return;
        }
        let entry = self.in_the_slab(client);
        // The one that came back last, unless the request goes to another backend of
        // the cluster. Its backend may have closed it, and the worker not know yet.
        let has_one = cx.rng().chance(1, 2);
        let at_rest = (self.at_rest.iter())
            .rposition(|backend| has_one && backend.cluster == cluster && backend.http2 == http2);
        let backend = match at_rest.and_then(|at| self.at_rest.remove(at)) {
            Some(backend) => {
                let token = Token(backend.key);
                assert!(self.sessions.borrow_mut().resume_backend_slot(token, entry));
                cx.record(Event::Resumed(client, backend.number));
                backend
            }
            None => Backend {
                number: self.number(),
                key: self.sessions.borrow_mut().slab.insert(entry),
                cluster,
                http2,
                lost: false,
            },
        };
        let session = self.session(client).expect("a session");
        session.backends.push(backend);
        self.tell(client);
    }

    /// The session needs some of its connections to backends no more, `one_in` of
    /// them on average, and another session may: they come to rest, and hold no
    /// buffer there. A TCP session shares none of its own.
    fn let_rest(&mut self, client: Id, one_in: u64, cx: &mut Cx<'_, Self>) {
        let session = self.session(client).expect("a session");
        if session.stage == Stage::Tcp {
            return;
        }
        let (done, kept) = (std::mem::take(&mut session.backends).into_iter())
            .partition::<Vec<_>, _>(|backend| !backend.lost && cx.rng().chance(1, one_in));
        session.backends = kept;
        self.tell(client);
        for backend in done {
            let (token, pool) = (Token(backend.key), Rc::clone(&self.pool));
            assert!(self.sessions.borrow_mut().rest_backend_slot(token, pool));
            self.free_buffers += usize::from(backend.http2);
            cx.record(Event::CameToRest(client, backend.number));
            self.at_rest.push_back(backend);
        }
    }

    /// What holds a descriptor: every entry of the slab, and each client that waits for a
    /// session.
    fn descriptors(&self) -> usize {
        // The listener of the UDP flows is not among the others.
        let (flows, listeners) = (self.flows.len(), 1 + self.listeners.len());
        self.slots() + flows + listeners + self.at_rest.len() + self.queued().count()
    }

    /// `Worker::tend_idle_backends`: connections at rest close, the one that came
    /// back first before the others, once their time is over, and as soon as something
    /// else needs their descriptors.
    fn tend(&mut self, cx: &mut Cx<'_, Self>) {
        if cx.rng().chance(1, 128)
            && let Some(backend) = self.at_rest.pop_front()
        {
            self.close_at_rest(backend, "its time is over", cx);
        }
        let waiting = self.admission.queued();
        let excess = self.sessions.borrow().idle_slots_in_excess(waiting);
        sometimes!(excess > 0 && waiting > 0, TRIMMED);
        for _ in 0..excess {
            let backend = self.at_rest.pop_front();
            let backend = backend.expect("no more close than there are");
            assert!(
                self.descriptors() >= self.most_descriptors(),
                "a connection at rest closes, and there is room for it: {}",
                self.describe()
            );
            self.close_at_rest(backend, "something else needs the descriptor", cx);
        }
        assert!(
            self.at_rest.is_empty() || self.descriptors() <= self.most_descriptors(),
            "connections at rest take the descriptors of the others: {}",
            self.describe()
        );
    }

    /// Close `backend`, which was at rest.
    fn close_at_rest(&mut self, backend: Backend, why: &'static str, cx: &mut Cx<'_, Self>) {
        cx.record(Event::ClosedAtRest(backend.number, why));
        self.ready.remove(&Fd::Backend(backend.number));
        let token = Token(backend.key);
        assert!(self.sessions.borrow_mut().remove_idle_slot(token));
    }

    /// A backend took some of the upload, or answered, or closed its connection.
    fn hear(&mut self, client: Id, number: u64, promise: &mut Promise, cx: &mut Cx<'_, Self>) {
        let (_, backend) = self.backend(number).expect("a connection of the session");
        let session = self.session(client).expect("a session");
        let behind_an_upload = session.paused && session.readable;
        session.paused = false;
        if backend.lost {
            self.lose_backend(client, backend, promise, cx);
        } else if cx.rng().chance(1, 2) {
            self.end_stream(client, cx);
            let session = self.session(client).expect("a session");
            if !matches!(session.stage, Stage::Http2 { open: 1.., .. }) {
                self.let_rest(client, 16, cx);
            }
        }
        let next = self.clients.get(&client).and_then(|c| c.unread.front());
        sometimes!(
            behind_an_upload && matches!(next, Some(Sent::Streams(_))) && promise.buffers > 0,
            BEHIND_AN_UPLOAD
        );
    }

    /// The session forgets a backend connection, and may connect to another,
    /// under the key it has just freed.
    fn lose_backend(
        &mut self,
        client: Id,
        lost: Backend,
        promise: &mut Promise,
        cx: &mut Cx<'_, Self>,
    ) {
        self.hang_up_on(client, lost);
        match cx.rng().below(3) {
            0 => self.dial(client, lost.cluster, promise, cx),
            1 => self.close(client, cx),
            _ => {}
        }
    }

    /// The session closes one of its connections to backends.
    fn hang_up_on(&mut self, client: Id, backend: Backend) {
        self.sessions.borrow_mut().slab.remove(backend.key);
        self.ready.remove(&Fd::Backend(backend.number));
        let session = self.session(client).expect("a session");
        session.backends.retain(|b| b.number != backend.number);
        self.free_buffers += usize::from(backend.http2);
        self.tell(client);
    }

    /// The client cancels a stream, one that waits for a backend if there is one.
    /// An HTTP/1.1 connection that was serving it is of no more use.
    fn cancel_stream(&mut self, client: Id, cx: &mut Cx<'_, Self>) {
        let session = self.session(client).expect("a session");
        let serving = session.backends.iter().find(|b| !b.http2).copied();
        if let Some(backend) = serving
            && matches!(session.stage, Stage::Http2 { open: 1.., .. })
        {
            self.hang_up_on(client, backend);
        }
        self.end_stream(client, cx);
    }

    /// A stream ends: its slot waits for the next one, or gives its buffers back
    /// with the other idle ones.
    fn end_stream(&mut self, client: Id, cx: &mut Cx<'_, Self>) {
        let stage = self.session(client).expect("a session").stage;
        let Stage::Http2 {
            open: open @ 1..,
            idle,
        } = stage
        else {
            return;
        };
        let was_short = self.free_buffers < BUFFERS_PER_SESSION;
        let mut idle = idle + 1;
        if cx.rng().chance(2, 3) {
            self.free_buffers += BUFFERS_PER_SESSION * idle;
            idle = 0;
            cx.record(Event::Buffers(self.free_buffers));
            let can_accept = self.sessions.borrow().can_accept;
            sometimes!(was_short && !can_accept, ROOM_WITHOUT_CLOSE);
        }
        let open = open - 1;
        self.set_stage(client, Stage::Http2 { open, idle });
    }

    // ── Accepting ────────────────────────────────────────────────────────

    /// `Worker::handle_remaining_readiness`.
    fn accept_from_parked_listeners(&mut self, cx: &mut Cx<'_, Self>) {
        if self.paused {
            return;
        }
        let was_open = self.sessions.borrow().can_accept;
        self.sessions
            .borrow_mut()
            .reopen_accept_gate(self.free_buffers);
        let is_open = self.sessions.borrow().can_accept;
        assert!(
            was_open || !is_open || (self.has_room() && self.is_well_under_the_cap()),
            "the gate opens, and there is no room yet: {}",
            self.describe()
        );
        if !self.admission.has_parked_listeners() {
            return;
        }
        let now = self.clock();
        self.admission
            .look_behind_the_gate(now, self.facts(), &mut self.sessions.borrow_mut());
        let opened = !is_open && self.sessions.borrow().can_accept;
        assert!(
            !opened || self.served().any(|(_, s)| self.may_be_evicted(s)),
            "the gate opens for clients that wait, and no session may be closed for them: {}",
            self.describe()
        );
        sometimes!(opened, OPENED_TO_EVICT);
        let mut parked = self
            .admission
            .parked_listeners(now, &self.sessions.borrow());
        self.check_parked(&parked);
        // They come out of a hash set: put them in an order the seed chooses.
        parked.sort_unstable();
        shuffle(&mut parked, cx.rng());
        loop {
            let next = self
                .admission
                .next_parked_listener(&mut parked, &self.sessions.borrow());
            let Some((token, protocol)) = next else {
                break;
            };
            let (number, listener) = self
                .listeners
                .iter()
                .find(|(_, listener)| listener.token == token)
                .expect("a parked listener exists");
            assert_eq!(listener.protocol, protocol);
            self.accept(*number, cx);
        }
    }

    /// Through an open gate, the worker accepts from every listener that has
    /// clients in the kernel and no event to come. After an accept that failed
    /// it pauses, for a time that other failures do not make longer.
    fn check_parked(&mut self, parked: &[ListenToken]) {
        let paused = self
            .accept_failed_at
            .is_some_and(|at| self.now < at + ACCEPT_RETRY_DELAY);
        if paused {
            assert!(
                parked.is_empty(),
                "the worker accepts again at once after a failure: {}",
                self.describe()
            );
            return;
        }
        self.accept_failed_at = None;
        if !self.sessions.borrow().can_accept {
            return;
        }
        for (number, listener) in &self.listeners {
            assert!(
                listener.backlog.is_empty()
                    || self.ready.contains(&Fd::Listener(*number))
                    || parked.contains(&listener.token),
                "nobody accepts the clients {:?} of listener {number}: {}",
                listener.backlog,
                self.describe()
            );
        }
    }

    /// `Worker::accept`.
    fn accept(&mut self, number: u64, cx: &mut Cx<'_, Self>) {
        if self.paused {
            sometimes!(!self.listeners[&number].backlog.is_empty(), PAUSED);
            return;
        }
        assert!(
            self.sessions.borrow().can_accept,
            "the worker accepts connections behind its closed gate"
        );
        let Listener {
            token, protocol, ..
        } = self.listeners[&number];
        loop {
            match self.accept_one(number) {
                Ok(client) => {
                    let now = self.clock();
                    cx.record(Event::Accepted(client));
                    self.moves += 1;
                    let record = self.clients.get_mut(&client).expect("a client");
                    record.place = Place::Queued(self.now);
                    let socket = Socket {
                        client,
                        closed: Rc::clone(&self.closed),
                    };
                    self.admission
                        .accepted(socket, token, protocol, now, record.source);
                }
                Err(AcceptError::IoError) => {
                    cx.record(Event::AcceptFailed(number));
                    sometimes!(!self.listeners[&number].backlog.is_empty(), ACCEPT_FAILED);
                    let now = self.clock();
                    self.accept_failed_at.get_or_insert(self.now);
                    self.admission.accept_failed(token, now);
                    break;
                }
                Err(_) => {
                    self.admission.unpark(token);
                    break;
                }
            }
        }
    }

    /// `accept(2)`. It looks for a descriptor before it looks at the backlog.
    fn accept_one(&mut self, number: u64) -> Result<Id, AcceptError> {
        let listener = self.listeners.get_mut(&number).expect("a listener");
        if !listener.active {
            return Err(AcceptError::NoListenSocket);
        }
        if self.now < self.no_descriptor_until {
            return Err(AcceptError::IoError);
        }
        let client = listener.backlog.pop_front();
        client.ok_or(AcceptError::WouldBlock)
    }

    // ── Giving sessions ──────────────────────────────────────────────────

    /// `Worker::create_sessions`. Returns whether a connection was kept for the
    /// next turn.
    fn create_sessions(&mut self, cx: &mut Cx<'_, Self>) -> bool {
        let mut deferred = false;
        // Whether the worker lacks something that every session needs.
        let mut lacks = false;
        self.admission.start_pass();
        // The rounds of evictions made for the connection being decided on.
        let mut rounds = 0;
        while !self.admission.pass_is_over() {
            let now = self.clock();
            self.lacked |= self.stopping && !self.has_room();
            let step = self
                .admission
                .next_step(now, self.facts(), &mut self.sessions.borrow_mut());
            match step {
                Some(Step::Evict(tokens)) => {
                    rounds += 1;
                    self.evict(&tokens, None, cx);
                }
                Some(Step::Expire(connection)) => {
                    let client = self.taken_from_the_queue(&connection);
                    assert!(
                        connection.wait > self.settings.accept_queue_timeout,
                        "client {client} is dropped after {:?}",
                        connection.wait
                    );
                    sometimes!(true, EXPIRED);
                    self.count(names::accept_queue::TIMEOUT, 1);
                    drop(connection);
                    self.expect_closed(&[client], "it waited too long", cx);
                }
                Some(Step::Refuse(connection)) => {
                    let client = self.taken_from_the_queue(&connection);
                    let gets_none = self.stopping && connection.protocol == Protocol::TCPListen;
                    assert!(
                        gets_none || !self.has_room_without(|s| self.may_be_evicted(s)),
                        "client {client} is refused, and there is room or some to make: {}",
                        self.describe()
                    );
                    assert_eq!(rounds, 0, "sessions were closed, and {client} is refused");
                    self.check_gate_is_closed();
                    lacks = true;
                    sometimes!(true, REFUSED);
                    self.count(names::listener::CONNECTION_CAPPED, 1);
                    drop(connection);
                    self.expect_closed(&[client], "no room", cx);
                }
                Some(Step::Create(connection)) => {
                    sometimes!(rounds > 1, SEVERAL_ROUNDS);
                    let gets_none = self.stopping && connection.protocol == Protocol::TCPListen;
                    assert!(
                        rounds == 0 || !gets_none,
                        "sessions are closed for a connection that gets none"
                    );
                    rounds = 0;
                    assert!(
                        !lacks,
                        "a session could not be built, and the worker closes the next connection too"
                    );
                    lacks = self.create_session(connection, cx);
                }
                // The connection went back to the queue.
                None => {
                    cx.record(Event::Deferred);
                    self.check_gate_is_closed();
                    self.check_deferral();
                    assert_eq!(
                        rounds, 0,
                        "sessions were closed for a connection that waits"
                    );
                    sometimes!(true, DEFERRED);
                    deferred = true;
                    break;
                }
            }
        }
        assert!(
            lacks || deferred || self.admission.queued() == 0,
            "the worker lacks nothing, and leaves connections for a later turn: {}",
            self.describe()
        );
        if !self.has_room() {
            sometimes!(self.free_buffers < BUFFERS_PER_SESSION, POOL_SHORT);
            sometimes!(self.slots() >= self.most_slots(), SLAB_SHORT);
        }
        deferred
    }

    /// A connection that finds no room closes the gate: the next ones wait in the
    /// kernel.
    fn check_gate_is_closed(&self) {
        assert!(
            !self.sessions.borrow().can_accept,
            "the gate stays open, and a connection found no room: {}",
            self.describe()
        );
    }

    /// A connection waits for the next turn when nothing else makes room than
    /// silent sessions the worker has not had the time to read, or when those are
    /// more than the new clients it keeps.
    fn check_deferral(&self) {
        let now = |s: &Session| self.may_be_evicted(s) && self.was_read(s);
        assert!(
            self.has_room_without(|s| self.may_be_evicted(s)),
            "a connection waits for room that the next turn cannot make: {}",
            self.describe()
        );
        assert!(
            !self.has_room_without(|s| now(s) && s.silent),
            "a connection waits, and closing silent sessions makes room: {}",
            self.describe()
        );
        // Buffers may be missing, and some sessions hold none.
        let helps = |s: &Session| s.buffers() > 0 || self.free_buffers >= BUFFERS_PER_SESSION;
        let unread = self.served().filter(|(_, s)| !self.was_read(s) && helps(s));
        let (unread, kept) = (unread.count(), self.new_clients_kept());
        assert!(
            unread > kept,
            "a connection waits for one of {unread} silent sessions just accepted, and the \
             worker keeps {kept} of them: {}",
            self.describe()
        );
    }

    /// The client of a connection the queue gave back, which must be the one
    /// that waited, for the listener that accepted it.
    fn taken_from_the_queue(&self, connection: &Connection<Socket>) -> Id {
        let client = connection.socket.client;
        let record = &self.clients[&client];
        let Place::Queued(since) = record.place else {
            panic!("client {client} is not in the queue: {record:?}");
        };
        assert_eq!(connection.accepted_at, self.start + since);
        // Read when it was taken, before the sessions evicted for it closed.
        let waited = self.now - since;
        assert!(connection.wait <= waited && waited - connection.wait < Duration::from_millis(1));
        assert_eq!(connection.peer, record.source);
        let listener = self.listeners.get(&record.listener);
        assert!(
            listener.is_some_and(|listener| listener.token == connection.listener),
            "client {client} came through a listener that is gone"
        );
        client
    }

    /// Build the session of a connection there is room for, or close it. Returns
    /// whether the worker lacks something that the next session needs too, which
    /// a listener without a cluster does not mean.
    fn create_session(&mut self, connection: Connection<Socket>, cx: &mut Cx<'_, Self>) -> bool {
        let client = self.taken_from_the_queue(&connection);
        assert!(
            self.has_room(),
            "client {client} gets a session there is no room for"
        );
        assert!(
            connection.wait <= self.settings.accept_queue_timeout,
            "client {client} is served after {:?}",
            connection.wait
        );
        let has_cluster = self.listeners[&self.clients[&client].listener].has_cluster;
        let failure = if !has_cluster {
            sometimes!(self.admission.queued() > 0, UNSERVABLE);
            Some((AcceptError::IoError, "its listener has no cluster"))
        } else if self.now < self.no_watch_until {
            sometimes!(self.admission.queued() > 0, NOT_WATCHED);
            Some((AcceptError::RegisterError, "`epoll` does not take it"))
        } else if std::mem::take(&mut self.next_buffers_fail) {
            Some((AcceptError::BufferCapacityReached, "no buffers for it"))
        } else {
            None
        };
        if let Some((error, why)) = failure {
            drop(connection);
            self.expect_closed(&[client], why, cx);
            let no_buffers = error == AcceptError::BufferCapacityReached;
            self.admission.session_created(
                Err(error),
                self.free_buffers,
                &mut self.sessions.borrow_mut(),
            );
            if no_buffers {
                self.count(names::listener::CONNECTION_CAPPED, 1);
                self.check_gate_is_closed();
            }
            return has_cluster;
        }

        let now = self.clock();
        // A TCP backend may be the one that speaks first.
        let silent = connection.protocol != Protocol::TCPListen;
        let stage = match connection.protocol {
            Protocol::TCPListen => Stage::Tcp,
            Protocol::HTTPSListen => Stage::Handshake,
            _ => Stage::Http1,
        };
        let mut sessions = self.sessions.borrow_mut();
        let slot = sessions.slab.vacant_entry();
        let token = Token(slot.key());
        let entry = Rc::new(RefCell::new(Entry {
            protocol: match stage {
                Stage::Tcp => Protocol::TCP,
                _ => Protocol::HTTP,
            },
            token,
            silent_since: silent.then_some(now),
            last_event: now,
            pool_buffers: 0,
            buffers_to_serve: [0; 2],
            backends: Vec::new(),
            is_left_idle: false,
            sessions: Rc::downgrade(&self.sessions),
            socket: Some(connection.socket),
        }));
        slot.insert(Rc::clone(&entry) as SharedSession);
        drop(sessions);
        self.entries.insert(client, entry);
        cx.record(Event::Served(client, token));
        self.moves += 1;
        let session = Session {
            token,
            silent,
            since: self.now,
            last_event: self.now,
            stage,
            backends: Vec::new(),
            readable: false,
            hung_up: false,
            backend_events: Vec::new(),
            paused: false,
            left: false,
        };
        self.free_buffers -= session.buffers();
        let record = self.clients.get_mut(&client).expect("a client");
        record.place = Place::Served(session);
        // Registered in `epoll`, which reports what is already there.
        if record.gone || !record.unread.is_empty() {
            self.ready.insert(Fd::Client(client));
        }
        self.tell(client);
        self.admission
            .session_created(Ok(()), self.free_buffers, &mut self.sessions.borrow_mut());
        false
    }

    /// Close the sessions the worker chose, which must be the right ones, for a
    /// new connection or for a session, `served`, whose client has spoken.
    fn evict(&mut self, tokens: &HashSet<Token>, served: Option<Id>, cx: &mut Cx<'_, Self>) {
        let victims: BTreeSet<Id> = self
            .served()
            .filter(|(_, session)| tokens.contains(&session.token))
            .map(|(id, _)| id)
            .collect();
        assert_eq!(victims.len(), tokens.len(), "{tokens:?} are not sessions");
        cx.record(Event::Evicted(victims.iter().copied().collect()));
        if self.stopping {
            return self.evict_during_a_stop(victims, served, cx);
        }
        assert!(
            victims.len() <= (self.most_sessions() / 100).max(1),
            "{} sessions are evicted at once",
            victims.len()
        );
        match served {
            None => assert!(!self.has_room(), "a session is evicted while there is room"),
            Some(client) => self.check_evictions_for(client, &victims),
        }

        // Buffers may be all that is missing, and some sessions hold none.
        let only_buffers = served.is_some()
            || (self.served().count() < self.settings.max_connections
                && self.slots() < self.most_slots());
        let (silent, spoken): (Vec<_>, Vec<_>) = self.served().partition(|(_, s)| s.silent);
        let is_victim = |(id, _): &&(Id, &Session)| victims.contains(id);
        let is_spared = |(id, session): &&(Id, &Session)| {
            let pool_is_short = self.free_buffers < BUFFERS_PER_SESSION;
            !victims.contains(id)
                && served != Some(*id)
                && (session.buffers() > 0 || !(only_buffers || pool_is_short))
        };
        for (id, session) in silent.iter().chain(&spoken).filter(is_victim) {
            assert!(
                session.buffers() > 0 || !only_buffers,
                "client {id} is evicted and gives nothing back"
            );
        }
        for (id, session) in silent.iter().filter(is_victim) {
            assert!(
                self.was_read(session),
                "client {id} is evicted before a poll could show what it sent"
            );
            for (other, spared) in silent.iter().filter(is_spared) {
                assert!(
                    session.since <= spared.since,
                    "client {id} is evicted before {other}, silent for longer"
                );
            }
            sometimes!(
                silent
                    .iter()
                    .any(|(_, s)| s.since < session.since && s.buffers() == 0),
                SPARED_BY_THE_POOL
            );
        }
        let spoke = spoken.iter().any(|session| is_victim(&session));
        // A client that has spoken goes before all those that have not.
        let kept = served.map_or_else(|| self.new_clients_kept(), |_| 0);
        let left: Vec<_> = silent.iter().filter(is_spared).collect();
        if silent.iter().filter(is_victim).any(|(_, s)| self.is_new(s)) {
            assert!(
                left.len() >= kept,
                "a new client is evicted, with {} others that did not speak, and sessions that \
                 have could make room",
                left.len()
            );
            sometimes!(kept > 0, NEW_CLIENT_EVICTED);
        }
        match served {
            None => {
                sometimes!(!spoke, SILENT_EVICTED);
                sometimes!(spoke, ACTIVE_EVICTED);
            }
            Some(client) => {
                sometimes!(!spoke, SILENT_GAVE_BUFFERS);
                sometimes!(spoke, ACTIVE_GAVE_BUFFERS);
                let (_, session) = spoken
                    .iter()
                    .find(|(id, _)| *id == client)
                    .expect("a session is served once its client has spoken");
                assert!(
                    !spoke || session.buffers() <= BUFFERS_PER_SESSION,
                    "client {client} holds more buffers than a new one, and has active sessions \
                     closed for more"
                );
            }
        }
        if spoke {
            assert!(
                self.settings.evict_on_queue_full,
                "a session that has spoken is evicted without the setting"
            );
            assert!(
                left.len() <= kept && left.iter().all(|(_, s)| self.is_new(s)),
                "a session that has spoken is evicted while {} silent ones could be, and the \
                 worker keeps {kept} new clients",
                left.len()
            );
            sometimes!(!left.is_empty(), NEW_CLIENT_KEPT);
            let newest = spoken.iter().filter(is_victim).map(|(_, s)| s.last_event);
            let oldest = spoken.iter().filter(is_spared).map(|(_, s)| s.last_event);
            let (newest, oldest) = (newest.max(), oldest.min());
            assert!(
                oldest.is_none_or(|oldest| newest <= Some(oldest)),
                "a session is evicted before one that has been idle for longer"
            );
        }
        let silent = silent.iter().filter(is_victim).count();
        self.count(names::sessions::EVICTED, victims.len());
        self.count(names::sessions::EVICTED_SILENT, silent);
        // `Server` closes them in one call, in the order of a hash set. Two runs
        // of a seed would free different slab keys that way.
        for client in victims {
            self.close(client, cx);
        }
    }

    /// The worker stops: it closes all the connections it had left open between two
    /// requests, and no other one, for a client that lacks room.
    fn evict_during_a_stop(
        &mut self,
        victims: BTreeSet<Id>,
        served: Option<Id>,
        cx: &mut Cx<'_, Self>,
    ) {
        match served {
            None => assert!(!self.has_room(), "a session is evicted while there is room"),
            Some(client) => self.check_evictions_for(client, &victims),
        }
        let left = |(id, session): &(Id, &Session)| session.is_left_idle() && served != Some(*id);
        let left: BTreeSet<Id> = self.served().filter(left).map(|(id, _)| id).collect();
        assert_eq!(victims, left, "those that the stop had left idle");
        sometimes!(served.is_none(), IDLE_CLOSED);
        sometimes!(served.is_some(), IDLE_CLOSED_TO_SERVE);
        self.count(names::sessions::EVICTED, victims.len());
        for client in victims {
            self.close(client, cx);
        }
    }

    fn count(&mut self, metric: &'static str, times: usize) {
        *self.counts.entry(metric).or_default() += i64::try_from(times).expect("a small count");
    }

    /// Sessions are closed for a client that has spoken only when it may find
    /// too few buffers, and never its own.
    fn check_evictions_for(&self, client: Id, victims: &BTreeSet<Id>) {
        assert!(
            !victims.contains(&client),
            "client {client} is closed to make room for itself"
        );
        let Place::Served(session) = &self.clients[&client].place else {
            panic!("client {client} has no session to serve");
        };
        assert!(
            self.free_buffers < session.buffers_to_serve(self.http2_backends.contains(&true)),
            "sessions are closed for client {client}, which finds all the buffers it may need"
        );
    }

    /// `Worker::shut_down_sessions`: a session that serves nothing is closed, or left
    /// open until its deadline when its client may have one more request, or may still
    /// send its first one.
    fn close_idle_sessions(&mut self, cx: &mut Cx<'_, Self>) {
        let is_over = self.admission.idle_grace() == IdleGrace::Over;
        assert!(
            self.lacked || !is_over,
            "the worker leaves no connection idle any more, and nobody lacked room"
        );
        let leaves_idle = self.settings.leaves_idle && !is_over;
        let idle: Vec<(Id, bool)> = self
            .served()
            .filter(|(_, session)| session.backends.is_empty())
            .map(|(id, s)| (id, leaves_idle && s.stage == Stage::Http1 && !s.silent))
            .collect();
        let mut buffers = 0;
        for (client, may_stay) in idle {
            let session = self.session(client).expect("a session");
            session.left |= may_stay;
            let is_opening = session.silent || session.stage == Stage::Handshake;
            if !(may_stay || is_opening) || cx.rng().chance(1, 16) {
                self.close(client, cx);
            } else if may_stay {
                buffers += session.buffers();
                self.tell(client);
            }
        }
        sometimes!(buffers > 0, IDLE_LEFT);
        self.admission.left_idle(buffers);
    }

    // ── What happens outside ─────────────────────────────────────────────

    fn happen(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        match action {
            Action::Connect => self.connect(cx),
            Action::Speak => {
                for client in self.pick_clients(cx.rng()) {
                    cx.record(Event::Spoke(client));
                    self.send(client, &[Sent::Request]);
                }
            }
            Action::Upload => {
                let client = self.pick_session(cx.rng(), |s| {
                    s.stage != Stage::Tcp && !s.backends.is_empty()
                });
                if let Some(client) = client {
                    cx.record(Event::Spoke(client));
                    let streams = 1 + cx.rng().index(2).expect("not empty");
                    self.send(client, &[Sent::Upload, Sent::Streams(streams)]);
                    if cx.rng().chance(1, 2) {
                        self.answer(client);
                    }
                }
            }
            Action::HangUp => {
                for client in self.pick_clients(cx.rng()) {
                    self.hang_up(client, cx);
                }
            }
            Action::OpenStreams => {
                let client = self.pick_session(cx.rng(), |s| {
                    matches!(s.stage, Stage::Handshake | Stage::Http2 { .. })
                });
                if let Some(client) = client {
                    let streams = 1 + cx.rng().index(3).expect("not empty");
                    cx.record(Event::Spoke(client));
                    self.send(client, &[Sent::Streams(streams)]);
                }
            }
            Action::CancelStream => {
                let open = |s: &Session| matches!(s.stage, Stage::Http2 { open: 1.., .. });
                if let Some(client) = self.pick_session(cx.rng(), open) {
                    // Some ask for something else in the same segment, while the
                    // answer to the first comes.
                    let sent = [Sent::Cancel, Sent::Streams(1)];
                    let sent = &sent[..1 + usize::from(cx.rng().chance(1, 2))];
                    self.send(client, sent);
                    self.answer(client);
                }
            }
            Action::Answer => {
                for backend in self.pick_backends(cx.rng()) {
                    self.ready.insert(Fd::Backend(backend.number));
                }
            }
            Action::LoseBackend => {
                for backend in self.pick_backends(cx.rng()) {
                    self.close_backend_side(backend.number);
                }
            }
            Action::Flow => {
                if cx.rng().chance(1, 2) {
                    let burst = 1 + cx.rng().below(2 * self.settings.max_connections as u64);
                    let mut sessions = self.sessions.borrow_mut();
                    for _ in 0..burst {
                        let flow = sessions.insert_flow_slot(self.udp_listener);
                        self.flows.push(flow.expect("the UDP listener has a slot"));
                    }
                } else {
                    self.end_flows();
                }
            }
            Action::Fail => self.fail(cx),
            Action::ChangeListener => self.change_listener(cx),
            Action::ChangeClusters => self.change_clusters(cx),
            Action::Pause => {
                self.paused = !self.paused;
                cx.record(Event::Paused(self.paused));
            }
            Action::Stop => {
                if !self.stopping {
                    cx.record(Event::Stopping);
                    sometimes!(self.queued().count() > 0, STOPPED);
                    self.stopping = true;
                    let listeners: Vec<u64> = self.listeners.keys().copied().collect();
                    for listener in listeners {
                        self.close_listening_socket(listener);
                    }
                }
            }
            Action::Wait => {
                let time = Duration::from_millis(cx.rng().below(3_000));
                self.now += time;
            }
            Action::Rest => self.rest(cx),
        }
    }

    fn connect(&mut self, cx: &mut Cx<'_, Self>) {
        let active: Vec<u64> = self
            .listeners
            .iter()
            .filter(|(_, listener)| listener.active)
            .map(|(number, _)| *number)
            .collect();
        let most = self.settings.max_connections as u64 + 3;
        if self.waiting().len() as u64 > most {
            return;
        }
        let burst = match cx.rng().below(8) {
            0..=3 => 1,
            4..=6 => 1 + cx.rng().below(4),
            _ => 1 + cx.rng().below(most),
        };
        for _ in 0..burst {
            let Some(listener) = cx.rng().pick(&active).copied() else {
                return;
            };
            let client = self.number();
            let ip = *cx.rng().pick(&SOURCES).expect("a source");
            let port = u16::try_from(client % 60_000).expect("a port") + 1;
            cx.record(Event::Connects { client, listener });
            self.clients.insert(
                client,
                Client {
                    source: SocketAddr::new(ip, port),
                    listener,
                    // Half of them speak at once.
                    unread: (cx.rng().chance(1, 2).then_some(Sent::Request))
                        .into_iter()
                        .collect(),
                    gone: false,
                    place: Place::Backlog,
                },
            );
            let kernel = self.listeners.get_mut(&listener).expect("a listener");
            kernel.backlog.push_back(client);
            self.ready.insert(Fd::Listener(listener));
        }
    }

    fn end_flows(&mut self) {
        for flow in std::mem::take(&mut self.flows) {
            assert!(self.sessions.borrow_mut().remove_flow_slot(flow));
        }
    }

    fn hang_up(&mut self, client: Id, cx: &mut Cx<'_, Self>) {
        cx.record(Event::HungUp(client));
        self.clients.get_mut(&client).expect("a client").gone = true;
        self.send(client, &[]);
        // Its request may have ended the connections to the backends too.
        if cx.rng().chance(1, 2)
            && let Some(session) = self.session(client)
        {
            let backends: Vec<u64> = session.backends.iter().map(|b| b.number).collect();
            for number in backends {
                self.close_backend_side(number);
            }
        }
    }

    /// Something for the worker to read from a client.
    fn send(&mut self, client: Id, sent: &[Sent]) {
        let record = self.clients.get_mut(&client).expect("a client");
        record.unread.extend(sent);
        if matches!(record.place, Place::Served(_)) {
            self.ready.insert(Fd::Client(client));
        }
    }

    /// The backends of `client` send it something before the next turn.
    fn answer(&mut self, client: Id) {
        let session = self.session(client).expect("a session");
        let backends = session.backends.iter().map(|b| Fd::Backend(b.number));
        let backends: Vec<Fd> = backends.collect();
        self.ready.extend(backends);
    }

    /// A backend closes its connection to the worker.
    fn close_backend_side(&mut self, number: u64) {
        let (client, _) = self.backend(number).expect("an open backend connection");
        let backends: Vec<&mut Backend> = match client {
            Some(client) => {
                let session = self.session(client).expect("a session");
                session.backends.iter_mut().collect()
            }
            None => self.at_rest.iter_mut().collect(),
        };
        for backend in backends {
            backend.lost |= backend.number == number;
        }
        self.ready.insert(Fd::Backend(number));
    }

    /// A client that has not hung up, or all those of its source.
    fn pick_clients(&self, rng: &mut Rng) -> Vec<Id> {
        let here = || self.clients.iter().filter(|(_, client)| !client.gone);
        let all: Vec<_> = here().collect();
        let Some((id, picked)) = rng.pick(&all) else {
            return Vec::new();
        };
        if !rng.chance(1, 8) {
            return vec![**id];
        }
        let source = picked.source.ip();
        here()
            .filter(|(_, client)| client.source.ip() == source)
            .map(|(id, _)| *id)
            .collect()
    }

    /// A connection to a backend, or all those to its cluster.
    fn pick_backends(&self, rng: &mut Rng) -> Vec<Backend> {
        let mut backends: Vec<Backend> = self
            .served()
            .flat_map(|(_, session)| session.backends.iter().copied())
            .chain(self.at_rest.iter().copied())
            .collect();
        let Some(picked) = rng.pick(&backends).copied() else {
            return Vec::new();
        };
        if rng.chance(1, 2) {
            return vec![picked];
        }
        backends.retain(|backend| backend.cluster == picked.cluster);
        backends
    }

    fn pick_session(&self, rng: &mut Rng, wanted: impl Fn(&Session) -> bool) -> Option<Id> {
        let found: Vec<Id> = self
            .served()
            .filter(|(_, session)| wanted(session))
            .map(|(id, _)| id)
            .collect();
        rng.pick(&found).copied()
    }

    fn fail(&mut self, cx: &mut Cx<'_, Self>) {
        let time = Duration::from_millis(cx.rng().below(1_000));
        match cx.rng().below(4) {
            0 => self.no_descriptor_until = self.now + time,
            1 => self.no_watch_until = self.now + time,
            2 => self.next_buffers_fail = true,
            // The kernel resets the listener's clients that it has not handed
            // over: they are gone, and nobody owes them anything.
            _ => {
                let Some(listener) = self.pick_listener(cx.rng(), |l| !l.backlog.is_empty()) else {
                    return;
                };
                let kernel = self.listeners.get_mut(&listener).expect("a listener");
                let client = kernel.backlog.pop_front().expect("a client");
                self.clients.remove(&client);
            }
        }
    }

    fn pick_listener(&self, rng: &mut Rng, wanted: impl Fn(&Listener) -> bool) -> Option<u64> {
        let found: Vec<u64> = self
            .listeners
            .iter()
            .filter(|(_, listener)| wanted(listener))
            .map(|(number, _)| *number)
            .collect();
        rng.pick(&found).copied()
    }

    fn add_listener(&mut self, protocol: Protocol, cx: &mut Cx<'_, Self>) {
        let token = self.sessions.borrow_mut().insert_listener_slot(protocol);
        let number = self.number();
        cx.record(Event::Listener(number, "added"));
        self.listeners.insert(
            number,
            Listener {
                token: ListenToken(token.0),
                protocol,
                active: true,
                has_cluster: true,
                backlog: VecDeque::new(),
            },
        );
    }

    /// The kernel closes a listening socket, with the connections in its
    /// backlog.
    fn close_listening_socket(&mut self, number: u64) {
        let listener = self.listeners.get_mut(&number).expect("a listener");
        listener.active = false;
        let backlog = std::mem::take(&mut listener.backlog);
        self.ready.remove(&Fd::Listener(number));
        for client in backlog {
            self.clients.remove(&client);
        }
    }

    fn change_listener(&mut self, cx: &mut Cx<'_, Self>) {
        if self.stopping {
            return;
        }
        let picked = self.pick_listener(cx.rng(), |_| true);
        match (picked, cx.rng().below(5)) {
            (Some(number), 0) => {
                cx.record(Event::Listener(number, "removed"));
                self.close_listening_socket(number);
                let listener = self.listeners.remove(&number).expect("a listener");
                let left: Vec<Id> = self
                    .queued()
                    .filter(|client| self.clients[client].listener == number)
                    .collect();
                sometimes!(!left.is_empty(), ORPHANED);
                let released = self
                    .sessions
                    .borrow_mut()
                    .remove_listener_slot(Token(listener.token.0));
                assert!(released, "a listener holds a slab slot");
                self.admission.listener_removed(listener.token);
                self.expect_closed(&left, "its listener is gone", cx);
            }
            (Some(number), 1) => {
                cx.record(Event::Listener(number, "stopped"));
                self.close_listening_socket(number);
                self.admission.unpark(self.listeners[&number].token);
            }
            (Some(number), 2) => {
                cx.record(Event::Listener(number, "started"));
                self.listeners.get_mut(&number).expect("a listener").active = true;
            }
            // `AddTcpFrontend` and `RemoveTcpFrontend`.
            (_, 3) => {
                let tcp = |listener: &Listener| listener.protocol == Protocol::TCPListen;
                if let Some(number) = self.pick_listener(cx.rng(), tcp) {
                    let listener = self.listeners.get_mut(&number).expect("a listener");
                    listener.has_cluster = !listener.has_cluster;
                    let change = if listener.has_cluster {
                        "gets a cluster"
                    } else {
                        "has no cluster any more"
                    };
                    cx.record(Event::Listener(number, change));
                }
            }
            _ if self.listeners.len() < 5 => {
                let protocol = *cx.rng().pick(&LISTENERS).expect("a protocol");
                self.add_listener(protocol, cx);
            }
            _ => {}
        }
    }

    fn change_clusters(&mut self, cx: &mut Cx<'_, Self>) {
        let rng = cx.rng();
        let cluster = rng.index(CLUSTERS).expect("a cluster");
        let mut sessions = self.sessions.borrow_mut();
        match rng.below(5) {
            // `SetMaxConnectionsPerIp` and `SetMaxConnectionsPerSubnet`: zero
            // turns the limit off, and forgets nothing of what was counted.
            0 => sessions.max_connections_per_ip = rng.below(4),
            1 => sessions.max_connections_per_subnet = rng.below(4),
            2 => self.http2_backends[cluster] = !self.http2_backends[cluster],
            _ => self.overrides[cluster] = (own_limit(rng), own_limit(rng)),
        }
    }

    /// Nothing happens outside any more. Whoever waits is served, unless the
    /// worker is full of sessions it may not close.
    fn rest(&mut self, cx: &mut Cx<'_, Self>) {
        self.no_descriptor_until = Duration::ZERO;
        self.no_watch_until = Duration::ZERO;
        self.paused = false;
        // The worker tries again, or looks for room again, sooner than an idle
        // poll ends: what did not move during two of those will not move.
        let quiet = 2 * POLL_TIMEOUT;
        let (mut moves, mut since, mut idle_turns) = (self.moves, self.now, 0);
        // How long a turn lasts at least, when it has nothing to do.
        let pause = if self.stopping {
            CLOSING_TICK
        } else {
            GATE_LOOK_DELAY
        };
        let is_busy =
            |worker: &Self| !worker.ready.is_empty() || !worker.yielded.sessions.is_empty();
        while is_busy(self) || self.now < since + quiet {
            idle_turns += u32::from(!is_busy(self));
            self.turn(cx);
            if self.moves != moves {
                (moves, since, idle_turns) = (self.moves, self.now, 0);
            }
            assert!(
                since + pause * idle_turns <= self.now + 2 * POLL_TIMEOUT,
                "the worker spins, {idle_turns} turns and nothing moves: {}",
                self.describe()
            );
        }
        assert_eq!(
            self.queued().count(),
            0,
            "the worker is at rest, and connections it accepted have no answer: {}",
            self.describe()
        );
        let waiting = self.waiting();
        assert!(
            waiting.is_empty() || !self.owes_a_session(),
            "the worker is at rest, clients {waiting:?} still wait and there is room, or some to make: {}",
            self.describe()
        );
    }
}

impl Model for Worker {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        // Globals of the thread, which runs one seed after another. A refusal is
        // an error in the log of a worker, and a walk is made of refusals.
        LOGGER.with(|logger| logger.borrow_mut().set_directives(Vec::new()));
        METRICS.with(|metrics| metrics.borrow_mut().clear_local());

        let rng = cx.rng();
        let max_connections = *rng
            .pick(&[1, 2, 3, 3, 5, 5, 10, 10, 11, 11, 20, 20, 200])
            .expect("not empty");
        let settings = Settings {
            max_connections,
            // The pool may be the lower cap, or never run out.
            buffers: BUFFERS_PER_SESSION
                * match rng.below(4) {
                    0 => max_connections.div_ceil(2),
                    1 => max_connections,
                    _ => 4 * max_connections,
                },
            evict_on_queue_full: rng.chance(1, 2),
            accept_queue_timeout: Duration::from_secs(*rng.pick(&[1, 5, 60]).expect("not empty")),
            leaves_idle: rng.chance(3, 4),
            pace: *rng.pick(&[1, 3, 10, 30]).expect("not empty"),
        };
        let overrides = (0..CLUSTERS)
            .map(|_| (own_limit(rng), own_limit(rng)))
            .collect();
        let (per_ip, per_subnet) = (rng.below(4), rng.below(4));
        let http2_backends = std::array::from_fn(|_| rng.chance(1, 4));
        cx.record(Event::Settings(settings.clone()));

        let start = Instant::now();
        let mut slab: Slab<SharedSession> = Slab::with_capacity(10 + 4 * max_connections);
        for protocol in [Protocol::Channel, Protocol::Timer, Protocol::Metrics] {
            slab.insert(Rc::new(RefCell::new(ListenSession { protocol })));
        }
        let sessions = SessionManager::new(slab, max_connections, per_ip, 0, per_subnet, 32, 64);
        let udp_listener = sessions
            .borrow_mut()
            .insert_listener_slot(Protocol::UDPListen);
        let mut worker = Worker {
            admission: Admission::new(settings.accept_queue_timeout, settings.evict_on_queue_full),
            sessions,
            start,
            now: Duration::ZERO,
            poll_timeout: Duration::ZERO,
            awake: false,
            turn_start: Duration::ZERO,
            stopping: false,
            lacked: false,
            paused: false,
            free_buffers: settings.buffers,
            entries: BTreeMap::new(),
            starved: Later::default(),
            yielded: Later::default(),
            at_rest: VecDeque::new(),
            pool: Rc::new(RefCell::new(ListenSession {
                protocol: Protocol::IdleBackends,
            })),
            accept_failed_at: None,
            settings,
            listeners: BTreeMap::new(),
            ready: BTreeSet::new(),
            no_descriptor_until: Duration::ZERO,
            no_watch_until: Duration::ZERO,
            next_buffers_fail: false,
            udp_listener,
            flows: Vec::new(),
            closed: Rc::default(),
            clients: BTreeMap::new(),
            next_number: 0,
            moves: 0,
            counts: BTreeMap::new(),
            clusters: (0..CLUSTERS)
                .map(|cluster| Arc::from(format!("cluster-{cluster}")))
                .collect(),
            http2_backends,
            overrides,
            held_by_ip: Held::default(),
            held_by_subnet: Held::default(),
        };
        for protocol in LISTENERS {
            worker.add_listener(protocol, cx);
        }
        worker
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Connect,
            Action::Speak,
            Action::Upload,
            Action::HangUp,
            Action::OpenStreams,
            Action::CancelStream,
            Action::Answer,
            Action::LoseBackend,
            Action::Flow,
            Action::Fail,
            Action::ChangeListener,
            Action::ChangeClusters,
            Action::Pause,
            Action::Stop,
            Action::Wait,
            Action::Rest,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        if phase != Phase::Chaos {
            return u32::from(action == Action::HangUp);
        }
        match action {
            Action::Connect => 60,
            Action::Speak => 60,
            Action::HangUp => 40,
            Action::OpenStreams => 20,
            Action::CancelStream => 15,
            Action::Upload => 15,
            Action::Answer => 25,
            Action::LoseBackend => 10,
            Action::Flow => 10,
            Action::Fail => 5,
            Action::ChangeListener => 8,
            Action::ChangeClusters => 5,
            Action::Pause => 2,
            Action::Stop => 3,
            Action::Wait => 10,
            Action::Rest => 15,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        self.happen(action, cx);
        self.awake |= !matches!(action, Action::Fail | Action::Wait | Action::Rest);
        if cx.phase() != Phase::Chaos || cx.rng().chance(1, self.settings.pace) {
            self.turn(cx);
        }
        if self.stopping && self.clients.is_empty() {
            self.end_flows();
            sometimes!(!self.at_rest.is_empty(), STOPPED_AT_REST);
            {
                // `Worker::shut_down_sessions` ends the worker on this count.
                let sessions = self.sessions.borrow();
                assert_eq!(
                    sessions.slots_besides_idle(),
                    SYSTEM_SLOTS + sessions.listener_slots(),
                    "a worker without a client waits for something else: {}",
                    self.describe()
                );
            }
            if let Err(state) = self.converged() {
                panic!("a worker without a client still holds something: {state}");
            }
            *self = Worker::new(cx);
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    /// The faults stop, and the UDP flows have been idle for too long.
    fn calm(&mut self, cx: &mut Cx<'_, Self>) {
        self.next_buffers_fail = false;
        self.end_flows();
        self.awake = true;
        self.rest(cx);
    }

    fn check(&mut self) {
        let sessions = self.sessions.borrow();
        let served = self.served().count();
        assert_eq!(sessions.nb_connections, served, "the count of sessions");
        assert!(
            served <= self.settings.max_connections,
            "{served} sessions are open for a cap of {}",
            self.settings.max_connections
        );
        assert_eq!(sessions.session_slots(), self.slots(), "the slab slots");
        assert_eq!(
            sessions.listener_slots(),
            1 + self.listeners.len(),
            "the slab slots of listeners"
        );
        assert_eq!(
            sessions.flow_slots(),
            self.flows.len(),
            "the slab slots of UDP flows"
        );
        assert_eq!(
            sessions.idle_slots(),
            self.at_rest.len(),
            "the slab slots of connections at rest"
        );
        assert_eq!(
            self.admission.queued(),
            self.queued().count(),
            "the connections that wait for a session"
        );
        assert!(
            self.closed.borrow().is_empty(),
            "connections were closed for no reason"
        );
        let mut counts = self.counts.clone();
        counts.insert(
            names::client::CONNECTIONS,
            i64::try_from(served).expect("a small count"),
        );
        counts.insert(
            names::accept_queue::BACKPRESSURE,
            i64::from(!sessions.can_accept),
        );
        for metric in COUNTED {
            let count = counts.get(metric).copied().unwrap_or(0);
            assert_eq!(read(metric), count, "{metric}");
        }
        // No session has this token, so nothing is held already.
        let nobody = Token(usize::MAX);
        for (cluster, id) in self.clusters.iter().enumerate() {
            for ip in SOURCES {
                let held = self.held_by_ip.count(cluster, ip);
                let at = |limit| sessions.cluster_ip_at_limit(nobody, id, &ip, Some(limit));
                assert!(
                    (held == 0 || at(held)) && !at(held + 1),
                    "{ip} holds {held} connections to {id}, and it is not what is counted"
                );
                let held = self.held_by_subnet.count(cluster, subnet_of(ip));
                let at = |limit| sessions.cluster_subnet_at_limit(nobody, id, &ip, Some(limit));
                assert!(
                    (held == 0 || at(held)) && !at(held + 1),
                    "the subnet of {ip} holds {held} connections to {id}, and it is not what is \
                     counted"
                );
            }
        }
    }

    /// Every client left: nothing is held any more.
    fn converged(&self) -> Result<(), String> {
        let settled = self.clients.is_empty()
            && self.free_buffers == self.settings.buffers
            && self.sessions.borrow().subnet_tracking_is_empty();
        if settled {
            Ok(())
        } else {
            Err(self.describe())
        }
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            SILENT_EVICTED,
            ACTIVE_EVICTED,
            NEW_CLIENT_KEPT,
            NEW_CLIENT_EVICTED,
            SEVERAL_ROUNDS,
            SPARED_BY_THE_POOL,
            DEFERRED,
            REFUSED,
            EXPIRED,
            UNSERVABLE,
            NOT_WATCHED,
            OPENED_TO_EVICT,
            HELD_BACK,
            HELD_TWICE,
            BEHIND_AN_UPLOAD,
            YIELDED,
            SILENT_GAVE_BUFFERS,
            ACTIVE_GAVE_BUFFERS,
            NO_BUFFERS,
            POOL_SHORT,
            SLAB_SHORT,
            ROOM_WITHOUT_CLOSE,
            REUSED_TOKEN,
            REDIALED,
            ACCEPT_FAILED,
            ORPHANED,
            AT_LIMIT,
            PAUSED,
            IDLE_CLOSED,
            IDLE_CLOSED_TO_SERVE,
            IDLE_LEFT,
            STOPPED,
            CAME_TO_REST,
            CHANGED_SESSION,
            LOST_AT_REST,
            TRIMMED,
            STOPPED_AT_REST,
        ]
    }

    fn describe(&self) -> String {
        let sessions = self.sessions.borrow();
        let mut state = format!(
            "at {:?}, gate {}, {} of {} buffers free, {} slots, {} connections at rest, {:?}\n",
            self.now,
            if sessions.can_accept {
                "open"
            } else {
                "closed"
            },
            self.free_buffers,
            self.settings.buffers,
            self.slots(),
            self.at_rest.len(),
            self.settings,
        );
        for (id, client) in &self.clients {
            let _ = writeln!(state, "  {id}: {client:?}");
        }
        state
    }
}

/// A metric of the worker, zero until it is set.
fn read(name: &str) -> i64 {
    let query = QueryMetricsOptions {
        metric_names: vec![name.to_owned()],
        no_clusters: true,
        ..Default::default()
    };
    let answer = METRICS.with(|metrics| metrics.borrow_mut().query(&query));
    let answer = answer.expect("a worker answers with its metrics");
    let Some(ContentType::WorkerMetrics(worker)) = answer.content_type else {
        panic!("a worker answers with its metrics");
    };
    match worker.proxy.get(name).map(|metric| &metric.inner) {
        None => 0,
        Some(Some(Inner::Count(count))) => *count,
        Some(Some(Inner::Gauge(gauge))) => i64::try_from(*gauge).expect("a small gauge"),
        Some(other) => panic!("{name} is no counter and no gauge: {other:?}"),
    }
}

/// The limit a cluster sets for itself, if it does.
fn own_limit(rng: &mut Rng) -> Option<u64> {
    rng.chance(1, 2).then(|| rng.below(4))
}

/// What the worker counts a subnet by: an IPv4 address, or an IPv6 `/64`.
fn subnet_of(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from_bits(ip.to_bits() >> 64 << 64)),
        IpAddr::V4(_) => ip,
    }
}

fn shuffle<T>(items: &mut [T], rng: &mut Rng) {
    for last in (1..items.len()).rev() {
        items.swap(last, rng.index(last + 1).expect("not empty"));
    }
}

fn walk() -> Walk<Worker> {
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        .settle_rounds(2_000)
}

/// The per-PR sweep.
#[test]
fn admission_seed_sweep() {
    CAMPAIGN.walk(walk);
}

/// The same seed gives the same walk, or it could not be replayed.
#[test]
fn admission_same_seed_same_walk() {
    walk().check_determinism(7).expect("two runs of one seed");
}
