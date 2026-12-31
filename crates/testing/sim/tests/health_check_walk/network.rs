//! The backends, at the other end of a simulated network ([`SimNetwork`]). The
//! walk says how each of them behaves. A connection draws from that, when a probe
//! asks for it, what its backend will do with it ([`Plan`]), and the backend does
//! it one step at a time, when the walk says so.

use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    fmt,
    io::{self, ErrorKind},
    net::SocketAddr,
    rc::Rc,
    sync::Arc,
};

use moonpool_walk::Rng;
use rustls::ServerConfig;
use sozu_proto::{Interest, Token, transport, udp::UdpProbeNetwork};
use sozu_runtime_moonpool::net::{ConnectionId, SimNetwork, SimStream};

use crate::{
    exchange::{Answer, Reply, Request, Truth},
    secure::{Front, HANDSHAKE, Session, Shown},
};

/// How many bytes can wait on a connection, in each direction: more than an
/// answer has. What arrives together is cut by the backend, not by the buffers.
const ROOM: usize = 1 << 16;

/// Where a probe goes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Endpoint {
    Tcp(SocketAddr),
    Unix(String),
    /// Where a backend takes datagrams.
    Udp(SocketAddr),
}

/// What a backend does with the connections it gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Behaviour {
    /// It answers every request with this status.
    Answers(u32),
    /// Its status comes after more bytes than a probe reads.
    Rambles,
    /// It leaves, gives up on the request or falls silent, before it has said
    /// its status.
    Leaves,
    /// It says something else than HTTP, or HTTP in the wrong version.
    Babbles,
    /// It accepts connections, and never says anything.
    Mute,
    /// It refuses connections.
    Refuses,
    /// It never answers a connection request, as behind a firewall.
    Unreachable,
    /// Connecting to it fails at once: there is no route to it, or the worker
    /// has no descriptor left.
    NoRoute,
    /// Any of the above, drawn again for each connection.
    Erratic,
}

/// What a backend may do that does not change from one connection to the next.
const STEADY: &[Behaviour] = &[
    Behaviour::Answers(200),
    Behaviour::Answers(500),
    Behaviour::Rambles,
    Behaviour::Leaves,
    Behaviour::Babbles,
    Behaviour::Mute,
    Behaviour::Refuses,
    Behaviour::Unreachable,
    Behaviour::NoRoute,
];

impl Behaviour {
    /// Whether a connection to this backend is accepted.
    pub fn accepts(self) -> bool {
        !matches!(
            self,
            Behaviour::Refuses | Behaviour::Unreachable | Behaviour::NoRoute
        )
    }

    /// Whether this backend replies to a datagram.
    pub fn replies(self) -> bool {
        self.accepts() && self != Behaviour::Mute
    }
}

/// How a connection request ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opening {
    Accepted,
    Refused,
    Ignored,
    /// It fails before it is sent.
    Impossible,
    /// The system lets a datagram socket open, and sends nothing on it.
    Unsent,
    /// The event loop cannot watch one more connection.
    Unwatched,
}

/// How a backend leaves a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Farewell {
    /// It has nothing more to say.
    Close,
    Reset,
}

/// What a backend will do with one connection.
#[derive(Clone, Debug)]
struct Plan {
    opening: Opening,
    /// How many bytes of the request fit on the connection, each time that the
    /// backend takes them, and then all of them do.
    rooms: VecDeque<usize>,
    /// How many fit once the backend began to answer a handshake.
    last_room: Option<usize>,
    reply: Option<Reply>,
    /// The backend takes a break when this many packets are left to send: the
    /// probe reads what it has, and its next reads start anywhere.
    pause: usize,
    /// What the backend does once it has said everything.
    farewells: VecDeque<Farewell>,
    /// It leaves without even waiting for the request.
    hasty: bool,
    /// What it shows to a probe that begins a handshake. `None` when it knows nothing of
    /// TLS.
    server: Option<Arc<ServerConfig>>,
    /// It stops in the middle of its handshake.
    falters: bool,
}

impl Plan {
    fn draw(behaviour: Behaviour, server: &Arc<ServerConfig>, rng: &mut Rng) -> Self {
        let farewells: [&[Farewell]; 5] = [
            &[],
            &[],
            &[Farewell::Close],
            &[Farewell::Reset],
            &[Farewell::Close, Farewell::Reset],
        ];
        let farewells = *rng.pick(&farewells).expect("not empty");
        let mut plan = Plan {
            opening: Opening::Accepted,
            rooms: (0..rng.below(3))
                .map(|_| 1 + rng.below(60) as usize)
                .collect(),
            last_room: rng.chance(1, 3).then(|| 1 + rng.below(60) as usize),
            reply: None,
            pause: rng.below(4) as usize,
            farewells: farewells.iter().copied().collect(),
            hasty: false,
            server: Some(Arc::clone(server)),
            falters: false,
        };
        match behaviour {
            Behaviour::Answers(status) => plan.reply = Some(Reply::Response(status)),
            Behaviour::Rambles => plan.reply = Some(Reply::LateResponse(200)),
            Behaviour::Babbles => {
                plan.reply = Some(Reply::Noise);
                plan.server.take_if(|_| rng.chance(1, 2));
            }
            Behaviour::Leaves => {
                plan.reply = Some(Reply::Fragment);
                plan.hasty = !plan.farewells.is_empty() && rng.chance(1, 4);
                plan.falters = rng.chance(1, 3);
            }
            Behaviour::Mute => {
                plan.farewells.clear();
                plan.server = None;
            }
            Behaviour::Refuses => plan.opening = Opening::Refused,
            Behaviour::Unreachable => plan.opening = Opening::Ignored,
            Behaviour::NoRoute => {
                let openings = [Opening::Impossible, Opening::Unsent, Opening::Unwatched];
                plan.opening = *rng.pick(&openings).expect("not empty");
            }
            Behaviour::Erratic => {
                let behaviour = *rng.pick(STEADY).expect("not empty");
                return Plan::draw(behaviour, server, rng);
            }
        }
        plan
    }
}

/// The probe's end of a connection.
#[derive(Debug)]
enum Socket {
    /// It could not even be asked for.
    Missing,
    Stream(ConnectionId),
    Datagram {
        token: Option<Token>,
        /// The event loop was not told of what came.
        is_news: bool,
        /// The probe did not take it.
        is_unread: bool,
    },
}

/// One connection, from the moment a probe asks for it, or a socket that only
/// exchanges datagrams with one backend.
#[derive(Debug)]
pub struct Connection {
    pub endpoint: Endpoint,
    socket: Socket,
    /// Whether the probe still holds it.
    pub open: bool,
    /// Whether the backend accepted it, or replied to the datagram. `None` until
    /// that is known.
    pub accepted: Option<bool>,
    /// The bytes that the backend took. Those of TLS are in `wire`, and what they mean
    /// is here.
    pub request: Vec<u8>,
    pub wire: Vec<u8>,
    /// Whether the probe began with a handshake, and the side of the backend, if it has
    /// one.
    pub secure: bool,
    session: Option<Session>,
    /// What the backend shows in a handshake.
    pub front: Front,
    /// How many bytes the probe can write before the backend takes some.
    room: usize,
    /// The backend takes a break.
    rests: bool,
    /// What the backend answers, once it had the whole request.
    pub truth: Truth,
    /// How many bytes of the answer have arrived, decrypted.
    pub arrived: usize,
    /// How the backend left, once it has.
    pub farewell: Option<Farewell>,
    plan: Plan,
    /// What the backend still has to say, once it had the whole request.
    packets: Option<VecDeque<Vec<u8>>>,
}

impl Connection {
    fn new(endpoint: Endpoint, socket: Socket, front: Front, plan: Plan) -> Self {
        Connection {
            endpoint,
            open: !matches!(socket, Socket::Missing),
            accepted: None,
            request: Vec::new(),
            wire: Vec::new(),
            secure: false,
            session: None,
            front,
            room: ROOM,
            rests: false,
            truth: Truth::Nothing,
            arrived: 0,
            farewell: None,
            plan,
            packets: None,
            socket,
        }
    }

    fn token(&self, network: &SimNetwork) -> Option<Token> {
        match self.socket {
            Socket::Missing => None,
            Socket::Stream(id) => network.connection(id).token,
            Socket::Datagram { token, .. } => token,
        }
    }

    /// How much of its handshake the backend sent.
    pub fn shown(&self) -> Shown {
        let session = self.session.as_ref();
        session.map_or_else(Shown::default, |session| session.shown)
    }

    /// The name that the probe asked for in its ClientHello, once the backend read it.
    pub fn asked_for(&self) -> Option<Option<&str>> {
        self.session.as_ref()?.asked_for()
    }

    /// Whether the probe could write all it has to, whenever it wanted to.
    pub fn has_room(&self) -> bool {
        self.room == ROOM
    }

    /// The backend does the next thing it can. `false` when there is none, for
    /// now.
    fn step(&mut self, network: &SimNetwork, rng: &mut Rng) -> bool {
        let id = match &mut self.socket {
            Socket::Stream(id) if network.connection(*id).held => *id,
            Socket::Datagram {
                is_news, is_unread, ..
            } if self.accepted.is_none() => {
                self.accepted = match (self.plan.opening, self.plan.reply) {
                    (Opening::Accepted, Some(_)) => Some(true),
                    (Opening::Refused, _) => Some(false),
                    _ => None,
                };
                (*is_news, *is_unread) = (self.accepted.is_some(), self.accepted.is_some());
                return self.accepted.is_some();
            }
            _ => return false,
        };
        match (self.accepted, self.plan.opening) {
            (Some(true), _) => {}
            (None, Opening::Accepted) => {
                network.establish(id);
                self.accepted = Some(true);
                return true;
            }
            (None, Opening::Refused) => {
                network.refuse(id, ErrorKind::ConnectionRefused);
                self.accepted = Some(false);
                return true;
            }
            _ => return false,
        }
        if network.connection(id).unsent > 0 && !self.plan.hasty {
            self.receive(network, id);
            let answers = self
                .session
                .as_mut()
                .is_some_and(|session| session.next_length().is_some());
            let room = match answers {
                true => self.plan.last_room.take(),
                false => self.plan.rooms.pop_front(),
            };
            let room = room.unwrap_or(ROOM);
            network.set_send_buffer(id, room);
            self.room = room;
            if self.plan.falters
                && let Some(session) = &mut self.session
                && let Some(length) = session.next_length()
            {
                self.plan.falters = false;
                self.plan.reply = None;
                session.falter(rng.index(length).expect("a packet"));
                self.packets = Some(VecDeque::new());
            }
            // Who knows nothing of TLS answers to a handshake as to anything else.
            let is_whole = self.secure && self.session.is_none()
                || Request::read(&self.request, self.secure).is_some();
            if let Some(reply) = self.plan.reply.take_if(|_| is_whole) {
                let answer = Answer::new(reply, Request::is_http2(&self.request), rng);
                self.truth = answer.truth;
                self.packets = Some(answer.packets);
                if let (Some(session), Some(packets)) = (&mut self.session, &mut self.packets) {
                    packets.drain(..).for_each(|packet| session.say(&packet));
                }
            }
            return true;
        }
        if std::mem::take(&mut self.rests) {
            return false;
        }
        if let Some(session) = &mut self.session
            && let Some(length) = session.next_length()
        {
            let size = match rng.chance(1, 2) {
                true => length,
                false => 1 + rng.index(length).expect("a packet"),
            };
            if size < length && self.plan.pause > 0 {
                self.plan.pause -= 1;
                self.rests = true;
            }
            let (piece, brought) = session.send(size);
            assert_eq!(network.send(id, &piece), size, "a record fits on it");
            self.arrived += brought;
            return true;
        }
        if self.plan.pause > 0 && self.packets.as_ref().map(VecDeque::len) == Some(self.plan.pause)
        {
            self.plan.pause = 0;
            return false;
        }
        if let Some(packet) = self.packets.as_mut().and_then(VecDeque::pop_front) {
            let sent = network.send(id, &packet);
            assert_eq!(sent, packet.len(), "an answer fits on a connection");
            self.arrived += sent;
            return true;
        }
        if self.packets.is_none() && !self.plan.hasty {
            return false;
        }
        self.farewell = match self.plan.farewells.pop_front() {
            None => return false,
            Some(Farewell::Close) => {
                network.end(id);
                // Its system still takes what the probe writes.
                network.set_send_buffer(id, ROOM);
                self.room = ROOM;
                Some(Farewell::Close)
            }
            Some(Farewell::Reset) => {
                network.reset(id);
                Some(Farewell::Reset)
            }
        };
        true
    }

    /// The backend takes what the probe wrote.
    fn receive(&mut self, network: &SimNetwork, id: ConnectionId) {
        let bytes = network.receive(id, usize::MAX);
        if self.wire.is_empty() && self.request.is_empty() {
            self.secure = bytes.first() == Some(&HANDSHAKE);
        }
        if !self.secure {
            self.request.extend(bytes);
            return;
        }
        self.wire.extend(&bytes);
        if self.session.is_none() {
            self.session = self.plan.server.take().as_ref().map(Session::new);
        }
        if let Some(session) = &mut self.session {
            self.request.extend(session.hear(&bytes));
        }
    }
}

struct State {
    rng: Rng,
    network: SimNetwork,
    backends: BTreeMap<Endpoint, (Behaviour, Front)>,
    /// Those that a backend had, which take a while to make.
    servers: BTreeMap<Front, Arc<ServerConfig>>,
    connections: Vec<Connection>,
}

/// The network with its backends, which the checkers and the walk share.
#[derive(Clone)]
pub struct Network(Rc<RefCell<State>>);

impl Network {
    pub fn new(rng: Rng) -> Self {
        Network(Rc::new(RefCell::new(State {
            rng,
            network: SimNetwork::new(ROOM, ROOM),
            backends: BTreeMap::new(),
            servers: BTreeMap::new(),
            connections: Vec::new(),
        })))
    }

    pub fn behaviour(&self, endpoint: &Endpoint) -> Option<Behaviour> {
        self.backend(endpoint).map(|(behaviour, _)| behaviour)
    }

    pub fn backend(&self, endpoint: &Endpoint) -> Option<(Behaviour, Front)> {
        self.0.borrow().backends.get(endpoint).copied()
    }

    /// Change what the backend at `endpoint` does with the connections to come.
    pub fn behave(&self, endpoint: Endpoint, behaviour: Behaviour, front: Front) {
        let backends = &mut self.0.borrow_mut().backends;
        backends.insert(endpoint, (behaviour, front));
    }

    /// Read something of the connections, in the order they were asked for.
    pub fn look<R>(&self, read: impl FnOnce(&[Connection]) -> R) -> R {
        let state = &mut *self.0.borrow_mut();
        for connection in state.connections.iter_mut().filter(|one| one.open) {
            if let Socket::Stream(id) = connection.socket
                && !state.network.connection(id).held
            {
                // What the probe wrote before it left still arrives.
                connection.receive(&state.network, id);
                connection.open = false;
            }
        }
        read(&state.connections)
    }

    /// The token of a connection that a probe holds.
    pub fn token(&self, connection: usize) -> Option<Token> {
        let state = self.0.borrow();
        state.connections[connection].token(&state.network)
    }

    /// One of the backends does something, if any can.
    pub fn step(&self) {
        let state = &mut *self.0.borrow_mut();
        let mut order: Vec<usize> = (0..state.connections.len())
            .filter(|index| state.connections[*index].open)
            .collect();
        while let Some(index) = state.rng.index(order.len()) {
            let connection = &mut state.connections[order.swap_remove(index)];
            if connection.step(&state.network, &mut state.rng) {
                break;
            }
        }
    }

    /// The backends do all they can. `false` when none could do anything.
    pub fn rush(&self) -> bool {
        let state = &mut *self.0.borrow_mut();
        let mut moved = false;
        for connection in state.connections.iter_mut().filter(|one| one.open) {
            while connection.step(&state.network, &mut state.rng) {
                moved = true;
            }
        }
        moved
    }

    /// The connections that something happened to since the last call.
    pub fn news(&self) -> Vec<Token> {
        let state = &mut *self.0.borrow_mut();
        let events = state.network.epoll_wait();
        let mut told: Vec<Token> = events.into_iter().map(|(token, _)| token).collect();
        for connection in state.connections.iter_mut().filter(|one| one.open) {
            if let Socket::Datagram { token, is_news, .. } = &mut connection.socket
                && std::mem::take(is_news)
            {
                told.extend(*token);
            }
        }
        told
    }

    /// What the backend at `endpoint` will do with the connection that a probe
    /// asks for.
    fn plan(&self, endpoint: &Endpoint) -> (Front, Plan) {
        let state = &mut *self.0.borrow_mut();
        let backend = state.backends.get(endpoint).copied();
        let (behaviour, front) = backend.expect("the walk placed them all");
        let server = state.servers.entry(front).or_insert_with(|| front.server());
        (front, Plan::draw(behaviour, server, &mut state.rng))
    }

    /// Check that a token names no connection that a probe holds.
    fn check_token(&self, token: Token) {
        let state = self.0.borrow();
        let mut open = state.connections.iter().filter(|one| one.open);
        let taken = open.find(|one| one.token(&state.network) == Some(token));
        assert!(taken.is_none(), "{token:?} already names {taken:?}");
    }
}

impl transport::Network for Network {
    type Stream = SimStream;
    type Listener = std::convert::Infallible;

    fn dial(&self, address: SocketAddr, unix_path: Option<&str>) -> io::Result<SimStream> {
        let endpoint = match unix_path {
            Some(path) => Endpoint::Unix(path.to_owned()),
            None => Endpoint::Tcp(address),
        };
        let (front, mut plan) = self.plan(&endpoint);
        let state = &mut *self.0.borrow_mut();
        let mut room = ROOM;
        let dialed = match plan.opening {
            Opening::Impossible | Opening::Unsent => Err(ErrorKind::NetworkUnreachable.into()),
            // A UNIX socket answers at once.
            Opening::Refused | Opening::Ignored if unix_path.is_some() => {
                Err(ErrorKind::ConnectionRefused.into())
            }
            _ => {
                room = plan.rooms.pop_front().unwrap_or(ROOM);
                state.network.set_buffers(room, ROOM);
                state.network.dial(address, unix_path)
            }
        };
        let opening = plan.opening;
        let socket = match &dialed {
            Ok(stream) => Socket::Stream(stream.id()),
            Err(_) => Socket::Missing,
        };
        let mut connection = Connection::new(endpoint, socket, front, plan);
        connection.room = room;
        if opening == Opening::Unwatched {
            state.network.fail_next_registration(ErrorKind::StorageFull);
        }
        if dialed.is_err() || opening == Opening::Unwatched {
            connection.accepted = Some(false);
        } else if unix_path.is_some() {
            connection.accepted = Some(true);
        }
        state.connections.push(connection);
        dialed
    }

    fn register(&self, stream: &mut SimStream, token: Token, interest: Interest) -> io::Result<()> {
        self.check_token(token);
        self.0.borrow().network.register(stream, token, interest)
    }

    fn deregister(&self, stream: &mut SimStream) -> io::Result<()> {
        self.0.borrow().network.deregister(stream)
    }
}

/// A socket that only exchanges datagrams with one backend.
pub struct Datagram {
    network: Network,
    index: usize,
}

impl Datagram {
    fn with<R>(&self, call: impl FnOnce(&mut Connection) -> R) -> R {
        call(&mut self.network.0.borrow_mut().connections[self.index])
    }
}

impl fmt::Debug for Datagram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Datagram").field(&self.index).finish()
    }
}

impl Drop for Datagram {
    fn drop(&mut self) {
        self.with(|connection| connection.open = false);
    }
}

impl UdpProbeNetwork for Network {
    type Datagram = Datagram;

    fn connect_datagram(&self, address: SocketAddr) -> io::Result<Datagram> {
        let endpoint = Endpoint::Udp(address);
        let (front, plan) = self.plan(&endpoint);
        let connections = &mut self.0.borrow_mut().connections;
        let is_possible = plan.opening != Opening::Impossible;
        let socket = if is_possible {
            Socket::Datagram {
                token: None,
                is_news: false,
                is_unread: false,
            }
        } else {
            Socket::Missing
        };
        let fails = matches!(
            plan.opening,
            Opening::Impossible | Opening::Unsent | Opening::Unwatched
        );
        let mut connection = Connection::new(endpoint, socket, front, plan);
        connection.accepted = fails.then_some(false);
        connections.push(connection);
        if is_possible {
            Ok(Datagram {
                network: self.clone(),
                index: connections.len() - 1,
            })
        } else {
            Err(ErrorKind::NetworkUnreachable.into())
        }
    }

    fn register_datagram(&self, socket: &mut Datagram, token: Token) -> io::Result<()> {
        self.check_token(token);
        socket.with(|connection| match &mut connection.socket {
            _ if connection.plan.opening == Opening::Unwatched => {
                Err(ErrorKind::StorageFull.into())
            }
            Socket::Datagram { token: watch, .. } => {
                *watch = Some(token);
                Ok(())
            }
            other => unreachable!("a probe holds {other:?}"),
        })
    }

    fn deregister_datagram(&self, socket: &mut Datagram) -> io::Result<()> {
        socket.with(|connection| {
            if let Socket::Datagram { token, .. } = &mut connection.socket {
                *token = None;
            }
            Ok(())
        })
    }

    fn send(&self, socket: &Datagram, payload: &[u8]) -> io::Result<usize> {
        socket.with(|connection| {
            if connection.plan.opening == Opening::Unsent {
                return Err(ErrorKind::PermissionDenied.into());
            }
            connection.request.extend(payload);
            Ok(payload.len())
        })
    }

    /// What a backend replies matters less than that it does.
    fn recv(&self, socket: &Datagram, buffer: &mut [u8]) -> io::Result<usize> {
        socket.with(|connection| {
            let is_unread = match &mut connection.socket {
                Socket::Datagram { is_unread, .. } => std::mem::take(is_unread),
                _ => false,
            };
            match connection.accepted {
                Some(true) if is_unread => Ok(buffer.len()),
                Some(false) if is_unread => Err(ErrorKind::ConnectionRefused.into()),
                _ => Err(ErrorKind::WouldBlock.into()),
            }
        })
    }
}
