//! A random walk ([`moonpool_walk`]) over whole TCP sessions: [`TcpProxy`] and its
//! sessions run as in a worker, on a network held in memory ([`sozu_runtime_moonpool::net`]).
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
//! 4. **A connect that fails**, at once or later, is charged to the backend that was
//!    called, once, and its cluster counts it. The session calls again while it has
//!    attempts left and a backend to call.
//! 5. **Timeouts** close a session when they are due, not before, and not long
//!    after.
//! 6. **Accounts.** Buffers, tokens, connections, limits per address and gauges
//!    follow the sessions after every step. A client that sent something where a
//!    ClientHello is expected is counted once, as routed or as rejected. A session that
//!    may call a backend has one line in the access log, whoever ends it.
//! 7. **A soft stop** leaves to a session, whatever it waits for, the time that its
//!    listener gives and no more.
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
//! The `splice(2)` twins of `Pipe` (`crates/proto/src/protocol/pipe.rs`), which need
//! descriptors, and what a pipe does behind TLS or once a WebSocket upgrade handed it
//! bytes that it did not read itself.
//!
//! # How it is driven
//!
//! A step of the walk is a step of one peer, of the clock, or of the event loop,
//! which takes the events of the simulated kernel and serves them as a worker does
//! ([`EventLoop`]). The peers also move while a session works, between two of its
//! system calls.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    fmt::{self, Write},
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    rc::Rc,
    time::Duration,
};

use moonpool_walk::{Cx, Model, Phase as Stage, Rng, Walk, sometimes};
use sozu_command_lib::{
    proto::command::{
        Cluster, LoadBalancingAlgorithms, ObserveMode, ProxyProtocolConfig, RequestTcpFrontend,
        TcpListenerConfig,
    },
    ready::Ready,
};
use sozu_proto::{
    Protocol, ProxyConfiguration, Token,
    backends::{Backend, BackendMap, PassiveDetection},
    clock,
    metrics::names::{self, tcp::sni_preread},
    pool::Pool,
    retry::RetryPolicy,
    server::ListenToken,
    tcp::TcpProxy,
    turn::SharedSession,
};
use sozu_runtime_moonpool::net::{ConnectionId, ConnectionView, Ending, Phase, SimNetwork};
use sozu_sim::{
    Campaign, Speech,
    event_loop::{self, Cause, EventLoop},
    opening::{LOCAL, PROXY, client_hello, proxy_header, sized},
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

/// What the proxy counts of a ClientHello, once.
const VERDICTS: [&str; 12] = [
    sni_preread::ROUTED,
    sni_preread::REJECTED_NOT_TLS,
    sni_preread::REJECTED_MALFORMED_RECORD,
    sni_preread::REJECTED_MALFORMED_HANDSHAKE,
    sni_preread::REJECTED_FRAGMENTED,
    sni_preread::REJECTED_TOO_LARGE,
    sni_preread::REJECTED_NO_SNI,
    sni_preread::REJECTED_ECH_OUTER_ABSENT,
    sni_preread::REJECTED_SNI_UNMATCHED,
    sni_preread::REJECTED_ALPN_UNMATCHED,
    sni_preread::REJECTED_PROXY_HEADER_INVALID,
    sni_preread::REJECTED_FRONT_CLOSED,
];

/// How many ClientHellos the proxy counted so far, good and bad.
fn count_verdicts() -> [i64; 2] {
    let counts = event_loop::metrics(&VERDICTS);
    let routed = counts.get(sni_preread::ROUTED).copied().unwrap_or(0);
    [routed, counts.values().sum::<i64>() - routed]
}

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
    /// The address that its clients call, when something in front translates it.
    public_address: Option<SocketAddr>,
    listener: Token,
    /// Whether its clients begin with a PROXY header.
    header: bool,
    /// Whether they are routed on the name in their ClientHello, which comes next.
    hello: bool,
    outbound: Outbound,
    per_address: Option<u64>,
    /// How long a soft stop leaves to its sessions.
    drain: Option<Duration>,
    /// Whether the resets of its backends count as failures.
    observed: bool,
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
    /// The proxy still had its side open when it reset the connection.
    broke_off: bool,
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
            broke_off: false,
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
    /// Its address, and the one that it called: those that its PROXY header gives, or the
    /// two ends of its connection. The limits count it for the first one.
    source: SocketAddr,
    called: SocketAddr,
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
                service,
                source,
                called,
                header,
                ..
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
                    let peer = network.connection(self.peers[client].id).peer;
                    sometimes!(source != peer, NAMED);
                    proxy_header(PROXY, source, service.told(source, called), &[])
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
                peer.broke_off = !network.connection(peer.id).send_ended;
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
    /// The worker is told to stop once its sessions are done.
    Stop,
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
    /// How many calls failed at once, without a connection.
    missed: usize,
    dialed: Duration,
    /// Whether the proxy was told that the last of them accepted.
    up: bool,
    /// How many times its ClientHello was said to be good, and bad.
    verdicts: [i64; 2],
}

/// What the accounts of the proxy said before it served a session.
struct Before {
    dials: usize,
    missed: usize,
    up: bool,
    /// The token of the backend, and how many of its bytes waited to be read.
    back: Option<(Token, usize)>,
    read: usize,
    failures: Vec<usize>,
    failing: Vec<SocketAddr>,
}

struct Worker {
    network: SimNetwork,
    world: Rc<RefCell<World>>,
    services: Rc<Vec<Service>>,
    proxy: Rc<RefCell<TcpProxy<SimNetwork>>>,
    pool: Rc<RefCell<Pool>>,
    live: BTreeMap<usize, Session>,
    /// The peers of the sessions that closed in this turn.
    closed: Vec<usize>,
    /// How many ClientHellos the proxy counted so far, good and bad.
    verdicts: [i64; 2],
    /// How many sessions its access log told of, when the last one closed.
    logged: i64,
    /// How many connects to the backends of each service failed so far.
    failed: Vec<usize>,
    /// How many sessions of each service that closed had a backend that accepted, and the
    /// bytes that the proxy read from these backends and wrote to them.
    requests: Vec<[i64; 3]>,
    /// How many of them had a backend that reset the connection.
    resets: Vec<i64>,
    unplugged: BTreeSet<SocketAddr>,

    buffer: usize,
    attempts: u32,
    front_timeout: Duration,
    back_timeout: Duration,
    connect_timeout: Duration,
    hello_timeout: Duration,
    /// The chance, in percent, that the event loop turns right after a step.
    prompt: u64,

    /// Last, so that everything above is dropped under its clock.
    event_loop: Rc<EventLoop>,
}

const PUBLIC: &str = "a backend is told the public address of a listener";
const LEFT_OUT: &str = "a public address of the other family is left out";
const NAMED: &str = "a backend is told of the client that another proxy named";
const RETRIED: &str = "a session calls another backend after a connect that failed";
const REROUTED: &str = "a session calls another backend after a connect that failed at once";
const EXHAUSTED: &str = "a session closes because no backend answers";
const SPENT: &str = "a session has no attempt left for a backend that it could call";
const LIMITED: &str = "a session closes because its address has too many";
const NOBODY: &str = "a session closes because every backend failed not long ago";
const DRAINED: &str = "a client left, and the rest of its request was handed over";
const RESPONDED: &str = "a backend left, and the rest of its response was handed over";
const BLOCKED: &str = "a session holds bytes for a peer without room";
const REFUSED: &str = "a session closes on what a client sent first";
const IDLE: &str = "a session closes because nothing moves";
const UNANSWERED: &str = "a session closes because a backend does not answer";
const LATE_HELLO: &str = "a session closes because a header or a ClientHello is late";
const LATE_CALL: &str = "a session calls its first backend in a worker that stops";
const EXPIRED: &str = "a session used up the time that a soft stop leaves it";
const CUT: &str = "the last bytes for a peer are lost, because it still sends";
const BROKE_OFF: &str = "a backend resets a connection, and that counts as a failure";
const RECOVERED: &str = "a backend that failed serves a session";

impl Worker {
    fn view(&self, who: usize) -> ConnectionView {
        self.network.connection(self.world.borrow().peers[who].id)
    }

    fn now(&self) -> Duration {
        self.event_loop.now()
    }

    fn flush(&mut self, cx: &mut Cx<'_, Self>) {
        for note in std::mem::take(&mut self.world.borrow_mut().notes) {
            cx.record(note);
        }
    }

    /// A client connects, and the worker opens its session.
    fn open(&mut self, cx: &mut Cx<'_, Self>) {
        if self.live.len() == SESSIONS || self.event_loop.stops_since().is_some() {
            return;
        }
        let rng = cx.rng();
        let service_index = rng.index(self.services.len()).expect("a service");
        let services = Rc::clone(&self.services);
        let service = &services[service_index];
        let v6 = service.address.is_ipv6();
        let address = client_address(rng, v6);
        let (header, named, good) = match service.header {
            true => header(rng, v6),
            false => (Vec::new(), None, true),
        };
        let [source, called] = named.unwrap_or([address, service.address]);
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
            source,
            called,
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
        let opened = self.proxy.borrow_mut().create_session(
            stream,
            address,
            ListenToken(service.listener.0),
            Duration::ZERO,
            Rc::clone(&self.proxy),
        );
        self.world.borrow_mut().serving = None;
        assert!(opened.is_ok(), "client {who} gets no session: {opened:?}");
        self.event_loop.opened();
        let token = self.view(who).token.expect("the proxy watches its client");
        self.live.insert(
            who,
            Session {
                token,
                opened: self.now(),
                heard: self.now(),
                served: self.now(),
                dials: Vec::new(),
                missed: 0,
                dialed: self.now(),
                up: false,
                verdicts: [0; 2],
            },
        );
        self.flush(cx);
    }

    /// One turn of the event loop. The answer says whether there was an event.
    fn turn(&mut self, cx: &mut Cx<'_, Self>) -> bool {
        let event_loop = Rc::clone(&self.event_loop);
        let some = event_loop.turn(|cause, session| self.serve(cause, session, cx));
        self.bury();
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
    fn serve(&mut self, cause: Cause, session: &SharedSession, cx: &mut Cx<'_, Self>) {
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
        let over = self.event_loop.call(cause, session);
        assert!(
            over || !matches!(cause, Cause::Timer(_)),
            "client {client}: a timer that is due does not end its session"
        );
        self.world.borrow_mut().discover(&self.network);
        self.world.borrow_mut().serving = None;
        self.flush(cx);
        self.judge(client, cause, over, &before, cx);
    }

    fn before(&self, client: usize) -> Before {
        let session = &self.live[&client];
        let service = &self.services[self.world.borrow().clients[&client].service];
        let back = session.dials.last().map(|dial| self.view(*dial));
        Before {
            dials: session.dials.len(),
            missed: session.missed,
            up: session.up,
            read: self.view(client).read + back.as_ref().map_or(0, |back| back.read),
            back: back.and_then(|back| Some((back.token?, back.unread))),
            failures: service.failures(),
            failing: service.failing(),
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
        let services = Rc::clone(&self.services);
        let world = self.world.borrow();
        let Client {
            service: number,
            source,
            prelude,
            valid,
            ..
        } = world.clients[&client];
        let service = &services[number];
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
            session.served = self.now();
        }
        // A ClientHello is judged before the session forwards bytes.
        if service.hello && !before.up {
            let before = std::mem::replace(&mut self.verdicts, count_verdicts());
            for (index, verdicts) in session.verdicts.iter_mut().enumerate() {
                *verdicts += self.verdicts[index] - before[index];
            }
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
                session.heard = self.now();
            }
        }

        // The failures that it counted.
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
            session.missed += usize::from(failed_at_once);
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
            self.failed[number] += backend.failures - base;
        }
        let counted = event_loop::count_of(&service.cluster, names::backend::CONNECTIONS_ERROR);
        assert_eq!(
            counted, self.failed[number] as i64,
            "connects to {} that failed, by its counter",
            service.cluster
        );

        // The calls that it made.
        let new_dials = &session.dials[before.dials..];
        assert!(
            new_dials.len() <= 1,
            "client {client} is sent to two backends"
        );
        let attempts = session.dials.len() + session.missed;
        assert!(
            attempts <= self.attempts as usize,
            "client {client} calls a backend {attempts} times, and may do so {} times",
            self.attempts
        );
        let missed = session.missed > before.missed;
        if !new_dials.is_empty() {
            session.dialed = self.now();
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
            let is_stopping = self.event_loop.stops_since().is_some();
            sometimes!(before.dials > 0, RETRIED);
            sometimes!(missed, REROUTED);
            sometimes!(before.dials == 0 && is_stopping, LATE_CALL);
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
            session.heard = self.now();
        }

        // Its end.
        let refused = charge.is_some_and(|(_, certain)| certain);
        if !over {
            assert!(
                !(refused || missed) || !new_dials.is_empty(),
                "client {client} stays without a backend"
            );
            self.live.insert(client, session);
            return;
        }
        let can_call = service
            .backends
            .iter()
            .any(|backend| backend.borrow().can_open(clock::now()));
        let hello_deadline = session.opened + self.hello_timeout;
        let hello_is_late =
            service.hello && session.dials.is_empty() && self.now() >= hello_deadline;
        let peer = &world.peers[client];
        let because = match cause {
            Cause::Kill => "the worker was told to",
            Cause::Stop(since) => {
                let deadline = service.drain.map(|drain| since + drain);
                assert!(
                    deadline.is_none_or(|deadline| deadline <= self.now()),
                    "a soft stop closes client {client} before its time"
                );
                sometimes!(deadline.is_some(), EXPIRED);
                "the worker stops"
            }
            Cause::Resume => unreachable!("a TCP session leaves no work for the next turn"),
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
                    deadline < self.now() + TICK,
                    "client {client} times out at {:?}, and it had until {deadline:?}",
                    self.now()
                );
                sometimes!(because == IDLE, IDLE);
                sometimes!(because == UNANSWERED, UNANSWERED);
                sometimes!(because == LATE_HELLO, LATE_HELLO);
                because
            }
            Cause::Event(..) if peer.reset => "the client reset the connection",
            Cause::Event(..) if refused || missed => {
                let spent = attempts == self.attempts as usize;
                assert!(
                    spent || !can_call,
                    "client {client} is closed after {attempts} attempts, and may have {}",
                    self.attempts
                );
                sometimes!(refused, EXHAUSTED);
                sometimes!(missed && spent && can_call, SPENT);
                EXHAUSTED
            }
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
                            responded || peer.is_over() || took_no_header,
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
        // Only a client that leaves may have a line in the access log before the session
        // knows whom to call. A whole ClientHello may come too late, or with the reset of
        // the client.
        let knows_whom_to_call = match service.hello {
            true => session.verdicts[0] > 0,
            false => valid && front.read >= prelude,
        };
        let logged = event_loop::sum_of(names::access_logs::COUNT);
        let lines = match knows_whom_to_call {
            true => 1..=1,
            false => 0..=i64::from(matches!(cause, Cause::Event(..)) && !service.hello),
        };
        assert!(
            lines.contains(&(logged - self.logged)),
            "client {client} has {} lines in the access log: {because}",
            logged - self.logged
        );
        self.logged = logged;
        // It is one request of the backend that accepted it.
        if let (true, Some(back), Some(dial)) = (session.up, back, session.dials.last()) {
            let moved = [1, back.read as i64, back.written as i64];
            for (total, more) in self.requests[number].iter_mut().zip(moved) {
                *total += more;
            }
            // A failure of this backend when it reset the connection, whatever call of the
            // proxy met that. Otherwise a success, if it sent something.
            if service.observed {
                let broke_off = world.peers[*dial].broke_off;
                self.resets[number] += i64::from(broke_off);
                let is_failing = service.failing().contains(&back.peer);
                assert!(
                    match broke_off {
                        true => is_failing,
                        false => !is_failing || back.read == 0,
                    },
                    "client {client}: {} sent {} bytes, it broke off: {broke_off}, and it is failing: \
                     {is_failing}",
                    back.peer,
                    back.read
                );
                sometimes!(broke_off, BROKE_OFF);
                sometimes!(
                    before.failing.contains(&back.peer) && !is_failing,
                    RECOVERED
                );
            }
        }
        assert_eq!(
            event_loop::count_of(&service.cluster, names::backend::PASSIVE_ERRORS_LAYER4),
            self.resets[number],
            "resets by the backends of {}, by its counter, once client {client} is closed: {because}",
            service.cluster
        );
        let counted = [
            names::backend::REQUESTS,
            names::backend::BYTES_IN,
            names::backend::BYTES_OUT,
        ]
        .map(|counter| event_loop::count_of(&service.cluster, counter));
        assert_eq!(
            counted, self.requests[number],
            "requests of {}, bytes from its backends and bytes to them, by its counters, once \
             client {client} is closed: {because}",
            service.cluster
        );
        // A client that said something is counted once, whatever the end. One that
        // only knocked, as a health check does, is not.
        if service.hello && !matches!(cause, Cause::Kill | Cause::Stop(_)) {
            let front_is_late = matches!(cause, Cause::Timer(token) if token == session.token);
            let expected = i64::from(peer.sent > 0 || front_is_late);
            assert_eq!(
                session.verdicts.iter().sum::<i64>(),
                expected,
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
    fn of_address(&self, world: &World, client: usize, source: SocketAddr) -> u64 {
        let service = world.clients[&client].service;
        let is_same = |other: &usize| {
            let client = &world.clients[other];
            client.service == service && client.source.ip() == source.ip()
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

    /// The timers that are due were served, and a worker that stops let go of the sessions
    /// whose time is up.
    fn check_missed_timeouts(&self) {
        let world = self.world.borrow();
        let since = self.event_loop.stops_since();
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
            let stop = since.map(|since| since + service.drain.unwrap_or_default());
            let deadline = stop.map_or(deadline, |stop| deadline.min(stop));
            assert!(
                self.now() < deadline,
                "client {client} is still there at {:?}, and had until {deadline:?}",
                self.now()
            );
        }
    }

    fn check_gauges(&self) {
        let up = self.live.values().filter(|session| session.up).count();
        let sum_of = |names: &[&str]| event_loop::metrics(names).values().sum::<i64>() as usize;
        let states = [
            names::protocol::TCP,
            names::protocol::PROXY_SEND,
            names::protocol::PROXY_RELAY,
            names::protocol::PROXY_EXPECT,
            sni_preread::ACTIVE,
        ];
        assert_eq!(
            sum_of(&states),
            self.live.len(),
            "sessions, by the gauges of their states"
        );
        assert_eq!(
            sum_of(&[names::backend::CONNECTIONS]),
            up,
            "connected backends"
        );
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
            "{} at {}, known as {:?}: takes {before}then bytes, sends {:?} first to {} \
             backends, {:?} per address, drains for {:?}",
            self.cluster,
            self.address,
            self.public_address,
            self.outbound,
            self.backends.len(),
            self.per_address,
            self.drain
        )
    }
}

impl Service {
    /// The address that Sōzu tells a backend that `client` called, for one that called
    /// `called`. A PROXY header has one family for its two addresses, so a public address
    /// of the other one is left out.
    fn told(&self, client: SocketAddr, called: SocketAddr) -> SocketAddr {
        let is_told = |public: &SocketAddr| public.is_ipv4() == client.is_ipv4();
        let told = self.public_address.filter(is_told);
        sometimes!(told.is_some(), PUBLIC);
        sometimes!(self.public_address.is_some() && told.is_none(), LEFT_OUT);
        told.unwrap_or(called)
    }

    fn failures(&self) -> Vec<usize> {
        let failures = |backend: &Rc<RefCell<Backend>>| backend.borrow().failures;
        self.backends.iter().map(failures).collect()
    }

    /// The backends that failed since their last success, for passive detection.
    fn failing(&self) -> Vec<SocketAddr> {
        let backends = self.backends.iter().map(|backend| backend.borrow());
        let failing = backends.filter(|backend| backend.retry_policy.current_tries() > 0);
        failing.map(|backend| backend.address).collect()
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

/// The PROXY header that comes on a connection of the family `v6`: its bytes, the
/// address of the client and the one that it called when it gives them, and whether it is
/// well formed.
fn header(rng: &mut Rng, v6: bool) -> (Vec<u8>, Option<[SocketAddr; 2]>, bool) {
    // The proxy that sends it can speak another family with its own clients.
    let v6 = v6 != rng.chance(1, 4);
    let source = client_address(rng, v6);
    let called = match v6 {
        true => (Ipv6Addr::new(0x2001, 0xdb8, 2, 0, 0, 0, 0, 9), 443).into(),
        false => (Ipv4Addr::new(198, 51, 100, 9), 443).into(),
    };
    let most = *rng.pick(&[0, 30, 180, 400]).expect("not empty");
    // One addition of the type `PP2_TYPE_NOOP`.
    let additions = match rng.below(most + 1) as usize {
        0 => Vec::new(),
        size => [vec![4], sized(2, vec![0; size])].concat(),
    };
    let proxy = proxy_header(PROXY, source, called, &additions);
    match rng.below(12) {
        0 | 1 => (proxy_header(LOCAL, source, called, &additions), None, true),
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
        _ => (proxy, Some([source, called]), true),
    }
}

impl Model for Worker {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let sizes = [16, 64, 300, 300, 5_000];
        let mut size = || *rng.pick(&sizes).expect("not empty");
        let network = SimNetwork::new(size(), size());
        let buffer = *rng.pick(&[128, 128, 600, 4_096]).expect("not empty");
        let event_loop = EventLoop::new(&network);
        let sessions = Rc::clone(&event_loop.sessions);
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
            let public_address = *rng
                .pick(&[
                    None,
                    Some((Ipv4Addr::new(203, 0, 113, 10), 443).into()),
                    Some((Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, 10), 443).into()),
                ])
                .expect("not empty");
            let cluster = format!("cluster-{index}");
            let per_address = rng.chance(1, 3).then(|| 1 + rng.below(2));
            let drain = Duration::from_secs(1 + rng.below(8));
            let drain = rng.chance(3, 4).then_some(drain);
            let config = TcpListenerConfig {
                address: address.into(),
                public_address: public_address.map(Into::into),
                expect_proxy: header,
                front_timeout: seconds(front_timeout),
                back_timeout: seconds(back_timeout),
                connect_timeout: seconds(connect_timeout),
                sni_preread_timeout: Some(seconds(hello_timeout)),
                drain_timeout_seconds: drain.map(seconds),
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
            let observed = rng.chance(1, 2);
            let passive = PassiveDetection {
                error_limit: *rng.pick(&[2, 1_000]).expect("not empty"),
                observe: match observed {
                    true => ObserveMode::Layer4,
                    false => ObserveMode::Connect,
                },
                ..Default::default()
            };
            proxy
                .add_tcp_front(RequestTcpFrontend {
                    cluster_id: cluster.clone(),
                    address: address.into(),
                    sni: hello.then(|| cluster.clone()),
                    ..Default::default()
                })
                .expect("a frontend");
            let mut backends = backends.borrow_mut();
            backends.set_passive_detection_for_cluster(&cluster, passive);
            for host in 1..=1 + rng.below(3) as u8 {
                let address = (Ipv4Addr::new(10, 0, index as u8, host), 80).into();
                let id = format!("backend-{index}-{host}");
                let backend = Backend::new_at(&id, address, None, None, None, clock::now());
                backends.add_backend(&cluster, backend);
            }
            services.push(Service {
                backends: backends.backends[&cluster[..]].backends().to_vec(),
                cluster,
                address,
                public_address,
                listener,
                header,
                hello,
                outbound,
                per_address,
                drain,
                observed,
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
        let failed = vec![0; services.len()];
        let requests = vec![[0; 3]; services.len()];
        let resets = vec![0; services.len()];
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
            pool,
            live: BTreeMap::new(),
            closed: Vec::new(),
            verdicts: [0; 2],
            logged: 0,
            failed,
            requests,
            resets,
            unplugged: BTreeSet::new(),
            buffer,
            attempts,
            front_timeout,
            back_timeout,
            connect_timeout,
            hello_timeout,
            prompt,
            event_loop,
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
            Action::Stop,
            Action::Turn,
            Action::Wait,
            Action::Rest,
        ]
    }

    fn weight(action: Action, phase: Stage) -> u32 {
        match (action, phase) {
            (Action::Connect, Stage::Chaos) => 8,
            (Action::Reset | Action::Kill | Action::Unplug, Stage::Chaos) => 2,
            (Action::Stop, Stage::Chaos) => 1,
            (Action::Connect | Action::Reset | Action::Kill | Action::Unplug, _) => 0,
            (Action::Stop, _) => 0,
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
                    let session = self.event_loop.session(token).expect("an open session");
                    self.serve(Cause::Kill, &session, cx);
                    drop(session);
                    self.bury();
                }
            }
            Action::Stop => {
                self.event_loop.stop();
                self.turn(cx);
            }
            Action::Turn => {
                self.turn(cx);
            }
            Action::Wait => {
                self.event_loop.sleep(cx.rng());
                cx.record(Event::Now(self.now()));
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
        let sessions = self.event_loop.sessions.borrow();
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
                    let counted = addresses.entry(client.source.ip()).or_default();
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
        self.event_loop.check_timers();
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            RETRIED,
            REROUTED,
            EXHAUSTED,
            SPENT,
            LIMITED,
            NOBODY,
            DRAINED,
            RESPONDED,
            BLOCKED,
            REFUSED,
            IDLE,
            UNANSWERED,
            LATE_HELLO,
            LATE_CALL,
            EXPIRED,
            CUT,
            event_loop::DROPPED,
        ]
    }

    fn describe(&self) -> String {
        let mut state = format!("at {:?}", self.now());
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
