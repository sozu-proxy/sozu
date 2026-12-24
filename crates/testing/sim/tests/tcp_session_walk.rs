//! A random walk ([`moonpool_walk`]) over whole TCP sessions: [`TcpProxy`] and its
//! sessions run as in a worker, on a network held in memory ([`sozu_sim::net`]).
//! The walk plays the clients, the backends, the event loop and the clock.
//!
//! # What must hold
//!
//! 1. **Bytes.** What a peer receives is what the other one sent, in order and
//!    once. A backend first gets the PROXY header that its cluster asks for, with
//!    the right addresses, and it gets no other.
//! 2. **No session sleeps with work to do.** Once no event is left, a session
//!    waits for what only a peer can do: send the rest of a header, answer a
//!    connect, make room for the bytes that the session holds, or speak when it
//!    holds none.
//! 3. **A session closes for a reason** that its peers can see. When one of them
//!    ended its stream cleanly, the other was handed everything it sent.
//! 4. **A connect that fails** is charged to the backend that was called, once.
//!    The session calls again while it has attempts left and a backend to call.
//! 5. **Timeouts** close a session when they are due, not before, and not long
//!    after.
//! 6. **Accounts.** Buffers, tokens, connections, limits per address and gauges
//!    follow the sessions after every step. A client that sent something where a
//!    ClientHello is expected is counted once, as routed or as rejected.
//!
//! # What is wanted, though a peer may not like it
//!
//! A session does not pass on a half-close. Once a client ended its stream and its
//! request is handed over, the session closes, even with the response on its way.
//! The same goes for a backend. A backend that accepts and leaves without a byte
//! counts as a connect that failed, or as a session that is over: both are right.
//! A PROXY header to relay that is longer than a buffer waits for the timeout of the
//! client.
//!
//! # What it does not see
//!
//! The `splice(2)` twins of `Pipe` (`crates/lib/src/protocol/pipe.rs`), which need
//! descriptors, and what a pipe does behind TLS or once a WebSocket upgrade handed it
//! bytes that it did not read itself.
//!
//! # How it is driven
//!
//! A step of the walk is a step of one peer, of the clock, or of the event loop,
//! which takes the events of the simulated kernel and serves them as
//! `Server::run` (`crates/lib/src/server.rs`) does. The peers also move while a
//! session works, between two of its system calls.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    fmt::{self, Write},
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use moonpool_walk::{Cx, Model, Phase as Stage, Rng, Walk, sometimes};
use slab::Slab;
use sozu_command_lib::{
    proto::command::{
        Cluster, LoadBalancingAlgorithms, ProxyProtocolConfig, RequestTcpFrontend,
        TcpListenerConfig, filtered_metrics::Inner,
    },
    ready::Ready,
};
use sozu_lib::{
    Protocol, ProxySession, Token,
    backends::{Backend, BackendMap},
    clock::GivenClock,
    metrics::{METRICS, names},
    pool::Pool,
    server::{ListenToken, SessionManager, TIMER},
    tcp::TcpProxy,
    timer,
};
use sozu_sim::{
    Campaign, Speech,
    net::{ConnectionId, ConnectionView, Ending, Phase, SimNetwork},
};

/// `SOZU_TCP_SESSION_SIM_SEED`, `SOZU_TCP_SESSION_SIM_SEEDS` and
/// `SOZU_TCP_SESSION_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "TCP_SESSION",
    seeds: 1_000,
    steps: 400,
};

/// How many sessions may be open at once.
const SESSIONS: usize = 6;

/// The resolution of the timers of a worker.
const TICK: Duration = Duration::from_millis(100);

/// How a cluster wants the PROXY protocol towards its backends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Outbound {
    Nothing,
    /// The header that the client sent.
    Relayed,
    /// One that Sōzu writes.
    Own,
}

/// A listener, its cluster and its backends.
struct Service {
    cluster: String,
    address: SocketAddr,
    listener: Token,
    /// Whether its clients begin with a PROXY header.
    header: bool,
    /// Whether they are routed on the name in their ClientHello, which comes next.
    hello: bool,
    outbound: Outbound,
    per_address: Option<u64>,
    backends: Vec<Rc<RefCell<Backend>>>,
}

/// The other end of a connection of the proxy: a client, or the backend that it
/// dialed for one.
#[derive(Debug)]
struct Peer {
    id: ConnectionId,
    says: Speech,
    hears: Speech,
    /// How many bytes it has to say.
    total: usize,
    sent: usize,
    received: usize,
    ended: bool,
    reset: bool,
    /// For a backend, that it did not accept the connect.
    refused: bool,
    /// For a backend, the size of the PROXY header that comes before everything else.
    header: usize,
}

impl Peer {
    fn new(id: ConnectionId, says: Speech, hears: Speech, total: usize) -> Self {
        Peer {
            id,
            says,
            hears,
            total,
            sent: 0,
            received: 0,
            ended: false,
            reset: false,
            refused: false,
            header: 0,
        }
    }

    fn is_over(&self) -> bool {
        self.ended || self.reset || self.refused
    }
}

/// What one peer can do.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Move {
    Answer,
    Send,
    Receive,
    End,
    Reset,
}

/// Everybody but the proxy. It also moves while the proxy works.
struct World {
    rng: Rng,
    /// By connection, in the order they opened.
    peers: Vec<Peer>,
    /// Those that a session still serves.
    active: Vec<usize>,
    /// The client whose session the worker serves now, and the calls that its
    /// session made since.
    serving: Option<usize>,
    calls: usize,
    services: Rc<Vec<Service>>,
    clients: BTreeMap<usize, Client>,
    /// How much a peer has to say, at most: nothing, a few bytes, or more than all
    /// the buffers on the way.
    amounts: Vec<u64>,
    /// The chance, in percent, that a connect is refused.
    refusals: u64,
    /// The chance, in percent, that somebody moves before a call of the proxy, and
    /// what they may do.
    restless: u64,
    moves: Vec<Move>,
    /// What happened since the last step of the walk ended.
    notes: Vec<Event>,
}

/// What a client chose before it connected.
#[derive(Clone, Debug)]
struct Client {
    service: usize,
    address: SocketAddr,
    /// Whom the limits must count it for: the address that its PROXY header gives,
    /// or its own.
    source: IpAddr,
    /// The size of its PROXY header, and of all that comes before its own bytes.
    header: usize,
    prelude: usize,
    /// Whether a proxy must take what comes before its own bytes.
    valid: bool,
}

impl World {
    /// Meet the backends that the proxy dialed since the last call.
    fn discover(&mut self, network: &SimNetwork) {
        for (id, view) in network.connections().into_iter().skip(self.peers.len()) {
            let who = self.peers.len();
            let client = self.serving.expect("a dial is made for a session");
            let Client {
                service, header, ..
            } = self.clients[&client];
            let service = &self.services[service];
            assert!(
                service
                    .backends
                    .iter()
                    .any(|backend| backend.borrow().address == view.peer),
                "client {client} of {} is sent to {}",
                service.cluster,
                view.peer
            );
            let prelude = &self.peers[client].says.first;
            let proxy = match service.outbound {
                Outbound::Nothing => Vec::new(),
                Outbound::Relayed => prelude[..header].to_vec(),
                Outbound::Own => {
                    let address = self.clients[&client].address;
                    proxy_header(PROXY, address, service.address, &[])
                }
            };
            let hears = Speech {
                first: [&proxy, &prelude[header..]].concat(),
                who: client,
            };
            let says = Speech {
                first: Vec::new(),
                who,
            };
            // Whoever answers last is the one that the client hears.
            self.peers[client].hears = says.clone();
            let total = self.amount();
            self.peers.push(Peer {
                header: proxy.len(),
                ..Peer::new(id, says, hears, total)
            });
            self.active.push(who);
            self.notes.push(Event::Dialed {
                client,
                backend: who,
                address: view.peer,
            });
        }
    }

    /// How much somebody has to say.
    fn amount(&mut self) -> usize {
        let most = *self.rng.pick(&self.amounts).expect("not empty");
        self.rng.below(most + 1) as usize
    }

    /// Before a call of the proxy.
    fn meanwhile(&mut self, network: &SimNetwork) {
        self.calls += 1;
        assert!(self.calls < 10_000, "the session makes calls for ever");
        if self.rng.chance(self.restless, 100) {
            let what = *self.rng.pick(&self.moves).expect("someone moves");
            self.play(what, network);
        }
    }

    /// Someone who can make this move makes it.
    fn play(&mut self, what: Move, network: &SimNetwork) {
        self.discover(network);
        let able = |who: &usize| {
            let peer = &self.peers[*who];
            let view = network.connection(peer.id);
            match what {
                Move::Answer => view.phase == Phase::Connecting,
                Move::Receive => view.unsent > 0,
                Move::Send => can_speak(peer, &view) && peer.sent < peer.total,
                Move::End => can_speak(peer, &view),
                Move::Reset => view.phase == Phase::Established,
            }
        };
        let able: Vec<usize> = self.active.iter().copied().filter(able).collect();
        if let Some(who) = self.rng.pick(&able).copied() {
            self.make(who, what, network);
        }
    }

    fn make(&mut self, who: usize, what: Move, network: &SimNetwork) {
        let peer = &mut self.peers[who];
        let step = match what {
            Move::Answer if self.rng.chance(self.refusals, 100) => {
                peer.refused = true;
                let errors = [
                    ErrorKind::ConnectionRefused,
                    ErrorKind::HostUnreachable,
                    ErrorKind::TimedOut,
                ];
                let error = *self.rng.pick(&errors).expect("not empty");
                network.refuse(peer.id, error);
                Step::Refused(error)
            }
            Move::Answer => {
                network.establish(peer.id);
                Step::Established
            }
            Move::Send => {
                let left = peer.total - peer.sent;
                let size = match self.rng.below(4) {
                    0 => 1,
                    1 => 1 + self.rng.below(20) as usize,
                    2 => 1 + self.rng.below(left as u64) as usize,
                    _ => left,
                };
                let bytes = peer.says.bytes(peer.sent, size.min(left));
                let taken = network.send(peer.id, &bytes);
                peer.sent += taken;
                Step::Sent(taken)
            }
            Move::Receive => {
                let most = match self.rng.below(3) {
                    0 => 1 + self.rng.below(20) as usize,
                    _ => usize::MAX,
                };
                Step::Received(receive(who, peer, most, network))
            }
            Move::End => {
                peer.ended = true;
                network.end(peer.id);
                Step::Ended
            }
            Move::Reset => {
                peer.reset = true;
                network.reset(peer.id);
                Step::Reset
            }
        };
        self.notes.push(Event::Peer { who, step });
    }
}

fn can_speak(peer: &Peer, view: &ConnectionView) -> bool {
    view.phase == Phase::Established && !peer.ended
}

/// Receive bytes as this peer, and compare them with what it must hear.
fn receive(who: usize, peer: &mut Peer, most: usize, network: &SimNetwork) -> usize {
    let bytes = network.receive(peer.id, most);
    peer.hears.check(who, peer.received, &bytes);
    peer.received += bytes.len();
    bytes.len()
}

/// A length on `width` bytes, then what it counts.
fn sized(width: usize, body: Vec<u8>) -> Vec<u8> {
    let length = body.len().to_be_bytes();
    [&length[length.len() - width..], &body].concat()
}

const LOCAL: u8 = 0;
const PROXY: u8 = 1;

/// A header of the PROXY protocol, version 2 (section 2.2 of its specification).
fn proxy_header(
    command: u8,
    source: SocketAddr,
    destination: SocketAddr,
    additions: &[u8],
) -> Vec<u8> {
    let (family, addresses) = match (source.ip(), destination.ip()) {
        (IpAddr::V4(source), IpAddr::V4(destination)) => {
            (0x11, [source.octets(), destination.octets()].concat())
        }
        (IpAddr::V6(source), IpAddr::V6(destination)) => {
            (0x21, [source.octets(), destination.octets()].concat())
        }
        _ => unreachable!("a client and its listener have addresses of one family"),
    };
    let ports = [
        source.port().to_be_bytes(),
        destination.port().to_be_bytes(),
    ]
    .concat();
    let body = [&addresses, &ports, additions].concat();
    let start = [&b"\r\n\r\n\0\r\nQUIT\n"[..], &[0x20 | command, family]].concat();
    [start, sized(2, body)].concat()
}

/// A TLS ClientHello that asks for `host`, in one record (RFC 8446, sections 4.1.2
/// and 5.1).
fn client_hello(host: &str) -> Vec<u8> {
    let name = [vec![0], sized(2, host.into())].concat();
    let server_name = [vec![0, 0], sized(2, sized(2, name))].concat();
    let body = [
        vec![3, 3],
        vec![7; 32],
        vec![0],
        sized(2, vec![0x13, 0x01]),
        sized(1, vec![0]),
        sized(2, server_name),
    ];
    let handshake = [vec![1], sized(3, body.concat())].concat();
    [vec![22, 3, 1], sized(2, handshake)].concat()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// A client connects.
    Connect,
    /// A backend accepts a connect, or refuses it.
    Answer,
    Send,
    Receive,
    End,
    Reset,
    /// The event loop takes the events that wait, and serves them.
    Turn,
    /// The event loop turns until nothing is left.
    Rest,
    /// Time passes.
    Wait,
    /// The worker is told to close a session.
    Kill,
    /// A backend becomes unreachable, or reachable again.
    Unplug,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Config(String),
    Opened(usize, Client),
    Dialed {
        client: usize,
        backend: usize,
        address: SocketAddr,
    },
    Peer {
        who: usize,
        step: Step,
    },
    Unplugged(SocketAddr, bool),
    Now(Duration),
    Serve {
        client: usize,
        cause: Cause,
    },
    Closed {
        client: usize,
        because: &'static str,
    },
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Step {
    Established,
    Refused(ErrorKind),
    Sent(usize),
    Received(usize),
    Ended,
    Reset,
}

/// Why the worker calls a session.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cause {
    Event(Token, Ready),
    Timer(Token),
    Kill,
}

/// What the walk knows of an open session.
#[derive(Debug)]
struct Session {
    token: Token,
    opened: Duration,
    /// When the proxy last read a byte of a peer, or heard that the backend
    /// accepted.
    heard: Duration,
    /// When it was last given an event.
    served: Duration,
    /// The backends that it called.
    dials: Vec<usize>,
    dialed: Duration,
    /// Whether the proxy was told that the last of them accepted.
    up: bool,
    /// How many times its ClientHello was said to be good or bad.
    verdicts: usize,
}

/// What the accounts of the proxy said before it served a session.
struct Before {
    dials: usize,
    up: bool,
    /// The token of the backend, and how many of its bytes waited to be read.
    back: Option<(Token, usize)>,
    read: usize,
    failures: Vec<usize>,
}

struct Worker {
    network: SimNetwork,
    world: Rc<RefCell<World>>,
    services: Rc<Vec<Service>>,
    proxy: Rc<RefCell<TcpProxy<SimNetwork>>>,
    sessions: Rc<RefCell<SessionManager>>,
    pool: Rc<RefCell<Pool>>,
    live: BTreeMap<usize, Session>,
    /// The peers of the sessions that closed in this turn.
    closed: Vec<usize>,
    /// How many ClientHellos the proxy counted so far, good or bad.
    verdicts: usize,
    unplugged: BTreeSet<SocketAddr>,

    buffer: usize,
    attempts: u32,
    front_timeout: Duration,
    back_timeout: Duration,
    connect_timeout: Duration,
    hello_timeout: Duration,
    /// The chance, in percent, that the event loop turns right after a step.
    prompt: u64,

    start: Instant,
    now: Duration,
    poll_at: Option<Instant>,
    /// Last, so that everything above is dropped under it.
    clock: GivenClock,
}

const RETRIED: &str = "a session calls another backend after a connect that failed";
const EXHAUSTED: &str = "a session closes because no backend answers";
const LIMITED: &str = "a session closes because its address has too many";
const NOBODY: &str = "a session closes because every backend failed not long ago";
const DRAINED: &str = "a client left, and the rest of its request was handed over";
const RESPONDED: &str = "a backend left, and the rest of its response was handed over";
const BLOCKED: &str = "a session holds bytes for a peer without room";
const REFUSED: &str = "a session closes on what a client sent first";
const IDLE: &str = "a session closes because nothing moves";
const UNANSWERED: &str = "a session closes because a backend does not answer";
const LATE_HELLO: &str = "a session closes because a header or a ClientHello is late";
const REUSED: &str = "an event is dropped because its session closed in the same turn";
const CUT: &str = "the last bytes for a peer are lost, because it still sends";

impl Worker {
    fn view(&self, who: usize) -> ConnectionView {
        self.network.connection(self.world.borrow().peers[who].id)
    }

    fn session(&self, token: Token) -> Option<Rc<RefCell<dyn ProxySession>>> {
        self.sessions.borrow().slab.get(token.0).cloned()
    }

    fn flush(&mut self, cx: &mut Cx<'_, Self>) {
        for note in std::mem::take(&mut self.world.borrow_mut().notes) {
            cx.record(note);
        }
    }

    /// A client connects, and the worker opens its session.
    fn open(&mut self, cx: &mut Cx<'_, Self>) {
        if self.live.len() == SESSIONS {
            return;
        }
        let rng = cx.rng();
        let service_index = rng.index(self.services.len()).expect("a service");
        let services = Rc::clone(&self.services);
        let service = &services[service_index];
        let v6 = service.address.is_ipv6();
        let address = client_address(rng, v6);
        let (header, source, good) = match service.header {
            true => header(rng, address, service.address),
            false => (Vec::new(), None, true),
        };
        let (hello, known) = match service.hello {
            false => (Vec::new(), true),
            true => match rng.below(12) {
                0 => (client_hello("unknown.example"), false),
                1 => (b"GET / HTTP/1.1\r\n\r\n".to_vec(), false),
                _ => (client_hello(&service.cluster), true),
            },
        };
        // Sōzu reads a header of up to 232 bytes, the longest one without additions.
        // One that it relays, or that a ClientHello follows, stays in a buffer.
        let most = match service.hello || service.outbound == Outbound::Relayed {
            true => self.buffer,
            false => 232,
        };
        let prelude = header.len() + hello.len();
        let client = Client {
            service: service_index,
            address,
            source: source.unwrap_or(address.ip()),
            header: header.len(),
            prelude,
            valid: good && known && prelude <= most,
        };

        let (id, stream) = self.network.accept(address, service.address);
        let who = {
            let mut world = self.world.borrow_mut();
            let who = world.peers.len();
            let says = Speech {
                first: [header, hello].concat(),
                who,
            };
            let hears = Speech {
                first: Vec::new(),
                who,
            };
            let total = client.prelude + world.amount();
            world.peers.push(Peer::new(id, says, hears, total));
            world.active.push(who);
            world.clients.insert(who, client.clone());
            world.serving = Some(who);
            who
        };
        cx.record(Event::Opened(who, client));
        let opened = self.proxy.borrow_mut().open_session(
            stream,
            address,
            ListenToken(service.listener.0),
            Duration::ZERO,
            Rc::clone(&self.proxy),
        );
        self.world.borrow_mut().serving = None;
        assert!(opened.is_ok(), "client {who} gets no session: {opened:?}");
        self.sessions.borrow_mut().incr();
        let token = self.view(who).token.expect("the proxy watches its client");
        self.live.insert(
            who,
            Session {
                token,
                opened: self.now,
                heard: self.now,
                served: self.now,
                dials: Vec::new(),
                dialed: self.now,
                up: false,
                verdicts: 0,
            },
        );
        self.poll_at = TIMER.with_borrow(timer::Timer::next_poll_date);
        self.flush(cx);
    }

    /// One turn of the event loop. The answer says whether there was an event.
    fn turn(&mut self, cx: &mut Cx<'_, Self>) -> bool {
        let events = self.network.epoll_wait();
        self.sessions.borrow_mut().slab.begin_turn();
        let some = !events.is_empty();
        for (token, ready) in events {
            // A session that closes a socket gives its token back, and the next
            // socket may take it: the event is for the first one.
            if !self.sessions.borrow().slab.was_polled(token) {
                sometimes!(true, REUSED);
                continue;
            }
            let session = self.session(token);
            let session = session.expect("the slab holds the sessions that it polled");
            self.serve(Cause::Event(token, ready), &session, cx);
        }
        self.bury();
        if self
            .poll_at
            .is_some_and(|date| date <= self.start + self.now)
        {
            while let Some(token) = TIMER.with_borrow_mut(timer::Timer::poll) {
                let owner = self.session(token);
                let owner = owner.unwrap_or_else(|| panic!("the timer of {token:?} outlived it"));
                self.serve(Cause::Timer(token), &owner, cx);
            }
            self.bury();
        }
        self.poll_at = TIMER.with_borrow(timer::Timer::next_poll_date);
        self.check_missed_timeouts();
        some
    }

    fn rest(&mut self, cx: &mut Cx<'_, Self>) {
        let mut turns = 0;
        while self.turn(cx) {
            turns += 1;
            assert!(turns < 10_000, "the proxy wakes itself up for ever");
        }
        self.check_sleep();
        self.check_gauges();
    }

    /// Call a session as the worker does, and judge what it did.
    fn serve(
        &mut self,
        cause: Cause,
        session: &Rc<RefCell<dyn ProxySession>>,
        cx: &mut Cx<'_, Self>,
    ) {
        let front = session.borrow().frontend_token();
        let (client, _) = self
            .live
            .iter()
            .find(|(_, session)| session.token == front)
            .expect("the worker serves the sessions that are open");
        let client = *client;
        cx.record(Event::Serve { client, cause });
        let before = self.before(client);
        {
            let mut world = self.world.borrow_mut();
            (world.serving, world.calls) = (Some(client), 0);
        }
        let over = match cause {
            Cause::Event(token, ready) => {
                session.borrow_mut().update_readiness(token, ready);
                session.borrow_mut().ready(Rc::clone(session))
            }
            Cause::Timer(token) => {
                let over = session.borrow_mut().timeout(token);
                assert!(
                    over,
                    "client {client}: the timer of {token:?} is an old one"
                );
                over
            }
            Cause::Kill => true,
        };
        if over {
            self.close(session);
        }
        self.world.borrow_mut().discover(&self.network);
        self.world.borrow_mut().serving = None;
        self.flush(cx);
        self.judge(client, cause, over, &before, cx);
    }

    /// `Server::kill_session` (`crates/lib/src/server.rs`).
    fn close(&self, session: &Rc<RefCell<dyn ProxySession>>) {
        let token = session.borrow().frontend_token();
        self.sessions.borrow_mut().slab.remove(token.0);
        session.borrow_mut().close();
        self.sessions.borrow_mut().decr();
    }

    fn before(&self, client: usize) -> Before {
        let session = &self.live[&client];
        let service = &self.services[self.world.borrow().clients[&client].service];
        let back = session.dials.last().map(|dial| self.view(*dial));
        Before {
            dials: session.dials.len(),
            up: session.up,
            read: self.view(client).read + back.as_ref().map_or(0, |back| back.read),
            back: back.and_then(|back| Some((back.token?, back.unread))),
            failures: service.failures(),
        }
    }

    /// Compare what a session just did with what its peers did.
    fn judge(
        &mut self,
        client: usize,
        cause: Cause,
        over: bool,
        before: &Before,
        cx: &mut Cx<'_, Self>,
    ) {
        let now = self.start + self.now;
        let services = Rc::clone(&self.services);
        let world = self.world.borrow();
        let Client {
            service,
            source,
            prelude,
            valid,
            ..
        } = world.clients[&client];
        let service = &services[service];
        let front = self.network.connection(world.peers[client].id);
        let view = |who: usize| self.network.connection(world.peers[who].id);
        let is_event = |token: Token| matches!(cause, Cause::Event(of, _) if of == token);
        let mut session = self.live.remove(&client).expect("an open session");
        session.dials.extend(
            (client + 1..world.peers.len())
                .filter(|who| {
                    let is_new = session.dials.last().is_none_or(|last| who > last);
                    is_new && view(*who).dialed && world.peers[*who].hears.who == client
                })
                .collect::<Vec<usize>>(),
        );
        if matches!(cause, Cause::Event(..)) {
            session.served = self.now;
        }
        // A ClientHello is judged before the session forwards bytes.
        if service.hello && !before.up {
            let verdicts = self.count_verdicts();
            session.verdicts += verdicts - self.verdicts;
            self.verdicts = verdicts;
        }

        // What the proxy learned of the backend that it was talking to.
        let called = before.dials.checked_sub(1).map(|last| session.dials[last]);
        let mut charge = None;
        if let (Some(called), false) = (called, before.up) {
            let back = view(called);
            let peer = &world.peers[called];
            let (token, unread) = before.back.expect("a backend that was called is watched");
            let over_first = |ready: Ready| ready.is_hup() && unread == 0;
            let failed = match cause {
                Cause::Timer(of) => of == token,
                Cause::Event(of, ready) if of == token => over_first(ready),
                _ => peer.refused && back.error.is_none(),
            };
            if failed {
                // A backend that accepted and left without a byte may be charged.
                let certain = peer.refused || matches!(cause, Cause::Timer(_));
                charge = Some((back.peer, certain));
            } else if is_event(token) {
                session.up = true;
                session.heard = self.now;
            }
        }

        // The failures that it counted.
        let mut unreachable = false;
        for (index, backend) in service.backends.iter().enumerate() {
            let backend = backend.borrow();
            let answered = session.up
                && !before.up
                && called.is_some_and(|called| view(called).peer == backend.address);
            let base = if answered { 0 } else { before.failures[index] };
            let charged = match charge {
                Some((address, certain)) if address == backend.address => match certain {
                    true => 1..=1,
                    false => 0..=1,
                },
                _ => 0..=0,
            };
            let failed_at_once = self.unplugged.contains(&backend.address)
                && backend.failures == base + charged.end() + 1;
            unreachable |= failed_at_once;
            assert!(
                failed_at_once
                    || (backend.failures >= base && charged.contains(&(backend.failures - base))),
                "client {client}: {} has {} failures after {cause:?}, and had {}. The connect \
                 {} it in the meantime",
                backend.address,
                backend.failures,
                before.failures[index],
                match (answered, charge) {
                    (true, _) => "succeeded for",
                    (_, Some((address, _))) if address == backend.address => "failed for",
                    _ => "says nothing of",
                }
            );
        }

        // The calls that it made.
        let new_dials = &session.dials[before.dials..];
        assert!(
            new_dials.len() <= 1,
            "client {client} is sent to two backends"
        );
        if let Some(dial) = new_dials.first() {
            session.dialed = self.now;
            session.up = false;
            assert!(
                valid && front.read >= prelude,
                "client {client} is sent to a backend before its header is known"
            );
            assert!(
                before.dials == 0 || charge.is_some(),
                "client {client} is sent to another backend, and {} did not fail",
                view(session.dials[before.dials - 1]).peer
            );
            assert!(
                session.dials.len() <= self.attempts as usize,
                "client {client} is sent to backend {dial} after {} attempts, and may have {}",
                before.dials,
                self.attempts
            );
            sometimes!(before.dials > 0, RETRIED);
            if before.dials == 0
                && let Some(limit) = service.per_address
            {
                let others = self.of_address(&world, client, source);
                assert!(
                    others < limit,
                    "client {client} is sent to a backend, and its address already has {others}"
                );
            }
        }
        let back = session.dials.last().map(|dial| view(*dial));
        let read = front.read + back.as_ref().map_or(0, |back| back.read);
        if read != before.read {
            session.heard = self.now;
        }

        // Its end.
        if !over {
            assert!(
                charge.is_none_or(|(_, certain)| !certain) || !new_dials.is_empty(),
                "client {client} stays without a backend"
            );
            self.live.insert(client, session);
            return;
        }
        let can_call = service
            .backends
            .iter()
            .any(|backend| backend.borrow().can_open(now));
        let refused = charge.is_some_and(|(_, certain)| certain);
        let hello_deadline = session.opened + self.hello_timeout;
        let hello_is_late = service.hello && session.dials.is_empty() && self.now >= hello_deadline;
        let peer = &world.peers[client];
        let because = match cause {
            Cause::Kill => "the worker was told to",
            Cause::Timer(token) => {
                let (deadline, because) = if token != session.token {
                    match before.up {
                        true => (session.heard + self.back_timeout, IDLE),
                        false => (session.dialed + self.connect_timeout, UNANSWERED),
                    }
                } else if service.hello && session.dials.is_empty() {
                    (hello_deadline, LATE_HELLO)
                } else {
                    (session.heard + self.front_timeout, IDLE)
                };
                assert!(
                    deadline < self.now + TICK,
                    "client {client} times out at {:?}, and it had until {deadline:?}",
                    self.now
                );
                sometimes!(because == IDLE, IDLE);
                sometimes!(because == UNANSWERED, UNANSWERED);
                sometimes!(because == LATE_HELLO, LATE_HELLO);
                because
            }
            Cause::Event(..) if peer.reset => "the client reset the connection",
            Cause::Event(..) if unreachable => "a backend cannot be reached",
            // Its last bytes may come in the turn that finds the timer due.
            Cause::Event(..) if hello_is_late => LATE_HELLO,
            Cause::Event(..) if front.read < prelude || !valid => {
                sometimes!(!valid && !peer.ended, REFUSED);
                assert!(
                    (peer.ended && peer.sent < prelude) || (!valid && front.read > 0),
                    "client {client} is closed on a good start"
                );
                REFUSED
            }
            Cause::Event(..) if refused => {
                let exhausted = session.dials.len() >= self.attempts as usize || !can_call;
                assert!(
                    exhausted,
                    "client {client} is closed after {} attempts, and may have {}",
                    session.dials.len(),
                    self.attempts
                );
                sometimes!(exhausted, EXHAUSTED);
                EXHAUSTED
            }
            Cause::Event(..) => match session.dials.last() {
                None => {
                    let others = self.of_address(&world, client, source);
                    let limited = service.per_address.is_some_and(|limit| others >= limit);
                    sometimes!(limited, LIMITED);
                    sometimes!(!limited && !can_call, NOBODY);
                    match (limited, can_call) {
                        (true, _) => LIMITED,
                        (false, false) => NOBODY,
                        (false, true) => {
                            assert!(
                                service.hello && peer.ended,
                                "client {client} is closed without a call to a backend"
                            );
                            "the client left before its backend was called"
                        }
                    }
                }
                Some(dial) => {
                    let backend = &world.peers[*dial];
                    let back = view(*dial);
                    let request = front.read + backend.hears.first.len() - prelude;
                    let requested = front.read == peer.sent && back.written == request;
                    let responded = front.written == backend.sent;
                    if backend.is_over() {
                        let took_no_header = back.written < backend.header;
                        assert!(
                            backend.reset || responded || peer.is_over() || took_no_header,
                            "client {client} got {} of the {} bytes of a backend that ended",
                            front.written,
                            backend.sent
                        );
                        sometimes!(responded && backend.ended && backend.sent > 0, RESPONDED);
                        RESPONDED
                    } else {
                        assert!(peer.ended, "client {client} is closed, and nobody left");
                        // A ClientHello alone gets nothing: its session does not
                        // outlive its client while it waits for a backend.
                        let useless = service.hello && !before.up;
                        assert!(
                            requested || useless,
                            "a backend got {} of the {} bytes that are for it, and client \
                             {client} only ended its stream",
                            back.written,
                            backend.hears.first.len() + peer.sent - prelude
                        );
                        sometimes!(requested && peer.sent > prelude, DRAINED);
                        DRAINED
                    }
                }
            },
        };
        // A client that said something is counted once, whatever the end. One that
        // only knocked, as a health check does, is not.
        if service.hello && !matches!(cause, Cause::Kill) {
            let front_is_late = matches!(cause, Cause::Timer(token) if token == session.token);
            let expected = usize::from(peer.sent > 0 || front_is_late);
            assert_eq!(
                session.verdicts, expected,
                "verdicts on the ClientHello of client {client}, which sent {} bytes",
                peer.sent
            );
        }
        cx.record(Event::Closed { client, because });
        self.closed
            .extend(session.dials.into_iter().chain([client]));
    }

    /// The sessions that closed are gone, with their connections: what they handed
    /// over arrives, unless a reset cuts it.
    fn bury(&mut self) {
        let mut world = self.world.borrow_mut();
        for who in std::mem::take(&mut self.closed) {
            let peer = &mut world.peers[who];
            receive(who, peer, usize::MAX, &self.network);
            let view = self.network.connection(peer.id);
            assert!(
                !view.held,
                "a session closed, and kept the connection of {who}"
            );
            let cut = view.ending == Some(Ending::Reset) && peer.received < view.written;
            assert!(
                cut || peer.reset || peer.refused || peer.received == view.written,
                "peer {who} received {} of {} bytes",
                peer.received,
                view.written
            );
            sometimes!(cut && !peer.is_over(), CUT);
            world.active.retain(|active| *active != who);
            world.clients.remove(&who);
        }
    }

    /// How many other sessions of the same cluster this address has at a backend.
    fn of_address(&self, world: &World, client: usize, source: IpAddr) -> u64 {
        let service = world.clients[&client].service;
        let is_same = |other: &usize| {
            let client = &world.clients[other];
            client.service == service && client.source == source
        };
        let others = self.live.iter().filter(|(other, session)| {
            **other != client && is_same(other) && !session.dials.is_empty()
        });
        others.count() as u64
    }

    /// Nothing is left to serve: each session waits for somebody.
    fn check_sleep(&self) {
        let world = self.world.borrow();
        for (client, session) in &self.live {
            let peer = &world.peers[*client];
            let front = self.view(*client);
            let Client {
                header, prelude, ..
            } = world.clients[client];
            let Some(dial) = session.dials.last() else {
                // A header to relay that is longer than a buffer.
                let is_full = front.read == self.buffer && front.read < header;
                assert!(
                    (front.unread == 0 || is_full) && front.read < prelude && !peer.is_over(),
                    "client {client} sleeps before a backend was called: {front:?}"
                );
                continue;
            };
            let backend = &world.peers[*dial];
            let back = self.view(*dial);
            if back.phase == Phase::Connecting {
                continue;
            }
            let request = front.read + backend.hears.first.len() - prelude;
            let to_backend = front.unread + request - back.written;
            let to_client = back.unread + back.read - front.written;
            let sleeps = format!("client {client} sleeps, {front:?}, {back:?}");
            assert!(back.held, "{sleeps}, without a backend");
            assert!(
                to_backend == 0 || back.waits_for_room || backend.is_over(),
                "{sleeps}, with {to_backend} bytes for its backend"
            );
            // The session listens to a backend once it took its PROXY header.
            let listens = back.written >= backend.header;
            assert!(
                to_client == 0 || front.waits_for_room || peer.is_over() || !listens,
                "{sleeps}, with {to_client} bytes for it"
            );
            // A client that ended its stream may still read what is on its way.
            let reads = front.waits_for_room && !peer.reset;
            assert!(
                !peer.is_over() || (to_backend > 0 && !backend.is_over()) || reads,
                "{sleeps}, and it left"
            );
            assert!(
                !backend.is_over() || (to_client > 0 && !peer.reset),
                "{sleeps}, and its backend left"
            );
            sometimes!(to_backend + to_client > 0, BLOCKED);
        }
    }

    /// The timers that are due were served.
    fn check_missed_timeouts(&self) {
        let world = self.world.borrow();
        for (client, session) in &self.live {
            let service = &self.services[world.clients[client].service];
            let front = match service.hello && session.dials.is_empty() {
                true => session.opened + self.hello_timeout,
                false => session.served + self.front_timeout,
            };
            let back = match (session.dials.is_empty(), session.up) {
                (true, _) => front,
                (false, false) => session.dialed + self.connect_timeout,
                (false, true) => session.served + self.back_timeout,
            };
            let deadline = front.min(back) + TICK;
            assert!(
                self.now < deadline,
                "client {client} is still there at {:?}, and had until {deadline:?}",
                self.now
            );
        }
    }

    /// How many ClientHellos the proxy counted, good or bad.
    fn count_verdicts(&self) -> usize {
        let metrics = METRICS.with_borrow_mut(|metrics| metrics.dump_local_proxy_metrics());
        let is_verdict = |name: &str| {
            name == names::tcp::sni_preread::ROUTED || name.contains("sni_preread.rejected")
        };
        let verdicts = metrics.iter().filter(|(name, _)| is_verdict(name));
        verdicts
            .map(|(name, metric)| match metric.inner {
                Some(Inner::Count(count)) => count as usize,
                ref other => panic!("{name} is {other:?}"),
            })
            .sum()
    }

    fn check_gauges(&self) {
        let up = self.live.values().filter(|session| session.up).count();
        let metrics = METRICS.with_borrow_mut(|metrics| metrics.dump_local_proxy_metrics());
        let gauge = |name: &str| match metrics.get(name).and_then(|metric| metric.inner.as_ref()) {
            None => 0,
            Some(Inner::Gauge(value)) => *value as usize,
            Some(other) => panic!("{name} is {other:?}"),
        };
        let states = [
            names::protocol::TCP,
            names::protocol::PROXY_SEND,
            names::protocol::PROXY_RELAY,
            names::protocol::PROXY_EXPECT,
            names::tcp::sni_preread::ACTIVE,
        ];
        let open: usize = states.into_iter().map(gauge).sum();
        assert_eq!(
            open,
            self.live.len(),
            "sessions, by the gauges of their states"
        );
        assert_eq!(gauge(names::backend::CONNECTIONS), up, "connected backends");
    }

    fn pass(&mut self, time: Duration, cx: &mut Cx<'_, Self>) {
        self.now += time;
        self.clock.advance(time);
        cx.record(Event::Now(self.now));
    }
}

impl fmt::Debug for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = [(self.header, "header "), (self.hello, "hello ")];
        let before: String = names
            .iter()
            .filter_map(|(has, name)| has.then_some(*name))
            .collect();
        write!(
            f,
            "{} at {}: takes {before}then bytes, sends {:?} first to {} backends, {:?} per address",
            self.cluster,
            self.address,
            self.outbound,
            self.backends.len(),
            self.per_address
        )
    }
}

impl Service {
    fn failures(&self) -> Vec<usize> {
        let failures = |backend: &Rc<RefCell<Backend>>| backend.borrow().failures;
        self.backends.iter().map(failures).collect()
    }
}

/// Few addresses, so that several clients have the same one.
fn client_address(rng: &mut Rng, v6: bool) -> SocketAddr {
    let host = 1 + rng.below(3) as u16;
    let port = 1024 + rng.below(50_000) as u16;
    match v6 {
        true => (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, host), port).into(),
        false => (Ipv4Addr::new(192, 0, 2, host as u8), port).into(),
    }
}

/// The PROXY header of a client: its bytes, the address that it gives, and whether
/// it is well formed.
fn header(
    rng: &mut Rng,
    peer: SocketAddr,
    destination: SocketAddr,
) -> (Vec<u8>, Option<IpAddr>, bool) {
    let source = client_address(rng, peer.is_ipv6());
    let most = *rng.pick(&[0, 30, 180, 400]).expect("not empty");
    // One addition of the type `PP2_TYPE_NOOP`.
    let additions = match rng.below(most + 1) as usize {
        0 => Vec::new(),
        size => [vec![4], sized(2, vec![0; size])].concat(),
    };
    let proxy = proxy_header(PROXY, source, destination, &additions);
    match rng.below(12) {
        0 | 1 => (
            proxy_header(LOCAL, source, destination, &additions),
            None,
            true,
        ),
        2 => {
            // No address at all.
            let bytes = [&proxy[..13], &[0], &sized(2, additions)[..]].concat();
            (bytes, None, true)
        }
        3 => {
            let mut bytes = proxy;
            let index = rng.below(12) as usize;
            bytes[index] ^= 0x20;
            (bytes, None, false)
        }
        4 => {
            // Shorter than two addresses.
            let bytes = [&proxy[..14], &sized(2, vec![9; rng.below(12) as usize])].concat();
            (bytes, None, false)
        }
        _ => (proxy, Some(source.ip()), true),
    }
}

impl Model for Worker {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let start = Instant::now();
        let clock = GivenClock::new(start, SystemTime::UNIX_EPOCH);
        TIMER.set(timer::Builder::default().build_at(start));
        METRICS.with_borrow_mut(|metrics| metrics.clear_local());

        let sizes = [16, 64, 300, 300, 5_000];
        let mut size = || *rng.pick(&sizes).expect("not empty");
        let network = SimNetwork::new(size(), size());
        let buffer = *rng.pick(&[128, 128, 600, 4_096]).expect("not empty");
        let sessions = SessionManager::new(Slab::with_capacity(100), 100, 0, 0, 0, 32, 64);
        let pool = Rc::new(RefCell::new(Pool::with_capacity(1, 2 * SESSIONS, buffer)));
        let backends = Rc::new(RefCell::new(BackendMap::with_seed(rng.next_u64())));
        let mut proxy = TcpProxy::new(
            network.clone(),
            Rc::clone(&sessions),
            Rc::clone(&pool),
            Rc::clone(&backends),
        );
        let mut timeout = || Duration::from_secs(1 + rng.below(8));
        let (front_timeout, back_timeout) = (timeout(), timeout());
        let (connect_timeout, hello_timeout) = (timeout(), timeout());
        let attempts = 1 + rng.below(3) as u32;
        sessions.borrow_mut().max_connection_attempts = attempts;
        let seconds = |timeout: Duration| timeout.as_secs() as u32;

        let mut services = Vec::new();
        for index in 0..1 + rng.below(4) {
            let hello = rng.chance(1, 3);
            let (asked, outbound) = *rng
                .pick(&[
                    (None, Outbound::Nothing),
                    (Some(ProxyProtocolConfig::SendHeader), Outbound::Own),
                    (Some(ProxyProtocolConfig::ExpectHeader), Outbound::Nothing),
                    (Some(ProxyProtocolConfig::RelayHeader), Outbound::Relayed),
                ])
                .expect("not empty");
            let header = match hello {
                true => rng.chance(1, 2),
                false => matches!(
                    asked,
                    Some(ProxyProtocolConfig::ExpectHeader | ProxyProtocolConfig::RelayHeader)
                ),
            };
            let address: SocketAddr = match rng.chance(1, 4) {
                true => (Ipv6Addr::LOCALHOST, 8_000 + index as u16).into(),
                false => (Ipv4Addr::LOCALHOST, 8_000 + index as u16).into(),
            };
            let cluster = format!("cluster-{index}");
            let per_address = rng.chance(1, 3).then(|| 1 + rng.below(2));
            let config = TcpListenerConfig {
                address: address.into(),
                expect_proxy: header,
                front_timeout: seconds(front_timeout),
                back_timeout: seconds(back_timeout),
                connect_timeout: seconds(connect_timeout),
                sni_preread_timeout: Some(seconds(hello_timeout)),
                ..Default::default()
            };
            let listener = sessions
                .borrow_mut()
                .add_listener_slot(Protocol::TCPListen, |token| {
                    proxy.add_listener(config, token)
                })
                .expect("a listener");
            proxy.add_cluster(Cluster {
                cluster_id: cluster.clone(),
                proxy_protocol: asked.map(Into::into),
                load_balancing: LoadBalancingAlgorithms::RoundRobin.into(),
                max_connections_per_ip: per_address,
                ..Default::default()
            });
            proxy
                .add_tcp_front(RequestTcpFrontend {
                    cluster_id: cluster.clone(),
                    address: address.into(),
                    sni: hello.then(|| cluster.clone()),
                    ..Default::default()
                })
                .expect("a frontend");
            let mut backends = backends.borrow_mut();
            for host in 1..=1 + rng.below(3) as u8 {
                let address = (Ipv4Addr::new(10, 0, index as u8, host), 80).into();
                let id = format!("backend-{index}-{host}");
                let backend = Backend::new_at(&id, address, None, None, None, start);
                backends.add_backend(&cluster, backend);
            }
            services.push(Service {
                backends: backends.backends[&cluster[..]].backends().to_vec(),
                cluster,
                address,
                listener,
                header,
                hello,
                outbound,
                per_address,
            });
        }

        let every = [
            Move::Answer,
            Move::Send,
            Move::Send,
            Move::Receive,
            Move::Receive,
            Move::End,
            Move::Reset,
        ];
        let mut moves: Vec<Move> = every.into_iter().filter(|_| rng.chance(2, 3)).collect();
        if moves.is_empty() {
            moves.push(Move::Send);
        }
        let amounts = [0, 10, 200, 3_000].into_iter();
        let mut amounts: Vec<u64> = amounts.filter(|_| rng.chance(1, 2)).collect();
        if amounts.is_empty() {
            amounts.push(3_000);
        }
        let services = Rc::new(services);
        let world = Rc::new(RefCell::new(World {
            rng: rng.fork(),
            peers: Vec::new(),
            active: Vec::new(),
            serving: None,
            calls: 0,
            services: Rc::clone(&services),
            clients: BTreeMap::new(),
            amounts,
            refusals: *rng.pick(&[0, 10, 50, 90]).expect("not empty"),
            restless: *rng.pick(&[0, 5, 30]).expect("not empty"),
            moves,
            notes: Vec::new(),
        }));
        let others = Rc::clone(&world);
        network.meanwhile(move |network| others.borrow_mut().meanwhile(network));

        let prompt = *rng.pick(&[0, 30, 90]).expect("not empty");
        let config = format!(
            "{services:#?}, attempts {attempts}, pool buffers of {buffer}, front \
             {front_timeout:?}, back {back_timeout:?}, connect {connect_timeout:?}, hello \
             {hello_timeout:?}"
        );
        cx.record(Event::Config(config));
        Worker {
            network,
            world,
            services,
            proxy: Rc::new(RefCell::new(proxy)),
            sessions,
            pool,
            live: BTreeMap::new(),
            closed: Vec::new(),
            verdicts: 0,
            unplugged: BTreeSet::new(),
            buffer,
            attempts,
            front_timeout,
            back_timeout,
            connect_timeout,
            hello_timeout,
            prompt,
            start,
            now: Duration::ZERO,
            poll_at: None,
            clock,
        }
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Connect,
            Action::Answer,
            Action::Send,
            Action::Receive,
            Action::End,
            Action::Reset,
            Action::Unplug,
            Action::Kill,
            Action::Turn,
            Action::Wait,
            Action::Rest,
        ]
    }

    fn weight(action: Action, phase: Stage) -> u32 {
        match (action, phase) {
            (Action::Connect, Stage::Chaos) => 8,
            (Action::Reset | Action::Kill | Action::Unplug, Stage::Chaos) => 2,
            (Action::Connect | Action::Reset | Action::Kill | Action::Unplug, _) => 0,
            (Action::Answer, _) => 12,
            (Action::Send, _) => 25,
            (Action::Receive, _) => 15,
            (Action::End, _) => 4,
            (Action::Turn, _) => 25,
            (Action::Wait, _) => 8,
            (Action::Rest, _) => 5,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        let play = |what| self.world.borrow_mut().play(what, &self.network);
        match action {
            Action::Answer => play(Move::Answer),
            Action::Send => play(Move::Send),
            Action::Receive => play(Move::Receive),
            Action::End => play(Move::End),
            Action::Reset => play(Move::Reset),
            Action::Connect => self.open(cx),
            Action::Unplug => {
                let service = cx.rng().index(self.services.len()).expect("a service");
                let backends = &self.services[service].backends;
                let backend = cx.rng().pick(backends).expect("a backend");
                let address = backend.borrow().address;
                let reachable = self.unplugged.remove(&address);
                if !reachable {
                    self.unplugged.insert(address);
                }
                let error = (!reachable).then_some(ErrorKind::NetworkUnreachable);
                self.network.fail_dials(address, error);
                cx.record(Event::Unplugged(address, !reachable));
            }
            Action::Kill => {
                if let Some(index) = cx.rng().index(self.live.len()) {
                    let token = self.live.values().nth(index).expect("in range").token;
                    let session = self.session(token).expect("an open session");
                    self.serve(Cause::Kill, &session, cx);
                    drop(session);
                    self.bury();
                }
            }
            Action::Turn => {
                self.turn(cx);
            }
            Action::Wait => {
                // The wheel answers with the end of time when no timer is armed.
                let next = self.poll_at.map_or(Duration::ZERO, |date| {
                    let next = date.saturating_duration_since(self.start + self.now);
                    next.min(Duration::from_secs(60))
                });
                let time = match cx.rng().below(4) {
                    0 => Duration::from_millis(cx.rng().below(3_000)),
                    1 => next + Duration::from_millis(cx.rng().below(3_000)),
                    _ => next,
                };
                self.pass(time, cx);
                self.turn(cx);
            }
            Action::Rest => self.rest(cx),
        }
        self.flush(cx);
        if cx.rng().chance(self.prompt, 100) {
            self.turn(cx);
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    fn calm(&mut self, cx: &mut Cx<'_, Self>) {
        for address in std::mem::take(&mut self.unplugged) {
            self.network.fail_dials(address, None);
            cx.record(Event::Unplugged(address, false));
        }
    }

    fn check(&mut self) {
        let connections = self.network.connections();
        let held = |dialed: bool| {
            let held = connections.iter().filter(|(_, view)| view.held);
            held.filter(|(_, view)| view.dialed == dialed).count()
        };
        let live = self.live.len();
        assert_eq!(held(false), live, "clients that the proxy holds");
        assert_eq!(self.pool.borrow().inner.used(), 2 * live, "buffers in use");
        let world = self.world.borrow();
        let sessions = self.sessions.borrow();
        assert_eq!(sessions.nb_connections, live, "sessions that are counted");
        assert_eq!(
            sessions.slab.len(),
            self.services.len() + live + held(true),
            "tokens in use"
        );
        for (index, service) in self.services.iter().enumerate() {
            for backend in &service.backends {
                let backend = backend.borrow();
                let called = connections
                    .iter()
                    .filter(|(_, view)| view.dialed && view.held && view.peer == backend.address);
                assert_eq!(
                    backend.active_connections,
                    called.count(),
                    "connections to {}",
                    backend.address
                );
            }
            let mut addresses: BTreeMap<IpAddr, u64> = BTreeMap::new();
            for (client, session) in &self.live {
                let client = &world.clients[client];
                if client.service == index {
                    let counted = addresses.entry(client.source).or_default();
                    *counted += u64::from(!session.dials.is_empty());
                }
            }
            for (address, count) in addresses {
                let over = |limit: u64| {
                    let nobody = Token(usize::MAX);
                    let limit = Some(limit);
                    sessions.cluster_ip_at_limit(nobody, &service.cluster, &address, limit)
                };
                assert!(
                    !over(count + 1) && (count == 0 || over(count)),
                    "{address} has {count} sessions on {}",
                    service.cluster
                );
            }
        }
    }

    fn converged(&self) -> Result<(), String> {
        match self.live.is_empty() {
            true => Ok(()),
            false => Err(format!("open: {:?}", self.live.keys())),
        }
    }

    fn finish(&mut self) {
        self.check_gauges();
        let far = self.start + self.now + Duration::from_secs(3_600);
        let left = TIMER.with_borrow_mut(|timer| timer.poll_at(far));
        assert_eq!(left, None, "a timer outlived every session");
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            RETRIED, EXHAUSTED, LIMITED, NOBODY, DRAINED, RESPONDED, BLOCKED, REFUSED, IDLE,
            UNANSWERED, LATE_HELLO, REUSED, CUT,
        ]
    }

    fn describe(&self) -> String {
        let mut state = format!("at {:?}", self.now);
        let world = self.world.borrow();
        for (client, session) in &self.live {
            write!(state, "\nclient {client}: {session:?}").expect("a string takes it");
            for who in session.dials.iter().chain([client]) {
                let peer = &world.peers[*who];
                let view = self.network.connection(peer.id);
                write!(
                    state,
                    "\n  {who}: sent {} of {}, received {}, ended {}, reset {}, {view:?}",
                    peer.sent, peer.total, peer.received, peer.ended, peer.reset
                )
                .expect("a string takes it");
            }
        }
        state
    }
}

fn walk() -> Walk<Worker> {
    // No message and nothing to crash: every step is one of the actions.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(100)
        .settle_rounds(200)
}

#[test]
fn tcp_session_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn tcp_session_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
