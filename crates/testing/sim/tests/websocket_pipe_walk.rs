//! A random walk ([`moonpool_walk`]) over WebSocket sessions: a multiplexer ([`Mux`])
//! lets an upgrade pass, and a [`Pipe`] takes its two connections over, in the clear and
//! behind the TLS of [`FrontRustls`], on a network held in memory ([`sozu_sim::net`]).
//! The walk plays the clients, the backends, the event loop and the clock.
//!
//! `crates/testing/sim/tests/tcp_session_walk.rs` walks the pipe of a TCP session. This
//! one begins where no TCP session does: in the middle of a pass, on the buffers and the
//! readiness that the multiplexer leaves, with bytes that no event will announce again.
//! Some clients read a page first, so the upgrade finds a connection to a backend: its own
//! one, or one of another cluster, that the multiplexer keeps and the upgrade releases. Some
//! requests have a body, and their backend may agree before it took the end of it, which
//! then goes through the pipe.
//!
//! # What must hold
//!
//! 1. **Bytes.** What a peer receives behind the head of the other one is what that one
//!    sent there, in order and once.
//! 2. **No session sleeps with work to do.** Once no event is left, a session waits for
//!    what only a peer can do: make room for the bytes that the session holds, those that
//!    TLS already sealed included, or speak when it holds none.
//! 3. **A session closes for a reason** that its peers can see. When one of them left, the
//!    other was handed everything it sent, even when it left with a reset.
//! 4. **The end of TLS.** A client is told that nothing comes behind the last byte, once,
//!    whatever ended the session.
//! 5. **Timeouts** close a pipe when they are due, not before, and not long after.
//! 6. **Accounts.** Buffers, tokens, the connections and the requests of the backend,
//!    gauges, the bytes of the access log and its lines follow the sessions.
//! 7. **A soft stop** waits for the answer to a request under way, and leaves to a pipe,
//!    those that begin after it included, the time that its listener gives and no more.
//!
//! # What is wanted, though a peer may not like it
//!
//! A pipe does not pass on a half-close. Once a client ended its stream and what it sent is
//! handed over, the session closes, even with bytes on their way to the client. The same
//! goes for a backend. A session that the worker kills writes no access log.
//!
//! A client can end TLS right behind its request, and leave TCP open. The multiplexer
//! reads both at once and does not tell the pipe, which serves the client until
//! something else happens on its connection, or a timeout.
//!
//! # What it does not see
//!
//! The handshake of TLS, and what the multiplexer does with a request that is no upgrade:
//! a client that gets another answer than 101 is only followed to its end. A backend
//! accepts at once.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    fmt::{self, Write},
    io::{self, IoSlice},
    net::{Ipv4Addr, Shutdown, SocketAddr},
    rc::Rc,
    time::{Duration, Instant},
};

use moonpool_walk::{Cx, Model, Phase as Stage, Rng, Walk, sometimes};
use rusty_ulid::Ulid;
use sozu_command_lib::{
    proto::command::{
        Cluster, HttpListenerConfig, ListenerType, PathRule, QueryMetricsOptions,
        RequestHttpFrontend, filtered_metrics::Inner, response_content::ContentType,
    },
    ready::Ready,
    state::ClusterId,
};
use sozu_lib::{
    DrainedSession, Interest, L7Proxy, Protocol, ProxySession, SessionMetrics, SessionResult,
    SoftStopDrain, StateResult, Token,
    backends::{Backend, BackendMap},
    clock,
    http::{HttpListener, HttpProxy},
    metrics::{METRICS, names},
    pool::Pool,
    protocol::{
        Pipe, SessionState,
        mux::{self, Mux, MuxSetup},
    },
    retry::RetryPolicy,
    server::SessionManager,
    socket::{FrontRustls, SocketResult, TransportProtocol},
    timer::TimeoutContainer,
    transport::{Network, Transport},
    turn::SharedSession,
};
use sozu_sim::{
    Campaign, Speech,
    event_loop::{self, Cause, EventLoop},
    net::{ConnectionId, ConnectionView, Ending, SimNetwork, SimStream},
    tls::{Brings, Handshake, TlsClient},
};

/// `SOZU_WEBSOCKET_PIPE_SIM_SEED`, `SOZU_WEBSOCKET_PIPE_SIM_SEEDS` and
/// `SOZU_WEBSOCKET_PIPE_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "WEBSOCKET_PIPE",
    seeds: 1_000,
    steps: 400,
};

/// How many sessions may be open at once.
const SESSIONS: usize = 4;

/// The resolution of the timers of a worker.
const TICK: Duration = Duration::from_millis(100);

const LISTENER: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 8_080);

/// The two clusters, by the host that a request names, and their backends. The upgrades
/// go to the first one.
const HOSTS: [(&str, (Ipv4Addr, u16)); 2] = [
    ("a", (Ipv4Addr::new(10, 0, 0, 1), 80)),
    ("b", (Ipv4Addr::new(10, 0, 0, 2), 80)),
];

/// How many bytes the body of an upgrade request has. Half of them have none.
const BODIES: [usize; 4] = [0, 0, 100, 3_000];

/// The head of a request for an upgrade, short enough for the smallest buffer, as is the
/// one of its response.
fn request(body: usize) -> String {
    let length = match body {
        0 => String::new(),
        _ => format!("Content-Length: {body}\r\n"),
    };
    format!(
        "GET / HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n{length}\r\n"
    )
}

const RESPONSE: &[u8] =
    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n";

/// What a backend answers to a request that is no upgrade.
const PAGE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";

/// The other end of a connection of the proxy: a client, or the backend that it dialed
/// for one.
#[derive(Debug)]
struct Peer {
    id: ConnectionId,
    /// The client whose session it belongs to.
    client: usize,
    /// It answered a request, and the upgrade went to another backend: the multiplexer
    /// keeps its connection for the next request.
    is_kept: bool,
    /// How many bytes the proxy read on this connection, and wrote, before this head.
    first: (usize, usize),
    says: Speech,
    hears: Speech,
    /// How many bytes it has to say, and how many of them before it heard the head of the
    /// other one.
    total: usize,
    early: usize,
    said: usize,
    /// How many of them the proxy can read. Behind TLS, those of the records that left
    /// whole.
    sent: usize,
    /// What it heard of the head of the other one, which the proxy rewrites.
    head: Vec<u8>,
    /// How far it is in what the other one says, once that head is whole.
    heard: Option<usize>,
    /// For a client, that it was answered something else than 101.
    refused: bool,
    /// How many bytes it took off the wire for that.
    taken: usize,
    /// The proxy can know that nothing comes behind.
    ended: bool,
    /// It ended the stream of TCP.
    shut: bool,
    reset: bool,
    tls: Option<TlsClient>,
    /// How many bytes TLS took before this head.
    sealed: usize,
    /// It put its `close_notify` behind its records.
    closing: bool,
    /// It sent a record that nobody can open.
    damaged: bool,
}

impl Peer {
    /// The peer `who`, which has nothing to say behind `head`, and does not know yet who
    /// answers it.
    fn new(id: ConnectionId, client: usize, who: usize, head: &[u8]) -> Self {
        let speech = |first: &[u8]| Speech {
            first: first.to_vec(),
            who,
        };
        Peer {
            id,
            client,
            is_kept: false,
            first: (0, 0),
            total: head.len(),
            says: speech(head),
            hears: speech(&[]),
            // A backend waits for the head of its client.
            early: if who == client { head.len() } else { 0 },
            said: 0,
            sent: 0,
            head: Vec::new(),
            heard: None,
            refused: false,
            taken: 0,
            ended: false,
            shut: false,
            reset: false,
            tls: None,
            sealed: 0,
            closing: false,
            damaged: false,
        }
    }

    /// Go on with another head to say, on the same connection.
    fn again(&mut self, head: &[u8], network: &SimNetwork) {
        let view = network.connection(self.id);
        *self = Peer {
            first: (view.read, view.written),
            tls: self.tls.take(),
            sealed: self.sealed + self.said,
            taken: self.taken,
            ..Peer::new(self.id, self.client, self.says.who, head)
        };
    }

    fn is_over(&self) -> bool {
        self.ended || self.reset
    }

    /// How many bytes the proxy can read behind the head.
    fn sent_behind(&self) -> usize {
        self.sent.saturating_sub(self.says.first.len())
    }

    /// Whether it heard the whole head of the other one, and may speak WebSocket.
    fn is_upgraded(&self) -> bool {
        self.heard.is_some() && !self.refused
    }

    /// How many more bytes it may say now.
    fn left_to_say(&self) -> usize {
        let most = match (self.closing, self.is_upgraded()) {
            (true, _) => 0,
            (false, true) => self.total,
            (false, false) => self.early,
        };
        most.saturating_sub(self.said)
    }

    fn can(&self, what: Move, view: &ConnectionView) -> bool {
        let open = !self.shut && !self.reset;
        let seals = open && self.tls.is_some() && !self.closing;
        match what {
            Move::Send => open && (self.left_to_say() > 0 || !self.outgoing().is_empty()),
            Move::Receive => view.unsent > 0,
            Move::End => open,
            Move::Reset => !self.reset,
            Move::Keys => {
                let may = self.tls.as_ref().is_some_and(TlsClient::may_change_keys);
                seals && !self.damaged && may
            }
            // Not earlier: the multiplexer still reads once it told the end of TLS, and
            // rustls asserts, in a debug build, that no bad record comes then.
            Move::Damage => seals && !self.damaged && self.is_upgraded(),
        }
    }

    /// The records that did not leave.
    fn outgoing(&self) -> &[u8] {
        self.tls.as_ref().map_or(&[], TlsClient::outgoing)
    }

    /// Send some bytes: a piece of what it has to say or, behind TLS, a piece of the
    /// records that hold it.
    fn send(&mut self, rng: &mut Rng, network: &SimNetwork) -> usize {
        let left = self.left_to_say();
        let head = self.says.first.len();
        let more = match (self.outgoing().is_empty(), rng.below(4)) {
            (false, _) => 0,
            // A head is seldom in pieces, and most often alone.
            (true, 0 | 1) if self.said == 0 => head.min(left),
            (true, 2) if self.said == 0 => left,
            (true, _) => some(rng, left),
        };
        let bytes = self.says.bytes(self.said, more);
        let Some(tls) = &mut self.tls else {
            let taken = network.send(self.id, &bytes);
            self.said += taken;
            self.sent = self.said;
            return taken;
        };
        if more > 0 {
            tls.say(&bytes);
            self.said += more;
        }
        let records = tls.outgoing();
        let taken = network.send(self.id, &records[..some(rng, records.len())]);
        for brings in tls.left(taken) {
            match brings {
                Brings::Bytes(sent) => self.sent = sent - self.sealed,
                Brings::Keys => {}
                Brings::End => self.ended = true,
                Brings::Damage => self.damaged = true,
            }
        }
        taken
    }

    /// Receive bytes, and compare what comes behind the head of the other one with what
    /// that one says.
    fn receive(&mut self, who: usize, most: usize, network: &SimNetwork) -> usize {
        let wire = network.receive(self.id, most);
        self.taken += wire.len();
        let size = wire.len();
        let mut bytes = match &mut self.tls {
            None => wire,
            Some(tls) => tls.hear(&wire).unwrap_or_else(|error| {
                assert!(
                    self.damaged,
                    "client {who} cannot open what it received: {error}"
                );
                Vec::new()
            }),
        };
        if self.heard.is_none() {
            self.head.append(&mut bytes);
            let end = self.head.windows(4).position(|four| four == b"\r\n\r\n");
            let Some(end) = end else {
                return size;
            };
            bytes = self.head.split_off(end + 4);
            self.heard = Some(self.hears.first.len());
            let is_answer = self.head.starts_with(b"HTTP/1.1 ");
            self.refused = is_answer && !self.head.starts_with(b"HTTP/1.1 101 ");
        }
        if let (Some(heard), false) = (&mut self.heard, self.refused) {
            self.hears.check(who, *heard, &bytes);
            *heard += bytes.len();
        }
        size
    }
}

/// One byte, a few, some or all of `most`.
fn some(rng: &mut Rng, most: usize) -> usize {
    let size = match rng.below(4) {
        0 => 1,
        1 => 1 + rng.below(20) as usize,
        2 => 1 + rng.below(most.max(1) as u64) as usize,
        _ => most,
    };
    size.min(most)
}

/// What one peer can do.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Move {
    Send,
    Receive,
    /// End what it says, with TLS or with TCP.
    End,
    Reset,
    /// Behind TLS, take new keys and ask the proxy for new ones.
    Keys,
    /// Behind TLS, send a record that nobody can open.
    Damage,
}

/// Everybody but the proxy. It also moves while the proxy works.
struct World {
    rng: Rng,
    /// By connection, in the order they opened.
    peers: Vec<Peer>,
    /// Those that a session still serves.
    active: Vec<usize>,
    /// The client whose session the worker serves now, and the calls that its session
    /// made since.
    serving: Option<usize>,
    calls: usize,
    /// How much a peer has to say behind its head, at most: nothing, a few bytes, or more
    /// than all the buffers on the way.
    amounts: Vec<u64>,
    /// The chance, in percent, that somebody moves before a call of the proxy, and what
    /// they may do.
    restless: u64,
    moves: Vec<Move>,
    /// What happened since the last step of the walk ended.
    notes: Vec<Event>,
}

impl World {
    /// How much somebody has to say behind its head.
    fn amount(&mut self) -> usize {
        let most = *self.rng.pick(&self.amounts).expect("not empty");
        self.rng.below(most + 1) as usize
    }

    /// The proxy dialed a backend for the client that it serves.
    fn meet(&mut self, id: ConnectionId) {
        let client = self.serving.expect("a dial is made for a session");
        let who = self.peers.len();
        let request = String::from_utf8_lossy(&self.peers[client].says.first);
        let is_upgrade = request.contains("Upgrade: ");
        let head = if is_upgrade { RESPONSE } else { PAGE };
        self.peers.push(Peer::new(id, client, who, head));
        self.introduce(client, who);
        if is_upgrade {
            self.release(who);
        }
        self.notes.push(Event::Dialed { client, who });
    }

    /// A client and a backend are to hear each other.
    fn introduce(&mut self, client: usize, backend: usize) {
        self.peers[client].hears = self.peers[backend].says.clone();
        self.peers[backend].hears = self.peers[client].says.clone();
    }

    /// Somebody who has an upgrade to ask for, or to agree to, is free to do so, and to
    /// speak behind it.
    fn release(&mut self, who: usize) {
        let more = self.amount();
        self.peers[who].total += more;
        self.active.push(who);
        self.notes.push(Event::Released { who, more });
    }

    /// The backend of a client: the one that was dialed last.
    fn backend_of(&self, client: usize) -> Option<usize> {
        let mut dialed = (client + 1..self.peers.len()).rev();
        dialed.find(|who| self.peers[*who].client == client && !self.peers[*who].is_kept)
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

    fn can(&self, who: usize, what: Move, network: &SimNetwork) -> bool {
        let peer = &self.peers[who];
        peer.can(what, &network.connection(peer.id))
    }

    /// Someone who can make this move makes it.
    fn play(&mut self, what: Move, network: &SimNetwork) {
        let able = self.active.iter().copied();
        let able: Vec<usize> = able.filter(|who| self.can(*who, what, network)).collect();
        if let Some(who) = self.rng.pick(&able).copied() {
            self.step(who, what, network);
        }
    }

    /// A client and its backend take what is there for them, and send what is left of
    /// their heads. The answer says whether they could.
    fn greet(&mut self, client: usize, network: &SimNetwork) -> bool {
        let mut moved = false;
        for who in [Some(client), self.backend_of(client)]
            .into_iter()
            .flatten()
        {
            for what in [Move::Receive, Move::Send] {
                let peer = &self.peers[who];
                let is_due = what == Move::Receive || peer.sent < peer.says.first.len();
                if is_due && self.can(who, what, network) {
                    self.step(who, what, network);
                    moved = true;
                }
            }
        }
        moved
    }

    fn step(&mut self, who: usize, what: Move, network: &SimNetwork) {
        let (rng, peer) = (&mut self.rng, &mut self.peers[who]);
        let step = match (what, &mut peer.tls) {
            (Move::Send, _) => Step::Sent(peer.send(rng, network)),
            (Move::Receive, _) => {
                let most = match rng.below(3) {
                    0 => 1 + rng.below(20) as usize,
                    _ => usize::MAX,
                };
                Step::Received(peer.receive(who, most, network))
            }
            (Move::End, Some(tls)) if !peer.closing && rng.chance(2, 3) => {
                tls.end();
                peer.closing = true;
                Step::SaidTheEnd
            }
            (Move::End, _) => {
                (peer.ended, peer.shut) = (true, true);
                network.end(peer.id);
                Step::Ended
            }
            (Move::Reset, _) => {
                peer.reset = true;
                network.reset(peer.id);
                Step::Reset
            }
            (Move::Keys, Some(tls)) => {
                tls.change_keys();
                Step::ChangedKeys
            }
            (Move::Damage, Some(tls)) => {
                tls.damage();
                Step::DamagedRecord
            }
            (Move::Keys | Move::Damage, None) => unreachable!("only TLS has records"),
        };
        self.notes.push(Event::Peer { who, step });
    }
}

/// What passed through the connection of a client, in bytes of the application.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    read: usize,
    written: usize,
    /// Whether TLS holds bytes for the client.
    holds_records: bool,
    /// Whether they were offered to the client since they are there, and it had no room.
    no_room: bool,
    /// Whether the proxy gave up on them, for a client that does not read.
    gave_up: bool,
}

/// The connection of a client.
struct Link {
    wire: Wire,
    seen: Rc<Cell<Seen>>,
}

enum Wire {
    Plain(SimStream),
    /// [`FrontRustls`] is a [`Transport`] only over a socket of the kernel, which its
    /// logs name.
    Tls(Box<FrontRustls<SimStream>>),
}

impl Link {
    fn stream(&self) -> &SimStream {
        match &self.wire {
            Wire::Plain(stream) => stream,
            Wire::Tls(tls) => &tls.stream,
        }
    }

    fn stream_mut(&mut self) -> &mut SimStream {
        match &mut self.wire {
            Wire::Plain(stream) => stream,
            Wire::Tls(tls) => &mut tls.stream,
        }
    }

    fn see(&self, what: impl FnOnce(&mut Seen)) {
        let mut seen = self.seen.get();
        what(&mut seen);
        seen.holds_records = self.socket_wants_write();
        self.seen.set(seen);
    }

    fn see_write(&self, size: usize, result: SocketResult) {
        self.see(|seen| {
            seen.written += size;
            seen.no_room = result == SocketResult::WouldBlock;
        });
    }

    /// Whether TLS was told that nothing comes behind.
    fn is_ended(&self) -> bool {
        matches!(&self.wire, Wire::Tls(tls) if tls.peer_disconnected)
    }
}

impl fmt::Debug for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}, {:?}", self.stream(), self.seen.get())
    }
}

impl Transport for Link {
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
        let (size, result) = match &mut self.wire {
            Wire::Plain(stream) => stream.socket_read(buf),
            Wire::Tls(tls) => {
                let (size, result, _) = tls.read_plaintext(buf);
                (size, result)
            }
        };
        self.see(|seen| seen.read += size);
        (size, result)
    }

    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        let (size, result) = match &mut self.wire {
            Wire::Plain(stream) => stream.socket_write(buf),
            Wire::Tls(tls) => {
                let (size, result, _) = tls.write_plaintext(buf);
                (size, result)
            }
        };
        self.see_write(size, result);
        (size, result)
    }

    fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult) {
        let (size, result) = match &mut self.wire {
            Wire::Plain(stream) => stream.socket_write_vectored(bufs),
            Wire::Tls(tls) => {
                let (size, result, _) = tls.write_plaintext_vectored(bufs);
                (size, result)
            }
        };
        self.see_write(size, result);
        (size, result)
    }

    fn socket_wants_write(&self) -> bool {
        match &self.wire {
            Wire::Plain(_) => false,
            Wire::Tls(tls) => tls.holds_records(),
        }
    }

    fn bytes_sent(&self) -> Option<usize> {
        match &self.wire {
            Wire::Plain(stream) => stream.bytes_sent(),
            Wire::Tls(tls) => Some(tls.bytes_sent),
        }
    }

    fn discard_pending(&mut self) {
        if let Wire::Tls(tls) = &mut self.wire {
            tls.peer_reset = true;
        }
        self.see(|seen| seen.gave_up = true);
    }

    fn socket_close(&mut self) {
        if let Wire::Tls(tls) = &mut self.wire {
            tls.session.send_close_notify();
        }
        self.see(|seen| seen.no_room = false);
    }

    fn protocol(&self) -> TransportProtocol {
        match &self.wire {
            Wire::Plain(_) => TransportProtocol::Tcp,
            Wire::Tls(_) => TransportProtocol::Tls1_3,
        }
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.stream().peer_addr()
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        self.stream().local_addr()
    }

    fn raw_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream_mut().raw_read(buf)
    }

    fn raw_write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream_mut().raw_write(buf)
    }

    fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream().peek(buf)
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.stream().shutdown(how)
    }

    fn connect_outcome(&self) -> io::Result<bool> {
        self.stream().connect_outcome()
    }

    fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.stream().set_nodelay(nodelay)
    }
}

/// The proxy that a multiplexer runs in: an [`HttpProxy`] on the simulated network.
struct Proxy {
    network: SimNetwork,
    world: Rc<RefCell<World>>,
    http: HttpProxy,
}

impl L7Proxy<SimStream> for Proxy {
    fn kind(&self) -> ListenerType {
        self.http.kind()
    }

    fn dial(&self, _: Ulid, to: SocketAddr, unix_path: Option<&str>) -> io::Result<SimStream> {
        let stream = self.network.dial(to, unix_path)?;
        self.network.establish(stream.id());
        self.world.borrow_mut().meet(stream.id());
        Ok(stream)
    }

    fn register_socket(&self, to: &mut SimStream, token: Token, on: Interest) -> io::Result<()> {
        self.network.register(to, token, on)
    }

    fn add_session(&self, session: SharedSession) -> Token {
        self.http.add_session(session)
    }

    fn remove_session(&self, token: Token) -> bool {
        self.http.remove_session(token)
    }

    fn clusters(&self) -> &HashMap<ClusterId, Cluster> {
        self.http.clusters()
    }

    fn sessions(&self) -> Rc<RefCell<SessionManager>> {
        self.http.sessions()
    }
}

enum State {
    Mux(Box<Mux<Link, HttpListener, SimStream>>),
    Pipe(Box<Pipe<Link, HttpListener, SimStream>>),
    /// While one becomes the other.
    Between,
}

/// Whether the multiplexer waits for room in its buffer to read more.
fn puts_a_read_off<T: Transport>(connection: &mux::Connection<T>) -> bool {
    matches!(connection, mux::Connection::H1(h1) if h1.core.parked_on_buffer_pressure)
}

/// How many bytes of the application passed through a session.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Passed {
    front_read: usize,
    front_written: usize,
    back_read: usize,
    back_written: usize,
}

impl Passed {
    fn since(self, before: Passed) -> Passed {
        Passed {
            front_read: self.front_read - before.front_read,
            front_written: self.front_written - before.front_written,
            back_read: self.back_read - before.back_read,
            back_written: self.back_written - before.back_written,
        }
    }
}

/// A session, which drives its state as `HttpSession` (`crates/lib/src/http.rs`) and
/// `HttpsSession` (`crates/lib/src/https.rs`) do.
struct Session {
    client: usize,
    token: Token,
    is_secure: bool,
    state: State,
    metrics: SessionMetrics,
    proxy: Rc<RefCell<Proxy>>,
    /// The same one, for a pipe: it does not ask for connections any more.
    http: Rc<RefCell<HttpProxy>>,
    /// How long a soft stop leaves to a pipe.
    drain: Option<Duration>,
    seen: Rc<Cell<Seen>>,
    /// How many bytes the body of the request has.
    body: usize,
    /// What had passed when the pipe took over.
    before: Option<Passed>,
    /// How many bytes behind the head of its client the backend was handed before.
    uploaded: usize,
    /// Whether TLS held bytes for the client when the session was closed.
    held_records: bool,
    /// Whether the client ended TLS, and the pipe was not told.
    missed_the_end: bool,
}

impl Session {
    /// What passed since the client asks for an upgrade.
    fn passed(&self) -> Passed {
        let proxy = self.proxy.borrow();
        let world = proxy.world.borrow();
        let backend = world.backend_of(self.client).map(|who| &world.peers[who]);
        let (back_read, back_written) = backend.map_or((0, 0), |backend| {
            let view = proxy.network.connection(backend.id);
            let (read, written) = backend.first;
            (view.read - read, view.written - written)
        });
        Passed {
            front_read: self.seen.get().read,
            front_written: self.seen.get().written,
            back_read,
            back_written,
        }
    }

    /// Give the connections to a pipe.
    fn upgrade(&mut self) {
        let State::Mux(mut mux) = std::mem::replace(&mut self.state, State::Between) else {
            unreachable!("only a multiplexer lets an upgrade pass");
        };
        let before = self.passed();
        let (asked, heard, is_reused) = {
            let proxy = self.proxy.borrow();
            let world = proxy.world.borrow();
            let backend = world.backend_of(self.client).expect("somebody agreed");
            let (client, backend) = (&world.peers[self.client], &world.peers[backend]);
            let is_reused = backend.first != (0, 0);
            (client.says.first.len(), backend.head.len(), is_reused)
        };
        // What passed behind the head of the request, which the backend heard whole before
        // it agreed.
        self.uploaded = before.back_written - heard;
        let read = before.front_read - asked;
        let is_halfway = read > self.uploaded && self.uploaded < self.body;
        sometimes!(read > self.uploaded, EARLY_REQUEST);
        sometimes!(is_halfway, HALFWAY);
        sometimes!(is_halfway && read > self.body, HALFWAY_AND_EARLY);
        let front = mux.frontend.readiness().event;
        let is_told = front.is_readable() || front.is_hup();
        self.missed_the_end = mux.frontend.socket_handler_mut().is_ended() && !is_told;
        let backends = || mux.router.backends.iter().map(|(_, back)| back);
        let back = backends().fold(Ready::EMPTY, |all, back| all | back.readiness().event);
        sometimes!(backends().any(puts_a_read_off), PUT_OFF);
        sometimes!(backends().count() > 1, KEPT);
        sometimes!(is_reused, REUSED);
        sometimes!(before.back_read > RESPONSE.len(), EARLY_RESPONSE);
        sometimes!(front.is_hup(), CLIENT_LEFT_FIRST);
        sometimes!(back.is_hup(), BACKEND_LEFT_FIRST);
        sometimes!(!front.is_writable(), NOT_TOLD_OF_ROOM);

        let proxy: Rc<RefCell<dyn L7Proxy<SimStream>>> = self.proxy.clone();
        let protocol = match self.is_secure {
            true => Protocol::HTTPS,
            false => Protocol::HTTP,
        };
        let pipe = match Pipe::from_mux(*mux, protocol, &proxy) {
            Ok(pipe) => pipe,
            Err(error) => panic!("client {} has its 101, and no pipe: {error}", self.client),
        };
        self.before = Some(before);
        self.state = State::Pipe(Box::new(pipe));
        let world = &self.proxy.borrow().world;
        let note = Event::Upgraded(self.client, before);
        world.borrow_mut().notes.push(note);
    }
}

impl ProxySession for Session {
    fn protocol(&self) -> Protocol {
        Protocol::HTTP
    }

    fn ready(&mut self, session: SharedSession) -> bool {
        loop {
            let metrics = &mut self.metrics;
            let result = match &mut self.state {
                State::Mux(mux) => mux.ready(session.clone(), self.proxy.clone(), metrics),
                State::Pipe(pipe) => pipe.ready(session.clone(), self.http.clone(), metrics),
                State::Between => unreachable!("a session ends with its upgrade"),
            };
            match result {
                SessionResult::Close => return true,
                SessionResult::Continue => return false,
                SessionResult::Upgrade => self.upgrade(),
            }
        }
    }

    fn update_readiness(&mut self, token: Token, events: Ready) {
        let front = match &mut self.state {
            State::Mux(mux) => {
                mux.update_readiness(token, events);
                mux.frontend.socket_handler_mut()
            }
            State::Pipe(pipe) => {
                pipe.update_readiness(token, events);
                pipe.front_socket_handler_mut()
            }
            State::Between => unreachable!("no event comes in the middle of an upgrade"),
        };
        if token != self.token {
            return;
        }
        self.missed_the_end &= !events.is_readable() && !events.is_hup();
        if let Wire::Tls(tls) = &mut front.wire {
            tls.readiness_delivered(events);
        }
    }

    fn close(&mut self) {
        self.held_records = self.seen.get().holds_records;
        let metrics = &mut self.metrics;
        // The client may be gone.
        let _ = match &mut self.state {
            State::Mux(mux) => {
                mux.cancel_timeouts();
                mux.close(self.proxy.clone(), metrics);
                let is_over = mux.frontend_peer_closed();
                let front = mux.frontend.socket_handler_mut();
                mux::shutdown_write(front, is_over || front.is_ended())
            }
            State::Pipe(pipe) => {
                pipe.cancel_timeouts();
                pipe.close(self.http.clone(), metrics);
                mux::shutdown_write(pipe.front_transport(), false)
            }
            // The two connections went with the multiplexer.
            State::Between => Ok(()),
        };
        self.proxy.borrow().remove_session(self.token);
    }

    fn timeout(&mut self, token: Token) -> bool {
        let is_waiting = self.before.is_none() && self.passed().back_read >= RESPONSE.len();
        sometimes!(is_waiting && token == self.token, SLOW_CLIENT);
        sometimes!(is_waiting && token != self.token, SLOW_FOR_BACKEND);
        let metrics = &mut self.metrics;
        let result = match &mut self.state {
            State::Mux(mux) => mux.timeout(token, metrics),
            State::Pipe(pipe) => pipe.timeout(token, metrics),
            State::Between => unreachable!("no timer fires in the middle of an upgrade"),
        };
        if result == StateResult::Upgrade {
            self.upgrade();
        }
        result == StateResult::CloseSession
    }

    fn needs_ready_pass(&self) -> bool {
        match &self.state {
            State::Mux(mux) => mux.needs_ready_pass(),
            State::Pipe(_) => true,
            State::Between => unreachable!("a timer does not stop in the middle of an upgrade"),
        }
    }

    fn yielded(&mut self) -> bool {
        match &mut self.state {
            State::Mux(mux) => mux.take_loop_budget_yield(),
            _ => false,
        }
    }

    fn last_event(&self) -> Instant {
        clock::now()
    }

    fn print_session(&self) {}

    fn frontend_token(&self) -> Token {
        self.token
    }

    fn shutting_down(&mut self) -> bool {
        match &mut self.state {
            State::Mux(mux) => mux.shutting_down(),
            State::Pipe(pipe) => pipe.shutting_down(),
            State::Between => unreachable!("nobody asks in the middle of an upgrade"),
        }
    }

    fn soft_stop_drain(&mut self, since: Instant, now: Instant) -> SoftStopDrain {
        if matches!(self.state, State::Pipe(_)) {
            return SoftStopDrain::for_pipe(DrainedSession::WebSocket, self.drain, since, now);
        }
        match self.shutting_down() {
            true => SoftStopDrain::Close,
            false => SoftStopDrain::Busy,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// A client connects.
    Connect,
    /// A client and its backend exchange their heads, until a pipe takes over or for a
    /// while.
    Greet,
    Move(Move),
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
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Event {
    Config(String),
    Opened {
        client: usize,
        is_secure: bool,
        body: usize,
        is_early: bool,
    },
    Dialed {
        client: usize,
        who: usize,
    },
    /// A client got a page of this host.
    Read {
        client: usize,
        host: &'static str,
    },
    Released {
        who: usize,
        more: usize,
    },
    Peer {
        who: usize,
        step: Step,
    },
    Now(Duration),
    Serve {
        client: usize,
        cause: Cause,
    },
    Upgraded(usize, Passed),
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
    Sent(usize),
    Received(usize),
    SaidTheEnd,
    Ended,
    Reset,
    ChangedKeys,
    DamagedRecord,
}

/// An open session.
struct Live {
    session: Rc<RefCell<Session>>,
    token: Token,
    /// When a pipe took over, or last read a byte.
    heard: Duration,
    /// When it was last given an event.
    served: Duration,
}

/// What a session left behind.
struct Closed {
    client: usize,
    was_pipe: bool,
    /// How many bytes its pipe handed to the client, which reads them.
    handed: Option<usize>,
    /// Whether nothing kept it from telling its client the end of TLS.
    tells_the_end: bool,
}

struct Worker {
    network: SimNetwork,
    world: Rc<RefCell<World>>,
    handshake: Handshake,
    proxy: Rc<RefCell<Proxy>>,
    http: Rc<RefCell<HttpProxy>>,
    listener: Rc<RefCell<HttpListener>>,
    pool: Rc<RefCell<Pool>>,
    backends: Rc<RefCell<BackendMap>>,
    live: BTreeMap<usize, Live>,
    /// The sessions that closed in this turn.
    closed: Vec<Closed>,
    /// How many lines the access log has, and how many errors were counted for pipes.
    logs: i64,
    errors: i64,

    request_timeout: Duration,
    front_timeout: Duration,
    back_timeout: Duration,
    drain: Option<Duration>,
    /// The chance, in percent, that the event loop turns right after a step.
    prompt: u64,

    /// Last, so that everything above is dropped under its clock.
    event_loop: Rc<EventLoop>,
}

const EARLY_REQUEST: &str = "a pipe begins with bytes of its client";
const HALFWAY: &str = "a pipe begins in the middle of a request";
const HALFWAY_AND_EARLY: &str = "a pipe begins with the end of a request, and what follows it";
const EARLY_RESPONSE: &str = "a pipe begins with bytes of its backend";
const PUT_OFF: &str = "a pipe begins, and a read of its backend waits for room";
const KEPT: &str = "a pipe begins, and a connection was kept for another cluster";
const REUSED: &str = "a pipe begins on a connection that served a request before";
const CLIENT_LEFT_FIRST: &str = "a client left before its pipe began";
const BACKEND_LEFT_FIRST: &str = "a backend left before its pipe began";
const NOT_TOLD_OF_ROOM: &str = "a pipe begins, and was not told that its client has room";
const DRAINED: &str = "a client left, and the rest of what it sent was handed over";
const RESPONDED: &str = "a backend left, and the rest of what it sent was handed over";
const BLOCKED: &str = "a session holds bytes for a peer without room";
const SEALED: &str = "a session holds records, and nothing else, for a client without room";
const MISSED_THE_END: &str = "a client ended TLS with its request, and its pipe does not know";
const SLOW_CLIENT: &str = "the timer of a client elapses, and its 101 is on its way";
const SLOW_FOR_BACKEND: &str = "the timer of a backend elapses, and its 101 waits for the client";
const IDLE: &str = "a session closes because nothing moves";
const LATE: &str = "a pipe begins in a worker that stops";
const EXPIRED: &str = "a pipe used up the time that a soft stop leaves it";
const DAMAGED: &str = "a session closes on a record that it cannot open";
const TOLD: &str = "a client is told the end of TLS";
const UNTOLD: &str = "a client is not told the end of TLS, because it has no room";
const CUT: &str = "the last bytes for a peer are lost, because it still sends";

impl Worker {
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
        let client = self.world.borrow().peers.len();
        let address = (Ipv4Addr::new(192, 0, 2, 1), 1_024 + client as u16).into();
        self.world.borrow_mut().calls = 0;
        let (id, mut stream) = self.network.accept(address, LISTENER.into());
        let token = Token(self.event_loop.sessions.borrow().slab.vacant_key());
        let interest = Interest::READABLE | Interest::WRITABLE;
        let registered = self.network.register(&mut stream, token, interest);
        registered.expect("the kernel watches it");

        let name = Ulid::from(client as u128);
        let is_secure = cx.rng().chance(1, 2);
        let body = *cx.rng().pick(&BODIES).expect("not empty");
        let (wire, tls) = match is_secure {
            false => (Wire::Plain(stream), None),
            true => {
                let (session, client) = self.handshake.settle();
                let front = FrontRustls {
                    stream,
                    session,
                    peer_disconnected: false,
                    peer_reset: false,
                    tls_fatal: false,
                    session_ulid: name,
                    configured_peer: Some(address),
                    recv_memory: Default::default(),
                    bytes_sent: 0,
                };
                (Wire::Tls(Box::new(front)), Some(client))
            }
        };
        let seen = Rc::default();
        let link = Link {
            wire,
            seen: Rc::clone(&seen),
        };
        let setup = MuxSetup {
            frontend_token: token,
            context: mux::Context::new(
                name,
                Rc::downgrade(&self.pool),
                Rc::clone(&self.listener),
                Some(address),
                LISTENER.into(),
            ),
            timeout: TimeoutContainer::new(self.request_timeout, token),
            backends: Rc::clone(&self.backends),
            configured_frontend_timeout: self.front_timeout,
            configured_backend_timeout: self.back_timeout,
            configured_connect_timeout: self.back_timeout,
        };
        let session = Rc::new(RefCell::new(Session {
            client,
            token,
            is_secure,
            state: State::Mux(Box::new(setup.http1(link, name).expect("a buffer"))),
            metrics: SessionMetrics::new(None),
            proxy: Rc::clone(&self.proxy),
            http: Rc::clone(&self.http),
            drain: self.drain,
            seen,
            body,
            before: None,
            uploaded: 0,
            held_records: false,
            missed_the_end: false,
        }));
        let entry = self.proxy.borrow().add_session(session.clone());
        assert_eq!(entry, token, "the session gets the token that is watched");
        self.event_loop.opened();
        self.live.insert(
            client,
            Live {
                session,
                token,
                heard: self.now(),
                served: self.now(),
            },
        );

        let request = request(body);
        let mut peer = Peer::new(id, client, client, request.as_bytes());
        peer.tls = tls;
        self.world.borrow_mut().peers.push(peer);
        // Most clients wait for the answer before they speak WebSocket.
        let is_early = cx.rng().chance(1, 3);
        cx.record(Event::Opened {
            client,
            is_secure,
            body,
            is_early,
        });
        // The backends are likely to have come back from what the last client saw.
        for backends in self.backends.borrow().backends.values() {
            for backend in backends.backends() {
                backend.borrow_mut().retry_policy.succeed(clock::now());
            }
        }
        if cx.rng().chance(1, 2) {
            let host = *cx.rng().pick(&HOSTS).expect("not empty");
            self.read_page(client, host.0, request.as_bytes(), cx);
        }

        let mut world = self.world.borrow_mut();
        world.peers[client].total += body;
        world.peers[client].early += body;
        world.release(client);
        let peer = &mut world.peers[client];
        if is_early {
            peer.early = peer.total;
        }
        drop(world);
        self.flush(cx);
    }

    /// A client that just connected asks for a page of this host. The multiplexer keeps the
    /// connection to the backend that answers, and the upgrade that comes next takes it if
    /// it goes to the same host.
    fn read_page(&mut self, client: usize, host: &'static str, next: &[u8], cx: &mut Cx<'_, Self>) {
        let request = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
        self.world.borrow_mut().peers[client].again(request.as_bytes(), &self.network);
        let mut turns = 0;
        while self.world.borrow().peers[client].heard.is_none() {
            assert!(turns < 1_000, "client {client} gets no page");
            self.world.borrow_mut().greet(client, &self.network);
            self.turn(cx);
            turns += 1;
        }

        let mut world = self.world.borrow_mut();
        let Some(backend) = world.backend_of(client) else {
            // Another session just lost its backend, and the retry policy counts it as down:
            // the client heard a 503.
            return;
        };
        world.peers[client].again(next, &self.network);
        if host == HOSTS[0].0 {
            world.peers[backend].again(RESPONSE, &self.network);
            world.introduce(client, backend);
            world.release(backend);
        } else {
            world.peers[backend].is_kept = true;
            world.active.push(backend);
        }
        drop(world);
        let seen = Rc::clone(&self.live[&client].session.borrow().seen);
        seen.set(Seen {
            read: 0,
            written: 0,
            ..seen.get()
        });
        self.flush(cx);
        cx.record(Event::Read { client, host });
    }

    fn sleep(&self, cx: &mut Cx<'_, Self>) {
        self.event_loop.sleep(cx.rng());
        cx.record(Event::Now(self.now()));
    }

    /// One turn of the event loop. The answer says whether there was an event.
    fn turn(&mut self, cx: &mut Cx<'_, Self>) -> bool {
        let event_loop = Rc::clone(&self.event_loop);
        let some = event_loop.turn(|cause, session| self.serve(cause, session, cx));
        self.bury();
        self.check_missed_timeouts();
        some
    }

    fn greet(&mut self, cx: &mut Cx<'_, Self>) {
        let waits = |live: &Live| live.session.borrow().before.is_none();
        let waiting = self.live.iter().filter(|(_, live)| waits(live));
        let waiting: Vec<usize> = waiting.map(|(client, _)| *client).collect();
        let Some(client) = cx.rng().pick(&waiting).copied() else {
            return;
        };
        for _ in 0..cx.rng().below(100) {
            let moved = self.world.borrow_mut().greet(client, &self.network);
            // A peer that takes its time: a timer elapses in the middle of the upgrade.
            if cx.rng().chance(1, 30) {
                self.sleep(cx);
            }
            let served = self.turn(cx);
            if !(moved || served) || !self.live.get(&client).is_some_and(waits) {
                break;
            }
        }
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
        let token = session.borrow().frontend_token();
        let (client, _) = self
            .live
            .iter()
            .find(|(_, live)| live.token == token)
            .expect("the worker serves the sessions that are open");
        let client = *client;
        let mut live = self.live.remove(&client).expect("an open session");
        cx.record(Event::Serve { client, cause });
        if matches!(cause, Cause::Event(..)) {
            live.served = self.now();
        }
        let was_pipe = live.session.borrow().before.is_some();
        let read = self.raw_read(client);
        {
            let mut world = self.world.borrow_mut();
            (world.serving, world.calls) = (Some(client), 0);
        }
        let over = self.event_loop.call(cause, session);
        assert!(
            over || !was_pipe || !matches!(cause, Cause::Timer(_)),
            "client {client}: a timer that is due does not end its pipe"
        );
        self.world.borrow_mut().serving = None;
        self.flush(cx);

        let is_pipe = live.session.borrow().before.is_some();
        if is_pipe && (!was_pipe || self.raw_read(client) != read) {
            live.heard = self.now();
        }
        let is_stopping = self.event_loop.stops_since().is_some();
        sometimes!(is_pipe && !was_pipe && is_stopping, LATE);
        self.check_accounts(client, &live, was_pipe, over, cause);
        if over {
            self.judge(client, &live, was_pipe, cause, cx);
        } else {
            self.live.insert(client, live);
        }
    }

    /// How many bytes the proxy read from the two sockets of a session.
    fn raw_read(&self, client: usize) -> usize {
        let world = self.world.borrow();
        let both = [Some(client), world.backend_of(client)];
        let read = |who: usize| self.network.connection(world.peers[who].id).read;
        both.into_iter().flatten().map(read).sum()
    }

    /// The bytes that a pipe counts are those that passed since it took over. The access
    /// log gets one line when the multiplexer lets an upgrade pass, and one when a pipe
    /// ends, which is an error only when something broke.
    fn check_accounts(
        &mut self,
        client: usize,
        live: &Live,
        was_pipe: bool,
        over: bool,
        cause: Cause,
    ) {
        let logs = sum_of(names::access_logs::COUNT);
        let errors = sum_of(names::pipe::ERRORS);
        let session = live.session.borrow();
        if let Some(before) = session.before {
            let counted = Passed {
                front_read: session.metrics.bin,
                front_written: session.metrics.bout,
                back_read: session.metrics.backend_bin,
                back_written: session.metrics.backend_bout,
            };
            assert_eq!(
                counted,
                session.passed().since(before),
                "bytes that the pipe of client {client} counted, and those that passed"
            );
            let is_told = matches!(cause, Cause::Kill | Cause::Stop(_));
            let lines = i64::from(!was_pipe) + i64::from(over && !is_told);
            assert_eq!(
                logs - self.logs,
                lines,
                "lines of client {client} in the access log"
            );
        }
        let world = self.world.borrow();
        let is_broken = |who: usize| world.peers[who].reset || world.peers[who].damaged;
        let broke = is_broken(client) || world.backend_of(client).is_some_and(is_broken);
        assert!(
            errors == self.errors || broke,
            "the end of client {client} is an error, and nothing broke"
        );
        (self.logs, self.errors) = (logs, errors);
    }

    /// Compare the end of a session with what its peers did.
    fn judge(
        &mut self,
        client: usize,
        live: &Live,
        was_pipe: bool,
        cause: Cause,
        cx: &mut Cx<'_, Self>,
    ) {
        let session = live.session.borrow();
        let Seen {
            holds_records,
            no_room,
            gave_up,
            ..
        } = session.seen.get();
        let loses_records = session.held_records && holds_records;
        let world = Rc::clone(&self.world);
        let world = world.borrow();
        let peer = &world.peers[client];
        let backend = world.backend_of(client).map(|who| &world.peers[who]);
        let backend_left = backend.is_some_and(Peer::is_over);
        let front = self.network.connection(peer.id);
        let passed = session.passed();
        let since = session.before.map(|before| passed.since(before));
        let is_agreed = passed.back_read >= RESPONSE.len();
        let is_refused = !is_agreed && (backend_left || passed.front_written > 0);
        let is_gone = peer.is_over() || peer.damaged;

        let because = match (cause, since) {
            (Cause::Kill, _) => "the worker was told to",
            (Cause::Stop(_), None) => {
                assert!(
                    passed.back_written == 0 || is_refused || is_gone,
                    "a soft stop does not wait for the upgrade of client {client}"
                );
                "the worker stops, and nothing is under way"
            }
            (Cause::Stop(since), Some(_)) => {
                let deadline = self.drain.map(|drain| since + drain);
                assert!(
                    deadline.is_none_or(|deadline| deadline <= self.now()),
                    "a soft stop closes the pipe of client {client} before its time"
                );
                sometimes!(deadline.is_some(), EXPIRED);
                "the worker stops"
            }
            (Cause::Timer(token), None) => {
                assert!(
                    token == session.token || !is_agreed,
                    "client {client} is closed for the silence of a backend that agreed"
                );
                "nobody finished the upgrade"
            }
            (_, None) => {
                assert!(
                    is_refused || is_gone,
                    "client {client} is closed before its pipe began, and did not leave"
                );
                "a peer left during the upgrade"
            }
            // A pipe that begins with a timer of the multiplexer has the whole of its own.
            (Cause::Timer(token), Some(_)) if was_pipe => {
                let timeout = match token == session.token {
                    true => self.front_timeout,
                    false => self.back_timeout,
                };
                let deadline = live.heard + timeout;
                assert!(
                    deadline < self.now() + TICK,
                    "client {client} times out at {:?}, and it had until {deadline:?}",
                    self.now()
                );
                sometimes!(true, IDLE);
                IDLE
            }
            (_, Some(_)) if peer.reset => "the client reset the connection",
            (_, Some(_)) if peer.damaged => {
                sometimes!(true, DAMAGED);
                DAMAGED
            }
            (_, Some(passed)) if backend_left => {
                let sent = backend.map_or(0, Peer::sent_behind);
                let responded = passed.front_written == sent && !loses_records;
                assert!(
                    responded || peer.is_over(),
                    "client {client} was handed {} of the {sent} bytes of a backend that left, \
                     and TLS keeps some: {loses_records}",
                    passed.front_written
                );
                sometimes!(responded && sent > 0, RESPONDED);
                RESPONDED
            }
            (_, Some(passed)) => {
                assert!(peer.ended, "client {client} is closed, and nobody left");
                assert_eq!(
                    session.uploaded + passed.back_written,
                    peer.sent_behind(),
                    "bytes that a backend was handed of client {client}, which only ended its \
                     stream"
                );
                sometimes!(passed.back_written > 0, DRAINED);
                DRAINED
            }
        };
        // What TLS still holds had no room to leave, or nobody to go to.
        assert!(
            !holds_records || no_room || peer.is_over(),
            "client {client} is closed with records that could leave: {front:?}"
        );
        // The multiplexer ends TLS with a client that leaves in the middle of its request.
        // The answer comes behind that end, where nobody reads.
        let is_asked = peer.sent_behind() >= session.body;
        let is_answered = since.filter(|_| is_asked || !peer.ended);
        cx.record(Event::Closed { client, because });
        self.closed.push(Closed {
            client,
            was_pipe: since.is_some(),
            handed: is_answered.map(|passed| passed.front_written),
            tells_the_end: !holds_records && !gave_up && !matches!(session.state, State::Between),
        });
    }

    /// The sessions that closed are gone, with their connections: what they handed over
    /// arrives, unless a reset cuts it.
    fn bury(&mut self) {
        let world = &mut *self.world.borrow_mut();
        for left in std::mem::take(&mut self.closed) {
            let (gone, active) = world
                .active
                .iter()
                .partition(|who| world.peers[**who].client == left.client);
            world.active = active;
            let gone: Vec<usize> = gone;
            for who in gone {
                let peer = &mut world.peers[who];
                peer.receive(who, usize::MAX, &self.network);
                let view = self.network.connection(peer.id);
                assert!(
                    !view.held,
                    "a session closed, and kept the connection of {who}"
                );
                let cut = view.ending == Some(Ending::Reset) && peer.taken < view.written;
                assert!(
                    cut || peer.reset || peer.taken == view.written,
                    "peer {who} received {} of {} bytes",
                    peer.taken,
                    view.written
                );
                sometimes!(cut && !peer.is_over(), CUT);
                if who != left.client {
                    continue;
                }
                assert!(
                    left.was_pipe || !peer.is_upgraded(),
                    "client {who} has its 101, and its session closed without a pipe"
                );
                let lost = cut || peer.reset || peer.damaged;
                let told = peer.tls.as_mut().map(TlsClient::is_told_the_end);
                if let Some(told) = told {
                    assert!(
                        told || lost || !left.tells_the_end,
                        "client {who} is not told that nothing comes behind the last byte"
                    );
                    sometimes!(told, TOLD);
                    sometimes!(!told && !lost && !peer.ended, UNTOLD);
                }
                if let (Some(handed), true) = (left.handed, told.unwrap_or(!lost)) {
                    let heard = peer.heard.map(|heard| heard - RESPONSE.len());
                    let head = String::from_utf8_lossy(&peer.head);
                    assert!(
                        heard == Some(handed) && !peer.refused,
                        "client {who} heard {heard:?} of the {handed} bytes that it was handed \
                         behind {head:?}"
                    );
                }
            }
        }
    }

    /// Nothing is left to serve: each session waits for somebody.
    fn check_sleep(&self) {
        let world = self.world.borrow();
        for (client, live) in &self.live {
            let session = live.session.borrow();
            let peer = &world.peers[*client];
            let front = self.network.connection(peer.id);
            let backend = world.backend_of(*client).map(|who| &world.peers[who]);
            let back = backend.map(|backend| self.network.connection(backend.id));
            let seen = session.seen.get();
            let sleeps = format!("client {client} sleeps, {seen:?}, {front:?}, {back:?}");
            let passed = session.passed();
            let Some(before) = session.before else {
                let waits_for_room =
                    front.waits_for_room || back.as_ref().is_some_and(|back| back.waits_for_room);
                let is_asked = peer.sent >= peer.says.first.len();
                let waits_for_request = !is_asked && passed.front_read == peer.sent;
                let waits_for_response = backend.is_some_and(|says| {
                    says.sent < RESPONSE.len() && passed.back_read == says.sent && !says.is_over()
                });
                let is_answered = passed.front_written > 0;
                // The multiplexer may keep a client that ended TLS, and not TCP, until its
                // timeout.
                assert!(
                    waits_for_room
                        || waits_for_response
                        || (waits_for_request || is_answered) && !peer.shut,
                    "{sleeps}, before its pipe began"
                );
                assert!(!peer.reset, "{sleeps}, and it reset the connection");
                assert!(
                    !peer.is_upgraded(),
                    "{sleeps}, and it has its 101 and no pipe"
                );
                continue;
            };
            let (backend, back) = backend.zip(back).expect("a pipe has a backend");
            let passed = passed.since(before);
            let to_backend = peer.sent_behind() - session.uploaded - passed.back_written;
            let to_client = backend.sent_behind() - passed.front_written;
            assert!(
                to_backend == 0 || back.waits_for_room || backend.is_over(),
                "{sleeps}, with {to_backend} bytes for its backend"
            );
            let for_client = to_client > 0 || seen.holds_records;
            assert!(
                !for_client || front.waits_for_room || peer.is_over(),
                "{sleeps}, with {to_client} bytes for it"
            );
            // Somebody who left is still served what is on its way, if it can take it.
            let for_backend = to_backend > 0 && !backend.is_over();
            let for_client = for_client && !peer.reset;
            assert!(
                !peer.is_over() || for_backend || for_client || session.missed_the_end,
                "{sleeps}, and it left"
            );
            assert!(
                !backend.is_over() || for_client,
                "{sleeps}, and its backend left"
            );
            // Once its backend left, a session has only the room of its client to wait for.
            assert!(
                !peer.damaged || for_backend || backend.is_over(),
                "{sleeps}, and sent a record that nobody can open"
            );
            sometimes!(to_backend + to_client > 0, BLOCKED);
            sometimes!(to_client == 0 && seen.holds_records, SEALED);
            sometimes!(session.missed_the_end, MISSED_THE_END);
        }
    }

    /// The timers of the pipes that are due were served, and a worker that stops let go of
    /// those whose time is up.
    fn check_missed_timeouts(&self) {
        let timeout = self.front_timeout.min(self.back_timeout);
        let since = self.event_loop.stops_since();
        let stop = since.map(|since| since + self.drain.unwrap_or_default());
        for (client, live) in &self.live {
            let deadline = live.served.max(live.heard) + timeout + TICK;
            let deadline = stop.map_or(deadline, |stop| deadline.min(stop));
            assert!(
                live.session.borrow().before.is_none() || self.now() < deadline,
                "client {client} is still there at {:?}, and had until {deadline:?}",
                self.now()
            );
        }
    }

    /// The backends of the connections that the proxy dialed and holds.
    fn dialed(&self) -> Vec<SocketAddr> {
        let connections = self.network.connections().into_iter();
        connections
            .filter(|(_, view)| view.dialed && view.held)
            .map(|(_, view)| view.peer)
            .collect()
    }

    fn check_gauges(&self) {
        for name in [
            names::backend::CONNECTIONS,
            names::backend::POOL_SIZE,
            names::backend::CONNECTIONS_PER_BACKEND,
        ] {
            assert_eq!(sum_of(name), self.dialed().len() as i64, "{name}");
        }
        assert_eq!(
            sum_of(names::http::INFINITE_LOOP_ERROR),
            0,
            "sessions that worked for nothing until they were stopped"
        );
    }
}

/// The metrics of this name, or all of them: those of the proxy, of its cluster and of
/// its backend.
fn metrics(name: Option<&str>) -> Vec<(String, Inner)> {
    let options = QueryMetricsOptions {
        metric_names: name.map(str::to_owned).into_iter().collect(),
        ..Default::default()
    };
    let content = METRICS.with_borrow_mut(|metrics| metrics.query(&options));
    let content = content.expect("a local metric").content_type;
    let Some(ContentType::WorkerMetrics(worker)) = content else {
        panic!("a worker answers with its metrics");
    };
    let of_clusters = worker.clusters.into_values().flat_map(|cluster| {
        let backends = cluster.backends.into_iter();
        let of_backends = backends.flat_map(|backend| backend.metrics);
        cluster.cluster.into_iter().chain(of_backends)
    });
    let all = worker.proxy.into_iter().chain(of_clusters);
    all.filter_map(|(name, metric)| Some((name, metric.inner?)))
        .collect()
}

/// A counter or a gauge, over the proxy, its cluster and its backend.
fn sum_of(name: &str) -> i64 {
    let values = metrics(Some(name)).into_iter();
    let value = |(of, value): (String, Inner)| match value {
        _ if of != name => 0,
        Inner::Count(count) => count,
        Inner::Gauge(value) => value as i64,
        other => panic!("{name} is {other:?}"),
    };
    values.map(value).sum()
}

impl Model for Worker {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Event;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        // 100 bytes are too few for a `101` at once. The wide networks hold more than TLS
        // reads at once, 4,096 bytes.
        let sizes: &[usize] = match rng.chance(1, 8) {
            true => &[5_000],
            false => &[16, 100, 300, 300, 5_000],
        };
        let mut size = || *rng.pick(sizes).expect("not empty");
        let (send_buffer, receive_buffer) = (size(), size());
        let network = SimNetwork::new(send_buffer, receive_buffer);
        let event_loop = EventLoop::new(&network);
        let sessions = Rc::clone(&event_loop.sessions);
        let buffer = *rng.pick(&[128, 128, 600, 4_096]).expect("not empty");
        let record = *rng.pick(&[27, 100, 1_000, 16_384]).expect("not empty");
        let mut timeout = || Duration::from_secs(1 + rng.below(8));
        let (request_timeout, front_timeout, back_timeout) = (timeout(), timeout(), timeout());
        let drain = timeout();
        let drain = rng.chance(3, 4).then_some(drain);

        let every = [
            Move::Send,
            Move::Send,
            Move::Receive,
            Move::Receive,
            Move::End,
            Move::Reset,
            Move::Keys,
        ];
        let mut moves: Vec<Move> = every.into_iter().filter(|_| rng.chance(2, 3)).collect();
        if moves.is_empty() {
            moves.push(Move::Send);
        }
        let amounts = [0, 10, 200, 3_000, 20_000].into_iter();
        let mut amounts: Vec<u64> = amounts.filter(|_| rng.chance(1, 2)).collect();
        if amounts.is_empty() {
            amounts.push(3_000);
        }
        let restless = *rng.pick(&[0, 5, 30]).expect("not empty");
        let prompt = *rng.pick(&[0, 30, 90]).expect("not empty");
        let config = format!(
            "{send_buffer} bytes to send, {receive_buffer} to receive, pool buffers of {buffer}, \
             records of {record}, request {request_timeout:?}, front {front_timeout:?}, back \
             {back_timeout:?}, drain {drain:?}, up to {amounts:?} bytes to say, {restless}% of \
             {moves:?} in between"
        );
        let world = Rc::new(RefCell::new(World {
            rng: rng.fork(),
            peers: Vec::new(),
            active: Vec::new(),
            serving: None,
            calls: 0,
            amounts,
            restless,
            moves,
            notes: Vec::new(),
        }));
        let others = Rc::clone(&world);
        network.meanwhile(move |network| others.borrow_mut().meanwhile(network));

        let pool = Pool::with_capacity(1, 2 * SESSIONS, buffer);
        let pool = Rc::new(RefCell::new(pool));
        let mut backends = BackendMap::with_seed(rng.next_u64());
        for (host, address) in HOSTS {
            let backend = Backend::new_at(host, address.into(), None, None, None, clock::now());
            backends.add_backend(host, backend);
        }
        let backends = Rc::new(RefCell::new(backends));
        let proxy = || {
            let poll = mio::Poll::new().expect("a poll");
            let registry = poll.registry().try_clone().expect("a registry");
            let (sessions, pool) = (Rc::clone(&sessions), Rc::clone(&pool));
            HttpProxy::new(registry, sessions, pool, Rc::clone(&backends))
        };
        let mut http = proxy();
        let address: SocketAddr = LISTENER.into();
        let config_of_listener = HttpListenerConfig {
            address: address.into(),
            sticky_name: "sticky".to_owned(),
            ..Default::default()
        };
        let listener = sessions
            .borrow_mut()
            .add_listener_slot(Protocol::HTTPListen, |token| {
                http.add_listener(config_of_listener, token)
            })
            .expect("a listener");
        let listener = http.get_listener(&listener).expect("the listener");
        for (host, _) in HOSTS {
            http.add_cluster(Cluster {
                cluster_id: host.to_owned(),
                ..Default::default()
            })
            .expect("a cluster");
            http.add_http_frontend(RequestHttpFrontend {
                cluster_id: Some(host.to_owned()),
                address: address.into(),
                hostname: host.to_owned(),
                path: PathRule::prefix("/".to_owned()),
                ..Default::default()
            })
            .expect("a frontend");
        }

        cx.record(Event::Config(config));
        Worker {
            handshake: Handshake::new(record),
            proxy: Rc::new(RefCell::new(Proxy {
                network: network.clone(),
                world: Rc::clone(&world),
                http,
            })),
            http: Rc::new(RefCell::new(proxy())),
            network,
            world,
            listener,
            pool,
            backends,
            live: BTreeMap::new(),
            closed: Vec::new(),
            logs: 0,
            errors: 0,
            request_timeout,
            front_timeout,
            back_timeout,
            drain,
            prompt,
            event_loop,
        }
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Connect,
            Action::Greet,
            Action::Move(Move::Send),
            Action::Move(Move::Receive),
            Action::Move(Move::End),
            Action::Move(Move::Reset),
            Action::Move(Move::Keys),
            Action::Move(Move::Damage),
            Action::Kill,
            Action::Stop,
            Action::Turn,
            Action::Wait,
            Action::Rest,
        ]
    }

    fn weight(action: Action, phase: Stage) -> u32 {
        match (action, phase) {
            (Action::Connect | Action::Greet, Stage::Chaos) => 8,
            (Action::Move(Move::Reset | Move::Keys) | Action::Kill, Stage::Chaos) => 2,
            (Action::Move(Move::Damage) | Action::Stop, Stage::Chaos) => 1,
            (Action::Connect | Action::Greet | Action::Kill | Action::Stop, _) => 0,
            (Action::Move(Move::Reset | Move::Keys | Move::Damage), _) => 0,
            (Action::Move(Move::Send), _) => 30,
            (Action::Move(Move::Receive), _) => 18,
            (Action::Move(Move::End), _) => 4,
            (Action::Turn, _) => 25,
            (Action::Wait, _) => 4,
            (Action::Rest, _) => 8,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        match action {
            Action::Move(what) => self.world.borrow_mut().play(what, &self.network),
            Action::Connect => self.open(cx),
            Action::Greet => self.greet(cx),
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
                self.sleep(cx);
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

    fn check(&mut self) {
        let live = self.live.len();
        let dialed = self.dialed();
        let connections = self.network.connections();
        let held = connections.iter().filter(|(_, view)| view.held).count();
        assert_eq!(
            held,
            live + dialed.len(),
            "connections that the proxy holds"
        );
        assert_eq!(self.pool.borrow().inner.used(), 2 * live, "buffers in use");
        let sessions = self.event_loop.sessions.borrow();
        assert_eq!(sessions.nb_connections, live, "sessions that are counted");
        assert_eq!(
            sessions.slab.len(),
            1 + live + dialed.len(),
            "tokens in use"
        );

        let is_pipe = |live: &&Live| live.session.borrow().before.is_some();
        let pipes = self.live.values().filter(is_pipe).count();
        for (host, address) in HOSTS {
            let backend = Rc::clone(&self.backends.borrow().backends[host].backends()[0]);
            let backend = backend.borrow();
            let dialed = dialed.iter().filter(|to| **to == address.into()).count();
            assert_eq!(backend.active_connections, dialed, "connections of {host}");
            // A page is read at once.
            let requests = match host == HOSTS[0].0 {
                true => pipes..=live,
                false => 0..=0,
            };
            assert!(
                requests.contains(&backend.active_requests),
                "{} requests of {host}, with {pipes} pipes in {live} sessions",
                backend.active_requests
            );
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
        // The gauges of a cluster count its backends, and the one of the buffers those
        // of every worker in this process: `Self::check` looks at the pool instead.
        let is_other = |name: &str| name.starts_with("cluster.") || name == names::buffer::IN_USE;
        let mut metrics = metrics(None).into_iter();
        let left = metrics.find(|(name, value)| {
            let is_held = matches!(value, Inner::Gauge(value) if *value != 0);
            is_held && !is_other(name)
        });
        assert_eq!(left, None, "a gauge, and every session closed");
    }

    fn sometimes_sites() -> &'static [&'static str] {
        &[
            EARLY_REQUEST,
            HALFWAY,
            HALFWAY_AND_EARLY,
            EARLY_RESPONSE,
            PUT_OFF,
            KEPT,
            REUSED,
            CLIENT_LEFT_FIRST,
            BACKEND_LEFT_FIRST,
            NOT_TOLD_OF_ROOM,
            DRAINED,
            RESPONDED,
            BLOCKED,
            SEALED,
            MISSED_THE_END,
            SLOW_CLIENT,
            SLOW_FOR_BACKEND,
            IDLE,
            LATE,
            EXPIRED,
            DAMAGED,
            TOLD,
            UNTOLD,
            CUT,
            event_loop::DROPPED,
        ]
    }

    fn describe(&self) -> String {
        let mut state = format!("at {:?}", self.now());
        let world = self.world.borrow();
        for (client, live) in &self.live {
            let session = live.session.borrow();
            write!(
                state,
                "\nclient {client}, {:?}, behind TLS: {}, {:?} since {:?}, ",
                live.token, session.is_secure, session.seen, session.before,
            )
            .expect("a string takes it");
            let ready = match &session.state {
                State::Mux(mux) => {
                    let backends = mux.router.backends.iter();
                    let backends = backends.map(|(_, back)| back.readiness()).collect();
                    (mux.frontend.readiness(), backends)
                }
                State::Pipe(pipe) => (&pipe.frontend_readiness, vec![&pipe.backend_readiness]),
                State::Between => unreachable!("nobody asks in the middle of an upgrade"),
            };
            write!(state, "{ready:?}").expect("a string takes it");
            for who in [Some(*client), world.backend_of(*client)]
                .into_iter()
                .flatten()
            {
                let peer = &world.peers[who];
                write!(
                    state,
                    "\n  {who}: sent {} of {}, {} on their way, heard {:?} behind {:?}, refused \
                     {}, ended {}, shut {}, reset {}, damaged {}, {:?}",
                    peer.sent,
                    peer.total,
                    peer.outgoing().len(),
                    peer.heard,
                    String::from_utf8_lossy(&peer.head),
                    peer.refused,
                    peer.ended,
                    peer.shut,
                    peer.reset,
                    peer.damaged,
                    self.network.connection(peer.id)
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
        // A client that has the smallest buffer reads a page of Sōzu in some hundreds.
        .settle_rounds(1_000)
}

#[test]
fn websocket_pipe_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn websocket_pipe_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
