//! A network held in memory, whose sockets and whose epoll answer like Linux's.
//!
//! [`SimNetwork`] is the [`Network`] of a simulated worker, [`SimStream`] one of its
//! connections, and [`SimListener`] a socket that takes some. The harness plays all the
//! rest. It connects the clients and ends the connects of the proxy, it sends and
//! receives as the peer of every connection, and it takes the events with
//! [`SimNetwork::epoll_wait`]. Nothing moves by itself: what the harness does not do
//! does not happen.
//!
//! # Events
//!
//! A proxy that misses an event which comes once sleeps for ever. A harness finds
//! that bug only if it never gives an event that the kernel would not give. The
//! rules here are those of Linux, for a socket watched with the edge trigger:
//!
//! - **What wakes a connection**: bytes that arrive, the end of the stream, a
//!   reset, the end of a connect, a `shutdown`. Room for a write wakes it only
//!   when somebody was told that there was none, by a write cut short or by an
//!   event without `WRITABLE`, and once a third of the buffer is free.
//! - **What wakes a listener**: each client that connects, and nothing else.
//! - **What its event says**: everything that is true when `epoll_wait` returns,
//!   and not only what woke it. Several wake-ups make one event.
//! - **What does not wake it**: bytes left unread, room left unused, connections left
//!   in the queue of a listener. No event repeats them.
//!
//! `crates/testing/sim/src/linux.rs` runs the same steps on a real socket watched by a real
//! epoll, and compares every answer and every event.
//!
//! # What is left out
//!
//! Urgent data, TCP Fast Open and keep-alive. The buffers do not grow by
//! themselves, see [`SimNetwork::set_send_buffer`]. A Unix socket connects at once
//! and then behaves like a TCP one. There is no network interface to listen on.
//!
//! # Several processes
//!
//! A machine can run several workers, each a process with its own [`SimNetwork`]
//! ([`SimNetwork::another_process`]): its epoll and its connections are its own, and the
//! kernel is the same. Their listeners may share an address, as `SO_REUSEPORT` lets those
//! of Sōzu do, and [`SimNetwork::connect`] says which one a client meets. One listener can
//! also be in several processes at once ([`SimNetwork::share`]): each of their epolls
//! tells of a client, the first process that accepts has it, and the socket is closed when
//! none of them holds it any more. So can a UDP socket ([`SimNetwork::share_udp`]).
//!
//! # Example
//!
//! ```
//! use sozu_proto::{Interest, Token, socket::SocketResult, transport::{Network, Transport}};
//! use sozu_runtime_moonpool::net::SimNetwork;
//!
//! let network = SimNetwork::new(64, 64);
//! let (client, mut front) = network.accept(([192, 0, 2, 1], 4000).into(), ([192, 0, 2, 2], 443).into());
//! network.register(&mut front, Token(1), Interest::READABLE)?;
//! assert!(network.epoll_wait().is_empty(), "nothing arrived");
//!
//! network.send(client, b"hello");
//! let (token, ready) = network.epoll_wait()[0];
//! assert!(token == Token(1) && ready.is_readable());
//! let mut buf = [0; 3];
//! assert_eq!(front.socket_read(&mut buf), (3, SocketResult::Continue));
//! assert!(network.epoll_wait().is_empty(), "no event repeats the two bytes that are left");
//! # Ok::<(), std::io::Error>(())
//! ```

use std::{
    cell::{RefCell, RefMut},
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    io::{self, ErrorKind, IoSlice, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr},
    rc::Rc,
};

use rusty_ulid::Ulid;
use sozu_command_lib::ready::Ready;
use sozu_proto::{
    Interest, Token,
    socket::{ServerBindError, SocketResult, TransportProtocol},
    transport::{self, HttpStream, Network, Transport},
};

pub use datagram::{Arrival, Datagram, SimUdp, UdpView};
pub use secured::Secured;

mod datagram;
mod secured;

use datagram::{Udp, UdpId};

/// One connection of a [`SimNetwork`]. They are numbered in the order they open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnectionId(usize);

/// One listener of a [`SimNetwork`], numbered in the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ListenerId(usize);

/// One process of the machine, by the place of its epoll in [`Kernel::woken`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ProcessId(usize);

/// How far a connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The proxy dialed, and the peer has not answered (`SYN_SENT`).
    Connecting,
    /// From the answer of the peer until both sides are done (`ESTABLISHED` to
    /// `LAST_ACK`).
    Established,
    /// The connect failed, a reset came, or each side received the end of the
    /// other (`CLOSE`).
    Closed,
}

/// How the proxy ended its stream, once the peer knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// The peer received the end, behind the last byte.
    Fin,
    /// The proxy's side reset the connection. What the peer had not received is
    /// lost.
    Reset,
}

/// What a harness can see of a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionView {
    /// Whether the proxy dialed it. Otherwise a client opened it.
    pub dialed: bool,
    /// The address that the proxy dialed, or the one of the client.
    pub peer: SocketAddr,
    /// The Unix socket that the proxy dialed instead of `peer`.
    pub unix_path: Option<String>,
    pub phase: Phase,
    /// Whether it waits in the queue of a listener for the proxy to accept it.
    pub queued: bool,
    /// Whether the proxy still holds it, or its listener does while it is queued. The
    /// proxy closes it by dropping its [`SimStream`].
    pub held: bool,
    /// The token that its events come under, when it is registered.
    pub token: Option<Token>,
    /// How many bytes the proxy read, and how many it wrote, since the start.
    pub read: usize,
    pub written: usize,
    /// How many bytes arrived, and wait for the proxy to read them.
    pub unread: usize,
    /// How many bytes the proxy wrote, and wait for the peer to receive them.
    pub unsent: usize,
    /// Whether the proxy was told that there was no room, so that an event will
    /// tell it when there is again. Without it, a proxy that sleeps on bytes it
    /// has to write sleeps for ever.
    pub waits_for_room: bool,
    /// Whether its last write took less than what the proxy gave, which has the rest still
    /// to write. One that wrote all it had may be told that there is no more room as well,
    /// as `waits_for_room` then says.
    pub cut_short: bool,
    /// Whether the proxy closed it while it knew of no room: it had been told that
    /// there was none, and no event and no write had told it otherwise. The peer
    /// may have made room since, as `waits_for_room` then says, but what the proxy
    /// still had to write is lost all the same.
    pub left_without_room: bool,
    /// Whether an event would call it writable: some room is not enough for Linux.
    pub writable: bool,
    /// Whether the proxy ended its stream, behind the bytes that it wrote.
    pub send_ended: bool,
    /// Whether the peer ended its own, behind the bytes that it sent.
    pub peer_ended: bool,
    /// What went wrong, as long as no call told the proxy.
    pub error: Option<ErrorKind>,
    pub ending: Option<Ending>,
}

impl ConnectionView {
    /// Whether it is a client without a session: it waits in the queue of a listener, or
    /// the worker accepted it and keeps it in its own queue until there is room.
    pub fn is_outside(&self) -> bool {
        self.queued || (!self.dialed && self.held && self.token.is_none())
    }
}

/// What a harness can see of a listener that is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenerView {
    pub address: SocketAddr,
    /// The token that its events come under for the process that looks, when it
    /// registered it.
    pub token: Option<Token>,
    /// The connections that the proxy did not accept yet, the oldest first.
    pub queue: Vec<ConnectionId>,
    /// Whether the queue is full: the next client that connects hears nothing.
    pub is_full: bool,
}

/// The network of one simulated worker, and the kernel under it. A clone is the
/// same network.
#[derive(Clone)]
pub struct SimNetwork {
    kernel: Rc<RefCell<Kernel>>,
    meanwhile: Rc<RefCell<Option<Meanwhile>>>,
    /// The process of this worker.
    process: ProcessId,
}

/// The backlog that `server_bind` gives to `listen(2)` (`crates/proto/src/socket.rs`).
const BACKLOG: usize = 1024;

type Meanwhile = Box<dyn FnMut(&SimNetwork)>;

/// What the harness does to the network.
impl SimNetwork {
    /// A network without connections. The next ones hold up to `send_buffer` bytes
    /// that the proxy wrote and `receive_buffer` bytes that it did not read.
    /// Buffers of a few bytes make short reads and writes frequent.
    pub fn new(send_buffer: usize, receive_buffer: usize) -> Self {
        SimNetwork {
            kernel: Rc::new(RefCell::new(Kernel {
                sockets: Vec::new(),
                listeners: BTreeMap::new(),
                opened_listeners: 0,
                backlog: BACKLOG,
                woken: vec![Vec::new()],
                send_buffer,
                receive_buffer,
                failing_dials: BTreeMap::new(),
                failed_dials: Vec::new(),
                failing_registration: None,
                udp: Udp::default(),
            })),
            meanwhile: Rc::default(),
            process: ProcessId(0),
        }
    }

    /// The network of another process of the machine. What the harness does to the peers
    /// can go through any of them.
    pub fn another_process(&self) -> SimNetwork {
        let woken = &mut self.kernel.borrow_mut().woken;
        woken.push(Vec::new());
        SimNetwork {
            kernel: Rc::clone(&self.kernel),
            meanwhile: Rc::default(),
            process: ProcessId(woken.len() - 1),
        }
    }

    /// Give this process a descriptor of `listener`, whichever process has it, as a message
    /// between them does (`SCM_RIGHTS`). They have one queue, and any of them can accept
    /// from it.
    pub fn share(&self, listener: &SimListener) -> SimListener {
        let mut kernel = self.kernel.borrow_mut();
        let is_new = kernel.listener(listener.id).holders.insert(self.process);
        assert!(is_new, "the process has {listener:?} already");
        drop(kernel);
        SimListener {
            network: self.clone(),
            id: listener.id,
            address: listener.address,
        }
    }

    /// The size of the buffers of the connections that open from now on.
    pub fn set_buffers(&self, send_buffer: usize, receive_buffer: usize) {
        let mut kernel = self.kernel.borrow_mut();
        (kernel.send_buffer, kernel.receive_buffer) = (send_buffer, receive_buffer);
    }

    /// A client at `peer` connects to `local`, and the proxy accepts it. The
    /// harness plays the client, and gives the stream to the proxy. No listener is
    /// needed: see [`Self::connect`] for a proxy that has its own.
    pub fn accept(&self, peer: SocketAddr, local: SocketAddr) -> (ConnectionId, SimStream) {
        let mut kernel = self.kernel.borrow_mut();
        let id = kernel.open_client(peer, local, Some(self.process));
        drop(kernel);
        (id, self.stream(id))
    }

    /// A client at `peer` connects to `local`. The connection is established, and waits
    /// in the queue of the listener there for the proxy to [accept](Network::accept)
    /// it: the client can already send, end its stream or reset it.
    ///
    /// `ConnectionRefused` says that nobody listens there, and `WouldBlock` that the
    /// queue is full: the client hears nothing, and tries again later.
    ///
    /// When several listeners share the address, the port of the client says which one it
    /// meets, whether or not a process still accepts there. Linux takes a hash of the two
    /// addresses (`reuseport_select_sock`), and does not look for a better one either.
    pub fn connect(&self, peer: SocketAddr, local: SocketAddr) -> Result<ConnectionId, ErrorKind> {
        let mut kernel = self.kernel.borrow_mut();
        let there = kernel.listeners.iter().filter(|(_, l)| l.address == local);
        let there: Vec<_> = there.map(|(id, _)| *id).collect();
        let nth = usize::from(peer.port()).checked_rem(there.len());
        let listener = there[nth.ok_or(ErrorKind::ConnectionRefused)?];
        if kernel.listener(listener).is_full() {
            return Err(ErrorKind::WouldBlock);
        }
        let id = kernel.open_client(peer, local, None);
        kernel.sockets[id.0].queued = true;
        kernel.listener(listener).queue.push_back(id);
        kernel.wake_listener(listener);
        Ok(id)
    }

    /// The backlog of the listeners that open from now on, instead of the one that
    /// Sōzu asks for: their queue holds one connection more, and then it is full.
    pub fn set_backlog(&self, backlog: usize) {
        self.kernel.borrow_mut().backlog = backlog;
    }

    /// Every listener that is open, the oldest first.
    pub fn listeners(&self) -> Vec<ListenerView> {
        let kernel = self.kernel.borrow();
        let views = kernel.listeners.values().map(|its| its.view(self.process));
        views.collect()
    }

    /// Make every [`Network::dial`] to `address` fail at once with `error`: no
    /// route, no descriptor left. `None` ends that.
    pub fn fail_dials(&self, address: SocketAddr, error: Option<ErrorKind>) {
        let mut kernel = self.kernel.borrow_mut();
        match error {
            Some(error) => kernel.failing_dials.insert(address, error),
            None => kernel.failing_dials.remove(&address),
        };
    }

    /// The dials that failed that way since the last call, in order.
    pub fn take_failed_dials(&self) -> Vec<SocketAddr> {
        std::mem::take(&mut self.kernel.borrow_mut().failed_dials)
    }

    /// Make the next [`Network::register`] or [`Network::register_listener`] fail with
    /// `error`.
    pub fn fail_next_registration(&self, error: ErrorKind) {
        self.kernel.borrow_mut().failing_registration = Some(error);
    }

    /// The peer accepts the connect.
    ///
    /// # Panics
    ///
    /// When there is no connect in progress. The same holds for
    /// [`Self::refuse`].
    pub fn establish(&self, id: ConnectionId) {
        let mut kernel = self.kernel.borrow_mut();
        kernel.connecting(id).phase = Phase::Established;
        kernel.wake(id, Wake::State);
    }

    /// The connect fails: `ConnectionRefused` when the peer refuses it, `TimedOut`
    /// when the kernel gave up on its answer.
    pub fn refuse(&self, id: ConnectionId, error: ErrorKind) {
        let mut kernel = self.kernel.borrow_mut();
        kernel.connecting(id).fail(error);
        kernel.wake(id, Wake::State);
    }

    /// The peer sends `bytes`, and they arrive at once. The answer says how many
    /// fit in the receive buffer: the peer still has the others. On a connection
    /// that is over, none does, and bytes for one that the proxy closed reset it.
    ///
    /// # Panics
    ///
    /// When the peer ended its stream before, or nobody accepted the connection.
    pub fn send(&self, id: ConnectionId, bytes: &[u8]) -> usize {
        let mut kernel = self.kernel.borrow_mut();
        let socket = kernel.connected(id);
        let ended = socket.peer_ended || socket.farewell != Farewell::Unsaid;
        assert!(!ended, "the peer of {id:?} ended its stream");
        if socket.phase == Phase::Closed || bytes.is_empty() {
            return 0;
        }
        // Nobody can read these bytes any more, and a reset says so
        // (`tcp_rcv_state_process`, `TCPAbortOnData`).
        if socket.receive_ended && socket.send_ended {
            socket.abort();
            kernel.wake(id, Wake::State);
            return 0;
        }
        let room = socket.receive_buffer - socket.arrived.len();
        let size = bytes.len().min(room);
        if size > 0 {
            socket.arrived.extend(&bytes[..size]);
            kernel.wake(id, Wake::Readable);
        }
        size
    }

    /// The peer ends its stream, behind everything it sent. It may go on
    /// receiving.
    pub fn end(&self, id: ConnectionId) {
        let mut kernel = self.kernel.borrow_mut();
        let socket = kernel.connected(id);
        if socket.phase == Phase::Closed || socket.peer_ended {
            return;
        }
        (socket.peer_ended, socket.receive_ended) = (true, true);
        socket.close_when_done();
        kernel.wake(id, Wake::State);
    }

    /// The peer says inside its stream that it ends there, as a TLS client does
    /// (`close_notify`). [`Transport::socket_read`] gives that end along with the last
    /// bytes, and no event tells it apart from them. The peer may also [end](Self::end)
    /// the stream, right behind.
    ///
    /// # Panics
    ///
    /// When the peer ended its stream before, or nobody accepted the connection.
    pub fn say_the_end(&self, id: ConnectionId) {
        let mut kernel = self.kernel.borrow_mut();
        let socket = kernel.connected(id);
        assert!(!socket.peer_ended, "the peer of {id:?} ended its stream");
        if socket.phase != Phase::Closed && socket.farewell == Farewell::Unsaid {
            socket.farewell = Farewell::Unread;
            kernel.wake(id, Wake::Readable);
        }
    }

    /// The peer resets the connection. The proxy can still read what arrived
    /// before.
    pub fn reset(&self, id: ConnectionId) {
        let mut kernel = self.kernel.borrow_mut();
        let socket = kernel.connected(id);
        if socket.phase == Phase::Closed {
            return;
        }
        // `tcp_reset`: after the end of the peer's stream (`CLOSE_WAIT`), only a
        // write can meet the reset.
        socket.fail(if socket.peer_ended && !socket.send_ended {
            ErrorKind::BrokenPipe
        } else {
            ErrorKind::ConnectionReset
        });
        kernel.wake(id, Wake::State);
    }

    /// The peer receives up to `max` of the bytes that the proxy wrote, which frees
    /// their room. With the last of them comes the end of the stream, if the proxy
    /// ended it: see [`ConnectionView::ending`].
    pub fn receive(&self, id: ConnectionId, max: usize) -> Vec<u8> {
        let mut kernel = self.kernel.borrow_mut();
        let socket = &mut kernel.sockets[id.0];
        let size = max.min(socket.sending.len());
        let bytes = socket.sending.drain(..size).collect();
        let ends = socket.phase == Phase::Established
            && socket.send_ended
            && socket.sending.is_empty()
            && socket.ending.is_none();
        if ends {
            socket.ending = Some(Ending::Fin);
            socket.close_when_done();
            kernel.wake(id, Wake::State);
        }
        kernel.wake_for_room(id);
        bytes
    }

    /// How many bytes the peer can still [send](Self::send) before the receive buffer
    /// is full.
    pub fn receive_room(&self, id: ConnectionId) -> usize {
        let socket = &self.kernel.borrow().sockets[id.0];
        socket.receive_buffer - socket.arrived.len()
    }

    /// The first bytes that the proxy wrote and the peer did not receive, up to `max`.
    /// They stay where they are, for something that carries them to a peer of its own,
    /// and calls [`Self::receive`] for those that it could carry.
    pub fn unsent(&self, id: ConnectionId, max: usize) -> Vec<u8> {
        let sending = &self.kernel.borrow().sockets[id.0].sending;
        sending.iter().take(max).copied().collect()
    }

    /// Change how many bytes the proxy can write before the peer receives them.
    /// What was written already stays.
    pub fn set_send_buffer(&self, id: ConnectionId, size: usize) {
        let mut kernel = self.kernel.borrow_mut();
        kernel.sockets[id.0].send_buffer = size;
        kernel.wake_for_room(id);
    }

    /// Take the events, as `epoll_wait(2)` returns them: at most one for each
    /// connection and each listener, in the order they woke. They are what the kernel knows now. A
    /// harness that dispatches one of them after another lets the network move in
    /// between, as a real one does.
    ///
    /// # Panics
    ///
    /// When two sockets are watched under one token. That is not a rule of the kernel,
    /// but the proxy could not tell their events apart.
    pub fn epoll_wait(&self) -> Vec<(Token, Ready)> {
        let mut kernel = self.kernel.borrow_mut();
        kernel.check_tokens(self.process);
        let events = std::mem::take(&mut kernel.woken[self.process.0])
            .into_iter()
            .filter_map(|source| match source {
                Source::Connection(id) => kernel.sockets[id.0].event(),
                Source::Listener(id) => kernel.listener(id).event(self.process),
                Source::Udp(id) => kernel.udp_event(id, self.process),
            })
            .collect();
        kernel.check_invariants();
        events
    }

    /// Whether nothing woke a socket since the last [`Self::epoll_wait`].
    pub fn is_quiet(&self) -> bool {
        self.kernel.borrow().woken[self.process.0].is_empty()
    }

    /// Run `step` before every call of the proxy that can meet a change: all but the
    /// addresses and the close. The rest of the world does not stop while a session
    /// works, and `step` can do anything that a harness can: send bytes between two
    /// reads of one pass, reset the connection that is about to be written to. It
    /// replaces the one before.
    pub fn meanwhile(&self, step: impl FnMut(&SimNetwork) + 'static) {
        *self.meanwhile.borrow_mut() = Some(Box::new(step));
    }

    /// Every connection that was ever opened, in order.
    pub fn connections(&self) -> Vec<(ConnectionId, ConnectionView)> {
        let kernel = self.kernel.borrow();
        let ids = (0..kernel.sockets.len()).map(ConnectionId);
        ids.map(|id| (id, kernel.sockets[id.0].view())).collect()
    }

    pub fn connection(&self, id: ConnectionId) -> ConnectionView {
        self.kernel.borrow().sockets[id.0].view()
    }

    /// Whether this process holds the connection: it accepted or dialed it, and did not
    /// close it.
    pub fn holds(&self, id: ConnectionId) -> bool {
        self.kernel.borrow().sockets[id.0].is_held_by(self.process)
    }

    /// The connection `id`, for the proxy.
    fn stream(&self, id: ConnectionId) -> SimStream {
        SimStream {
            network: self.clone(),
            id,
            reset: false,
        }
    }

    /// Close whatever the proxy left open, as the end of its process does. A hard stop leaves
    /// the sessions as they are.
    pub fn exit(&self) {
        let mut kernel = self.kernel.borrow_mut();
        let listeners: Vec<_> = kernel.listeners.keys().copied().collect();
        for id in listeners {
            // Its epoll is closed as well.
            kernel.unwatch_listener(id, self.process);
            kernel.close_listener(id, self.process);
        }
        for id in (0..kernel.sockets.len()).map(ConnectionId) {
            if kernel.sockets[id.0].is_held_by(self.process) {
                kernel.close(id);
            }
        }
        let udp: Vec<_> = kernel.udp.sockets.keys().copied().collect();
        for id in udp {
            kernel.unwatch_udp(id, self.process);
            kernel.close_udp(id, self.process);
        }
        kernel.check_invariants();
    }

    /// A call of the proxy: the rest of the network moves first.
    fn call(&self) -> RefMut<'_, Kernel> {
        let step = self.meanwhile.borrow_mut().take();
        if let Some(mut step) = step {
            step(self);
            self.meanwhile.borrow_mut().get_or_insert(step);
        }
        self.kernel.borrow_mut()
    }
}

impl Network for SimNetwork {
    type Stream = SimStream;
    type Listener = SimListener;

    fn dial(&self, address: SocketAddr, unix_path: Option<&str>) -> io::Result<SimStream> {
        let mut kernel = self.call();
        if let Some(error) = kernel.failing_dials.get(&address).copied() {
            kernel.failed_dials.push(address);
            return Err(error.into());
        }
        let id = kernel.open(address, Some(self.process));
        let socket = &mut kernel.sockets[id.0];
        socket.dialed = true;
        if let Some(path) = unix_path {
            socket.unix_path = Some(path.to_owned());
            socket.phase = Phase::Established;
        }
        drop(kernel);
        Ok(self.stream(id))
    }

    fn register(&self, stream: &mut SimStream, token: Token, interest: Interest) -> io::Result<()> {
        let mut kernel = self.call();
        if let Some(error) = kernel.failing_registration.take() {
            return Err(error.into());
        }
        if kernel.sockets[stream.id.0].watch.is_some() {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let socket = &mut kernel.sockets[stream.id.0];
        socket.watch = Some(Watch { token, interest });
        // Epoll looks at once (`ep_insert`): what happened before is not lost.
        if socket.event().is_some() {
            kernel.woken[self.process.0].push(Source::Connection(stream.id));
        }
        Ok(())
    }

    fn deregister(&self, stream: &mut SimStream) -> io::Result<()> {
        match self.call().unwatch(stream.id) {
            Some(_) => Ok(()),
            None => Err(ErrorKind::NotFound.into()),
        }
    }

    fn listen(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<SimListener, ServerBindError> {
        if let Some(interface) = interface {
            return Err(ServerBindError::BindToDevice {
                address,
                interface: interface.to_owned(),
                error: ErrorKind::NotFound.into(),
            });
        }
        let mut kernel = self.call();
        let id = ListenerId(kernel.opened_listeners);
        kernel.opened_listeners += 1;
        let listening = Listening::new(address, kernel.backlog, self.process);
        kernel.listeners.insert(id, listening);
        drop(kernel);
        Ok(SimListener {
            network: self.clone(),
            id,
            address,
        })
    }

    fn set_listener_nodelay(&self, _listener: &SimListener) -> io::Result<()> {
        Ok(())
    }

    fn register_listener(&self, listener: &mut SimListener, token: Token) -> io::Result<()> {
        let mut kernel = self.call();
        if let Some(error) = kernel.failing_registration.take() {
            return Err(error.into());
        }
        let its = kernel.listener(listener.id);
        if its.watches.contains_key(&self.process) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        its.watches.insert(self.process, token);
        // As for a connection: the clients that came before are not lost.
        if its.event(self.process).is_some() {
            kernel.woken[self.process.0].push(Source::Listener(listener.id));
        }
        Ok(())
    }

    fn deregister_listener(&self, listener: &mut SimListener) -> io::Result<()> {
        match self.call().unwatch_listener(listener.id, self.process) {
            Some(_) => Ok(()),
            None => Err(ErrorKind::NotFound.into()),
        }
    }

    /// Linux gives a connection that its client reset in the meantime like any other: the
    /// proxy learns it from its first call.
    fn accept(&self, listener: &SimListener) -> io::Result<(SimStream, SocketAddr)> {
        let mut kernel = self.call();
        let Some(id) = kernel.listener(listener.id).queue.pop_front() else {
            return Err(ErrorKind::WouldBlock.into());
        };
        let socket = &mut kernel.sockets[id.0];
        socket.queued = false;
        socket.process = Some(self.process);
        let peer = socket.peer;
        kernel.check_invariants();
        drop(kernel);
        Ok((self.stream(id), peer))
    }
}

/// A socket of a [`SimNetwork`] that takes connections, as the proxy holds it. Dropping
/// it closes it, as `close(2)` does: the clients that it did not accept are reset, unless
/// another process has the socket too ([`SimNetwork::share`]).
pub struct SimListener {
    network: SimNetwork,
    id: ListenerId,
    address: SocketAddr,
}

impl fmt::Debug for SimListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "listener {} at {}", self.id.0, self.address)
    }
}

impl Drop for SimListener {
    fn drop(&mut self) {
        // As for a `SimStream`.
        let Ok(mut kernel) = self.network.kernel.try_borrow_mut() else {
            return;
        };
        kernel.close_listener(self.id, self.network.process);
        kernel.check_invariants();
    }
}

/// One connection of a [`SimNetwork`], as the proxy holds it. Dropping it closes
/// it, as `close(2)` does.
pub struct SimStream {
    network: SimNetwork,
    id: ConnectionId,
    /// See [`Transport::was_reset`]. The kernel says it once, to the first call
    /// that follows.
    reset: bool,
}

impl SimStream {
    /// The connection, for the calls of the harness.
    pub fn id(&self) -> ConnectionId {
        self.id
    }

    /// The socket, when the proxy makes a call on it.
    fn call(&self) -> RefMut<'_, Socket> {
        RefMut::map(self.network.call(), |kernel| &mut kernel.sockets[self.id.0])
    }

    /// What a call on the socket gave, once a reset is remembered.
    fn heard(&mut self, outcome: io::Result<usize>) -> io::Result<usize> {
        if let Err(error) = &outcome {
            self.reset |= matches!(
                error.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            );
        }
        outcome
    }
}

impl fmt::Debug for SimStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let view = self.network.connection(self.id);
        let side = if view.dialed { "to" } else { "from" };
        write!(f, "connection {} {side} {}", self.id.0, view.peer)
    }
}

impl Drop for SimStream {
    fn drop(&mut self) {
        // A failed assertion may unwind through a call that holds the kernel.
        let Ok(mut kernel) = self.network.kernel.try_borrow_mut() else {
            return;
        };
        kernel.close(self.id);
        kernel.check_invariants();
    }
}

impl Read for SimStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let outcome = self.call().read(buf, true);
        self.heard(outcome)
    }
}

impl Write for SimStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_vectored(&[IoSlice::new(buf)])
    }

    fn write_vectored(&mut self, bufs: &[IoSlice]) -> io::Result<usize> {
        let outcome = self.call().write(bufs);
        self.heard(outcome)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsRef<SimStream> for SimStream {
    fn as_ref(&self) -> &SimStream {
        self
    }
}

impl AsMut<SimStream> for SimStream {
    fn as_mut(&mut self) -> &mut SimStream {
        self
    }
}

/// It writes no log line, so it carries no name.
impl HttpStream for SimStream {
    type Named = SimStream;

    fn named(self, _: Ulid, _: Option<SocketAddr>) -> SimStream {
        self
    }
}

impl Transport for SimStream {
    fn socket_read(&mut self, buf: &mut [u8]) -> (usize, SocketResult) {
        let (size, result) = transport::read_stream(self, buf);
        let socket = &mut self.network.kernel.borrow_mut().sockets[self.id.0];
        match result == SocketResult::WouldBlock && socket.hears_the_end() {
            true => (size, SocketResult::Closed),
            false => (size, result),
        }
    }

    fn socket_write(&mut self, buf: &[u8]) -> (usize, SocketResult) {
        transport::write_stream(self, buf)
    }

    fn socket_write_vectored(&mut self, bufs: &[IoSlice]) -> (usize, SocketResult) {
        transport::write_stream_vectored(self, bufs)
    }

    // The proxy counts these itself: `meanwhile` does not run for them.
    fn bytes_sent(&self) -> Option<usize> {
        Some(self.network.kernel.borrow().sockets[self.id.0].written)
    }

    fn was_reset(&self) -> bool {
        self.reset
    }

    /// Plain TCP, or TLS once the peer [said its end](SimNetwork::say_the_end) as a TLS
    /// client does.
    fn protocol(&self) -> TransportProtocol {
        match self.network.kernel.borrow().sockets[self.id.0].farewell {
            Farewell::Unsaid => TransportProtocol::Tcp,
            Farewell::Unread | Farewell::Read => TransportProtocol::Tls1_3,
        }
    }

    // The two addresses go into log lines, which are not all written: `meanwhile`
    // does not run for them, or a seed would depend on the log level.
    fn peer_addr(&self) -> Option<SocketAddr> {
        let socket = &self.network.kernel.borrow().sockets[self.id.0];
        (socket.phase == Phase::Established && socket.unix_path.is_none()).then_some(socket.peer)
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        let socket = &self.network.kernel.borrow().sockets[self.id.0];
        socket.unix_path.is_none().then_some(socket.local)
    }

    fn raw_read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read(buf)
    }

    fn raw_write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write(buf)
    }

    fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.call().read(buf, false)
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        let mut kernel = self.network.call();
        let answer = kernel.sockets[self.id.0].shutdown(how);
        kernel.wake(self.id, Wake::State);
        answer
    }

    fn connect_outcome(&self) -> io::Result<bool> {
        let mut socket = self.call();
        match socket.error.take() {
            Some(error) => Err(error.into()),
            None => Ok(socket.phase == Phase::Established),
        }
    }

    fn set_nodelay(&self, _nodelay: bool) -> io::Result<()> {
        Ok(())
    }
}

/// What the kernel holds: the sockets, and the epoll of each process, which watch them.
struct Kernel {
    sockets: Vec<Socket>,
    /// The listeners that are open, and how many were since the start.
    listeners: BTreeMap<ListenerId, Listening>,
    opened_listeners: usize,
    backlog: usize,
    /// The ready list of the epoll of each process: who woke since its last `epoll_wait`,
    /// in order.
    woken: Vec<Vec<Source>>,
    send_buffer: usize,
    receive_buffer: usize,
    failing_dials: BTreeMap<SocketAddr, ErrorKind>,
    failed_dials: Vec<SocketAddr>,
    failing_registration: Option<ErrorKind>,
    udp: Udp,
}

/// What epoll watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Connection(ConnectionId),
    Listener(ListenerId),
    Udp(UdpId),
}

/// A socket that takes connections (`LISTEN`).
struct Listening {
    address: SocketAddr,
    /// The processes that have it. It is closed with the last one.
    holders: BTreeSet<ProcessId>,
    /// What the epoll of each process watches it under. Nobody watches it for anything but
    /// clients to accept. An epoll goes on when its process closes the socket and another
    /// one still has it.
    watches: BTreeMap<ProcessId, Token>,
    /// The established connections that wait for `accept(2)`, the oldest first.
    queue: VecDeque<ConnectionId>,
    backlog: usize,
}

/// One end of a connection, the proxy's. The names in capitals are those of the
/// flags that Linux keeps for the same thing.
struct Socket {
    dialed: bool,
    peer: SocketAddr,
    local: SocketAddr,
    unix_path: Option<String>,
    phase: Phase,
    queued: bool,
    held: bool,
    /// The one that holds it, or held it. `None` as long as no process accepted it.
    process: Option<ProcessId>,
    /// What the epoll of this process watches it under.
    watch: Option<Watch>,

    /// What the proxy read, and what it wrote.
    read: usize,
    written: usize,

    /// What arrived, and the proxy did not read.
    arrived: VecDeque<u8>,
    receive_buffer: usize,
    /// The peer ended its stream, behind `arrived` (`SOCK_DONE`).
    peer_ended: bool,
    /// No byte arrives any more (`RCV_SHUTDOWN`).
    receive_ended: bool,
    /// What the peer said of its end, behind `arrived` too.
    farewell: Farewell,

    /// What the proxy wrote, and the peer did not receive.
    sending: VecDeque<u8>,
    send_buffer: usize,
    /// The proxy ended its stream, behind `sending` (`SEND_SHUTDOWN`).
    send_ended: bool,
    /// The proxy was told that there was no room, and waits (`SOCK_NOSPACE`).
    no_room: bool,
    /// The last write of the proxy did not fit.
    cut_short: bool,
    /// Room came back after the proxy was told that there was none, and neither an
    /// event nor a write told it yet: for the proxy, there is still none.
    room_unheard: bool,
    /// The proxy closed the socket while it knew of no room (`no_room` or
    /// `room_unheard`). What the peer receives afterwards makes room that nobody
    /// will use, so it stays.
    left_without_room: bool,

    /// What went wrong, until a call reports it (`SO_ERROR`).
    error: Option<ErrorKind>,
    ending: Option<Ending>,
}

/// Whether the peer said inside its stream that it ends, and the proxy read it. The kernel
/// knows nothing of it: for it, these are bytes like others.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Farewell {
    Unsaid,
    Unread,
    Read,
}

/// What epoll was asked to report for a socket.
#[derive(Clone, Copy)]
struct Watch {
    token: Token,
    interest: Interest,
}

/// Why a socket wakes. Epoll drops a wake-up that is about something that it was
/// not asked to report.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wake {
    Readable,
    Writable,
    /// An error or a change of state, which epoll always reports.
    State,
}

impl Wake {
    /// Whether it matters to somebody who asked for `interest`.
    fn is_asked(self, interest: Interest) -> bool {
        match self {
            Wake::Readable => interest.is_readable(),
            Wake::Writable => interest.is_writable(),
            Wake::State => true,
        }
    }
}

/// The mask that `poll` gives for a socket (`tcp_poll`), less what names the same
/// thing twice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Mask {
    readable: bool,
    writable: bool,
    error: bool,
    /// `EPOLLRDHUP`: no byte will arrive any more.
    read_hup: bool,
    /// `EPOLLHUP`: neither side can send any more.
    hup: bool,
}

impl Mask {
    fn is_empty(self) -> bool {
        self == Mask::default()
    }

    /// What epoll reports of it to someone who asked for `interest`.
    fn asked(self, interest: Interest) -> Mask {
        Mask {
            readable: self.readable && interest.is_readable(),
            read_hup: self.read_hup && interest.is_readable(),
            writable: self.writable && interest.is_writable(),
            ..self
        }
    }
}

/// The reading that mio makes of an `epoll_event`, and then Sōzu of mio's.
impl From<Mask> for Ready {
    fn from(mask: Mask) -> Ready {
        let error_alone = Mask {
            error: true,
            ..Mask::default()
        };
        let read_closed = mask.hup || (mask.readable && mask.read_hup);
        let write_closed = mask.hup || (mask.writable && mask.error) || mask == error_alone;
        [
            (mask.readable, Ready::READABLE),
            (mask.writable, Ready::WRITABLE),
            (mask.error, Ready::ERROR),
            (read_closed || write_closed, Ready::HUP),
            (write_closed, Ready::WRITE_CLOSED),
        ]
        .into_iter()
        .filter(|(told, _)| *told)
        .fold(Ready::EMPTY, |ready, (_, flag)| ready | flag)
    }
}

impl Kernel {
    /// A connection between `peer` and a process, before anything happened on it.
    fn open(&mut self, peer: SocketAddr, process: Option<ProcessId>) -> ConnectionId {
        let id = ConnectionId(self.sockets.len());
        let socket = Socket::new(peer, process, self.send_buffer, self.receive_buffer);
        self.sockets.push(socket);
        self.check_invariants();
        id
    }

    /// The connection of a client at `peer`, which connected to `local`. `process` is the
    /// one that accepted it.
    fn open_client(
        &mut self,
        peer: SocketAddr,
        local: SocketAddr,
        process: Option<ProcessId>,
    ) -> ConnectionId {
        let id = self.open(peer, process);
        let socket = &mut self.sockets[id.0];
        (socket.local, socket.phase) = (local, Phase::Established);
        id
    }

    /// A listener that is open.
    fn listener(&mut self, id: ListenerId) -> &mut Listening {
        let its = self.listeners.get_mut(&id);
        its.expect("a listener stays until its socket is closed")
    }

    /// Every epoll that watches a listener hears that a client connected
    /// (`tcp_child_process`).
    fn wake_listener(&mut self, id: ListenerId) {
        let watching: Vec<ProcessId> = self.listener(id).watches.keys().copied().collect();
        for process in watching {
            self.tell(process, Source::Listener(id));
        }
        self.check_invariants();
    }

    /// [`Self::unwatch`] for a listener. Its queue stays.
    fn unwatch_listener(&mut self, id: ListenerId, process: ProcessId) -> Option<Token> {
        self.forget(process, Source::Listener(id));
        self.listener(id).watches.remove(&process)
    }

    /// A process closes a listener. After [`SimNetwork::exit`] it has none.
    fn close_listener(&mut self, id: ListenerId, process: ProcessId) {
        let Some(listening) = self.listeners.get_mut(&id) else {
            return;
        };
        if !listening.holders.remove(&process) || !listening.holders.is_empty() {
            return;
        }
        for process in (0..self.woken.len()).map(ProcessId) {
            self.unwatch_listener(id, process);
        }
        let closed = self.listeners.remove(&id);
        for id in closed.into_iter().flat_map(|listening| listening.queue) {
            self.sockets[id.0].leave_the_queue();
        }
    }

    /// Add `source` to the ready list of a process (`ep_poll_callback`).
    fn tell(&mut self, process: ProcessId, source: Source) {
        let woken = &mut self.woken[process.0];
        if !woken.contains(&source) {
            woken.push(source);
        }
    }

    /// Take `source` out of the ready list of a process (`ep_remove`).
    fn forget(&mut self, process: ProcessId, source: Source) {
        self.woken[process.0].retain(|woken| *woken != source);
    }

    /// The proxy closes a connection.
    fn close(&mut self, id: ConnectionId) {
        self.unwatch(id);
        self.sockets[id.0].close();
    }

    /// Epoll hears that the socket changed.
    fn wake(&mut self, id: ConnectionId, wake: Wake) {
        self.check_invariants();
        let socket = &self.sockets[id.0];
        let (Some(process), Some(Watch { interest, .. })) = (socket.process, socket.watch) else {
            return;
        };
        if wake.is_asked(interest) {
            self.tell(process, Source::Connection(id));
        }
    }

    /// Room came back (`sk_stream_write_space`). It is news only for someone who
    /// was told that there was none.
    fn wake_for_room(&mut self, id: ConnectionId) {
        let socket = &mut self.sockets[id.0];
        if socket.no_room && socket.phase != Phase::Closed && socket.is_writable() {
            socket.no_room = false;
            socket.room_unheard = true;
            self.wake(id, Wake::Writable);
        }
    }

    /// Epoll forgets the socket, and what it had to say about it.
    fn unwatch(&mut self, id: ConnectionId) -> Option<Watch> {
        if let Some(process) = self.sockets[id.0].process {
            self.forget(process, Source::Connection(id));
        }
        self.sockets[id.0].watch.take()
    }

    /// A socket whose connect is in progress.
    fn connecting(&mut self, id: ConnectionId) -> &mut Socket {
        let socket = &mut self.sockets[id.0];
        assert_eq!(socket.phase, Phase::Connecting, "{id:?} has its answer");
        socket
    }

    /// A socket whose peer can act.
    fn connected(&mut self, id: ConnectionId) -> &mut Socket {
        let socket = &mut self.sockets[id.0];
        assert_ne!(socket.phase, Phase::Connecting, "{id:?} has no peer yet");
        socket
    }

    /// Every token of a process names one socket. A proxy may share one between a
    /// connection and the next while it replaces the first by the second, as long as it
    /// takes no event before it is done.
    fn check_tokens(&self, process: ProcessId) {
        let mut names = BTreeMap::new();
        let its_own = |socket: &&Socket| socket.process == Some(process);
        for socket in self.sockets.iter().filter(its_own) {
            let Some(Watch { token, .. }) = socket.watch else {
                continue;
            };
            if let Some(other) = names.insert(token, socket.peer) {
                panic!(
                    "{token:?} names the connection with {other} and the one with {}",
                    socket.peer
                );
            }
        }
        for its in self.listeners.values() {
            let address = its.address;
            if let Some(token) = its.watches.get(&process).copied()
                && let Some(other) = names.insert(token, address)
            {
                panic!("{token:?} names the listener at {address} and the socket of {other}");
            }
        }
        for (address, token) in self.udp.watched_by(process) {
            if let Some(other) = names.insert(token, address) {
                panic!("{token:?} names the UDP socket at {address} and the socket of {other}");
            }
        }
    }

    fn check_invariants(&self) {
        for (process, woken) in self.woken.iter().enumerate() {
            let process = ProcessId(process);
            for source in woken {
                let watched = match source {
                    Source::Connection(id) => {
                        let socket = &self.sockets[id.0];
                        socket.is_held_by(process) && socket.watch.is_some()
                    }
                    Source::Listener(id) => {
                        let its = self.listeners.get(id);
                        its.is_some_and(|its| its.watches.contains_key(&process))
                    }
                    Source::Udp(id) => {
                        let its = self.udp.sockets.get(id);
                        its.is_some_and(|its| its.watches.contains_key(&process))
                    }
                };
                debug_assert!(watched, "epoll reports {source:?}, which nobody watches");
            }
        }
        debug_assert!(
            self.listeners.values().all(|its| !its.holders.is_empty()),
            "a listener is open, and no process has it"
        );
        let queued = self.listeners.values().flat_map(|its| &its.queue);
        debug_assert_eq!(
            queued.filter(|id| self.sockets[id.0].queued).count(),
            self.sockets.iter().filter(|socket| socket.queued).count(),
            "a connection that waits is in the queue of one listener"
        );
        self.sockets.iter().for_each(Socket::check_invariants);
        self.udp.check_invariants();
    }
}

impl Listening {
    /// The one that `process` just opened.
    fn new(address: SocketAddr, backlog: usize, process: ProcessId) -> Self {
        Listening {
            address,
            holders: BTreeSet::from([process]),
            watches: BTreeMap::new(),
            queue: VecDeque::new(),
            backlog,
        }
    }

    /// [`Socket::event`], for a listener: `inet_csk_listen_poll` knows one thing.
    fn event(&self, process: ProcessId) -> Option<(Token, Ready)> {
        let token = self.watches.get(&process);
        let token = *token.expect("epoll only looks at what it watches");
        (!self.queue.is_empty()).then_some((token, Ready::READABLE))
    }

    /// `sk_acceptq_is_full`: the queue holds one more than what was asked for.
    fn is_full(&self) -> bool {
        self.queue.len() > self.backlog
    }

    fn view(&self, process: ProcessId) -> ListenerView {
        ListenerView {
            address: self.address,
            token: self.watches.get(&process).copied(),
            queue: self.queue.iter().copied().collect(),
            is_full: self.is_full(),
        }
    }
}

impl Socket {
    /// The socket of a connection with `peer`, before anything happened on it.
    fn new(
        peer: SocketAddr,
        process: Option<ProcessId>,
        send_buffer: usize,
        receive_buffer: usize,
    ) -> Self {
        Socket {
            dialed: false,
            peer,
            local: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            unix_path: None,
            phase: Phase::Connecting,
            queued: false,
            held: true,
            process,
            watch: None,
            read: 0,
            written: 0,
            arrived: VecDeque::new(),
            receive_buffer,
            peer_ended: false,
            receive_ended: false,
            farewell: Farewell::Unsaid,
            sending: VecDeque::new(),
            send_buffer,
            send_ended: false,
            no_room: false,
            cut_short: false,
            room_unheard: false,
            left_without_room: false,
            error: None,
            ending: None,
        }
    }

    fn is_held_by(&self, process: ProcessId) -> bool {
        self.held && self.process == Some(process)
    }

    /// What epoll has to say about a watched socket. Nothing, when what woke it is
    /// gone.
    fn event(&mut self) -> Option<(Token, Ready)> {
        let Watch { token, interest } = self.watch.expect("epoll only looks at what it watches");
        let mask = self.poll().asked(interest);
        // A socket reported writable is how the proxy hears that room came back.
        self.room_unheard &= !mask.writable;
        (!mask.is_empty()).then(|| (token, mask.into()))
    }

    /// `tcp_poll`. Asking has an effect: someone who sees that there is no room
    /// waits for it from then on.
    fn poll(&mut self) -> Mask {
        let mut mask = Mask {
            readable: self.receive_ended,
            read_hup: self.receive_ended,
            writable: false,
            hup: self.phase == Phase::Closed || (self.receive_ended && self.send_ended),
            error: self.error.is_some(),
        };
        if self.phase != Phase::Connecting {
            mask.readable |= !self.arrived.is_empty() || self.farewell == Farewell::Unread;
            mask.writable = self.send_ended || self.is_writable();
            if !mask.writable {
                self.no_room = true;
                self.room_unheard = false;
            }
        }
        mask
    }

    /// `__sk_stream_is_writeable`: a socket is not writable again as soon as one
    /// byte fits, but when the room is at least half of what still waits.
    fn is_writable(&self) -> bool {
        let room = self.send_buffer.saturating_sub(self.sending.len());
        room > 0 && room >= self.sending.len() / 2
    }

    /// `tcp_recvmsg`: bytes come first, and only then how the stream ended.
    fn read(&mut self, buf: &mut [u8], take: bool) -> io::Result<usize> {
        if !self.arrived.is_empty() {
            let size = buf.len().min(self.arrived.len());
            for (to, from) in buf.iter_mut().zip(&self.arrived) {
                *to = *from;
            }
            if take {
                self.arrived.drain(..size);
                self.read += size;
            }
            return Ok(size);
        }
        if self.peer_ended {
            return Ok(0);
        }
        if let Some(error) = self.error.take() {
            return Err(error.into());
        }
        match (self.receive_ended, self.phase) {
            (true, _) => Ok(0),
            (false, Phase::Closed) => Err(ErrorKind::NotConnected.into()),
            (false, _) => Err(ErrorKind::WouldBlock.into()),
        }
    }

    /// Whether a read that found nothing more stops at the end that the peer said.
    fn hears_the_end(&mut self) -> bool {
        let said = self.arrived.is_empty() && self.farewell != Farewell::Unsaid;
        if said {
            self.farewell = Farewell::Read;
        }
        said
    }

    /// `tcp_sendmsg`.
    fn write(&mut self, bufs: &[IoSlice]) -> io::Result<usize> {
        if let Some(error) = self.error.take() {
            return Err(error.into());
        }
        if self.phase == Phase::Connecting {
            return Err(ErrorKind::WouldBlock.into());
        }
        if self.phase == Phase::Closed || self.send_ended {
            return Err(ErrorKind::BrokenPipe.into());
        }
        let asked: usize = bufs.iter().map(|buf| buf.len()).sum();
        let size = asked.min(self.send_buffer.saturating_sub(self.sending.len()));
        // Whatever room came back, a proxy that writes something now knows how much
        // there is. An empty write answers 0 whatever the room, and tells it nothing.
        self.room_unheard &= asked == 0;
        self.no_room |= size < asked;
        self.cut_short = size < asked || (self.cut_short && asked == 0);
        if size == 0 && asked > 0 {
            return Err(ErrorKind::WouldBlock.into());
        }
        let bytes = bufs.iter().flat_map(|buf| buf.iter());
        self.sending.extend(bytes.take(size));
        self.written += size;
        Ok(size)
    }

    /// `inet_shutdown`.
    fn shutdown(&mut self, how: Shutdown) -> io::Result<()> {
        if self.phase == Phase::Connecting {
            // The connect is given up (`tcp_disconnect`).
            self.phase = Phase::Closed;
            self.error = Some(ErrorKind::ConnectionReset);
            return Ok(());
        }
        self.receive_ended |= how != Shutdown::Write;
        self.send_ended |= how != Shutdown::Read;
        match self.phase {
            Phase::Closed => Err(ErrorKind::NotConnected.into()),
            _ => Ok(()),
        }
    }

    /// `close(2)`.
    fn close(&mut self) {
        self.held = false;
        self.left_without_room = self.no_room || self.room_unheard;
        match self.phase {
            Phase::Closed => {}
            Phase::Connecting => self.phase = Phase::Closed,
            // Bytes that nobody will read: a reset tells the peer. What waits to be
            // sent is lost with it.
            Phase::Established if !self.arrived.is_empty() => self.abort(),
            Phase::Established => (self.receive_ended, self.send_ended) = (true, true),
        }
        self.arrived.clear();
    }

    /// The listener is closed, and nobody accepted the connection
    /// (`inet_csk_listen_stop`): its client is reset, whatever it sent.
    fn leave_the_queue(&mut self) {
        debug_assert!(self.queued && self.held, "it waited for the proxy");
        if self.phase != Phase::Closed {
            self.abort();
        }
        (self.queued, self.held) = (false, false);
        self.arrived.clear();
    }

    /// The connection ends with an error, and nothing can be sent any more
    /// (`tcp_done_with_error`). What arrived can still be read.
    fn fail(&mut self, error: ErrorKind) {
        self.phase = Phase::Closed;
        self.error = Some(error);
        (self.receive_ended, self.send_ended) = (true, true);
        self.sending.clear();
    }

    /// The proxy's side resets the connection. A peer that received the end of the
    /// stream before knows no other ending.
    fn abort(&mut self) {
        self.fail(ErrorKind::ConnectionReset);
        self.ending.get_or_insert(Ending::Reset);
    }

    /// Both streams ended, and each side knows: the connection is over.
    fn close_when_done(&mut self) {
        if self.peer_ended && self.ending == Some(Ending::Fin) {
            self.phase = Phase::Closed;
        }
    }

    fn view(&self) -> ConnectionView {
        ConnectionView {
            dialed: self.dialed,
            peer: self.peer,
            unix_path: self.unix_path.clone(),
            phase: self.phase,
            queued: self.queued,
            held: self.held,
            token: self.watch.map(|watch| watch.token),
            read: self.read,
            written: self.written,
            unread: self.arrived.len(),
            unsent: self.sending.len(),
            waits_for_room: self.no_room,
            cut_short: self.cut_short,
            left_without_room: self.left_without_room,
            writable: self.is_writable(),
            send_ended: self.send_ended,
            peer_ended: self.peer_ended,
            error: self.error,
            ending: self.ending,
        }
    }

    fn check_invariants(&self) {
        debug_assert!(
            self.arrived.len() <= self.receive_buffer,
            "more arrived than the receive buffer holds"
        );
        debug_assert!(
            self.held || (self.watch.is_none() && self.arrived.is_empty()),
            "a closed socket has nothing to report and nothing to read"
        );
        debug_assert!(
            !self.queued || (self.held && self.watch.is_none() && self.read + self.written == 0),
            "the proxy has no hold on a connection that it did not accept"
        );
        debug_assert!(
            self.phase != Phase::Connecting
                || (self.arrived.is_empty()
                    && self.sending.is_empty()
                    && self.error.is_none()
                    && !self.receive_ended
                    && !self.send_ended),
            "nothing travels before the peer answered"
        );
        debug_assert!(
            self.phase != Phase::Closed || self.sending.is_empty(),
            "bytes wait on a connection that is over"
        );
        debug_assert!(
            self.error.is_none() || self.phase == Phase::Closed,
            "every error ends the connection"
        );
        debug_assert!(
            !(self.no_room && self.room_unheard),
            "room is missing or came back unheard, never both"
        );
        debug_assert!(
            self.held || !self.room_unheard || self.left_without_room,
            "a socket closed while room it did not know of had come back was left without room"
        );
        debug_assert!(
            !self.left_without_room || !self.held,
            "only a socket that the proxy closed was left"
        );
    }
}

/// What a real socket cannot show: `crates/testing/sim/src/linux.rs` compares the rest.
#[cfg(test)]
mod tests {
    use sozu_proto::udp::{UdpNetwork, UdpProbeNetwork};

    use super::*;

    const BOTH: Interest = Interest::READABLE.add(Interest::WRITABLE);

    fn address(host: u8) -> SocketAddr {
        ([192, 0, 2, host], 1000).into()
    }

    /// Linux counts its own structures against the buffer, so the test on real
    /// sockets only sees that room comes back, and not when.
    #[test]
    fn room_is_announced_once_a_third_is_free() {
        let network = SimNetwork::new(90, 90);
        let (peer, mut stream) = network.accept(address(1), address(2));
        network
            .register(&mut stream, Token(0), BOTH)
            .expect("a registration");
        let _connected = network.epoll_wait();

        assert_eq!(stream.raw_write(&[1; 90]).expect("a write"), 90);
        network.receive(peer, usize::MAX);
        assert!(network.epoll_wait().is_empty(), "nobody asked for room");

        assert!(!network.connection(peer).waits_for_room);
        assert_eq!(stream.raw_write(&[1; 100]).expect("a short write"), 90);
        assert!(network.connection(peer).waits_for_room);
        network.receive(peer, 29);
        assert!(network.epoll_wait().is_empty(), "less than a third is free");
        network.receive(peer, 1);
        assert_eq!(network.epoll_wait(), [(Token(0), Ready::WRITABLE)]);
        assert!(!network.connection(peer).waits_for_room);
        network.receive(peer, 60);
        assert!(network.epoll_wait().is_empty(), "it is announced once");
    }

    /// A socket with little room left says so to whoever asks, also when nothing more is to
    /// be written. Only a write that did not fit has a rest.
    #[test]
    fn a_full_socket_says_whether_its_last_write_was_cut() {
        let network = SimNetwork::new(90, 90);
        let (peer, mut stream) = network.accept(address(1), address(2));
        network
            .register(&mut stream, Token(0), BOTH)
            .expect("a registration");
        let _connected = network.epoll_wait();
        let state = || {
            let view = network.connection(peer);
            (view.waits_for_room, view.cut_short)
        };

        assert_eq!(stream.raw_write(&[1; 80]).expect("a write"), 80);
        assert_eq!(state(), (false, false));
        network.send(peer, b"more");
        assert_eq!(network.epoll_wait(), [(Token(0), Ready::READABLE)]);
        assert_eq!(
            state(),
            (true, false),
            "it was polled, and it is nearly full"
        );

        assert_eq!(stream.raw_write(&[1; 20]).expect("a short write"), 10);
        assert_eq!(state(), (true, true));
        network.receive(peer, usize::MAX);
        let both = Ready::READABLE | Ready::WRITABLE;
        assert_eq!(network.epoll_wait(), [(Token(0), both)]);
        assert_eq!(state(), (false, true), "the rest is still to write");
        assert_eq!(stream.raw_write(&[1; 10]).expect("a write"), 10);
        assert_eq!(state(), (false, false));
    }

    /// Room that comes back between a short write and the close is room that the
    /// proxy never heard of: it left words behind for want of room, whatever the
    /// peer received in between. One that heard of it, by an event or by writing
    /// again, did not. `http_session_sim` excuses the lost GOAWAY of the first
    /// (sozu-proxy/sozu#2230).
    ///
    /// To SEE THIS RED: in `Kernel::wake_for_room`, leave `room_unheard` alone.
    #[test]
    fn a_proxy_that_closes_before_it_hears_of_room_leaves_without_it() {
        for (hears, by_writing) in [(false, false), (true, false), (true, true)] {
            let network = SimNetwork::new(90, 90);
            let (peer, mut stream) = network.accept(address(1), address(2));
            network
                .register(&mut stream, Token(0), BOTH)
                .expect("a registration");
            let _connected = network.epoll_wait();

            assert_eq!(stream.raw_write(&[1; 100]).expect("a short write"), 90);
            network.receive(peer, usize::MAX);
            let view = network.connection(peer);
            assert!(!view.waits_for_room, "the room came back");
            assert!(!view.left_without_room, "nobody left yet");
            match (hears, by_writing) {
                (false, _) => {}
                (true, false) => {
                    assert_eq!(network.epoll_wait(), [(Token(0), Ready::WRITABLE)]);
                }
                (true, true) => {
                    assert_eq!(stream.raw_write(&[1; 10]).expect("a write"), 10);
                }
            }
            drop(stream);

            let view = network.connection(peer);
            assert!(!view.held && !view.waits_for_room);
            assert_eq!(
                view.left_without_room, !hears,
                "hears {hears}, by writing {by_writing}"
            );
            // What the peer receives after the close changes nothing.
            network.receive(peer, usize::MAX);
            assert_eq!(network.connection(peer).left_without_room, !hears);
        }
    }

    #[test]
    fn a_harness_chooses_how_a_dial_goes_and_sees_every_connection() {
        let network = SimNetwork::new(64, 64);
        network.fail_dials(address(1), Some(ErrorKind::HostUnreachable));
        let failed = network.dial(address(1), None).map(|_| ());
        assert_eq!(
            failed.map_err(|error| error.kind()),
            Err(ErrorKind::HostUnreachable)
        );
        assert_eq!(network.take_failed_dials(), [address(1)]);
        network.fail_dials(address(1), None);

        let mut dialed = network.dial(address(1), None).expect("a connect");
        let unix = network
            .dial(address(2), Some("/backend"))
            .expect("one more");
        network.fail_next_registration(ErrorKind::OutOfMemory);
        let failed = network.register(&mut dialed, Token(4), BOTH);
        assert_eq!(
            failed.map_err(|error| error.kind()),
            Err(ErrorKind::OutOfMemory)
        );
        network
            .register(&mut dialed, Token(4), BOTH)
            .expect("only the next registration fails");
        drop(unix);

        let seen = |id: ConnectionId| {
            let view = network.connection(id);
            (view.peer, view.phase, view.token, view.held)
        };
        let ids: Vec<ConnectionId> = network.connections().iter().map(|(id, _)| *id).collect();
        assert_eq!(ids.len(), 2, "a connect that failed at once opened nothing");
        assert_eq!(ids[0], dialed.id());
        assert_eq!(
            [seen(ids[0]), seen(ids[1])],
            [
                (address(1), Phase::Connecting, Some(Token(4)), true),
                (address(2), Phase::Established, None, false),
            ]
        );

        network.refuse(ids[0], ErrorKind::ConnectionRefused);
        let error = Some(ErrorKind::ConnectionRefused);
        assert_eq!(network.connection(ids[0]).error, error);
        let told = dialed.connect_outcome().map_err(|error| error.kind());
        assert_eq!(told.err(), error);
        assert_eq!(network.connection(ids[0]).error, None);
    }

    #[test]
    fn a_harness_sees_who_waits_at_each_listener() {
        let network = SimNetwork::new(64, 64);
        let (front, client) = (address(1), address(2));
        let refused = Err(ErrorKind::ConnectionRefused);
        assert_eq!(network.connect(client, front), refused);
        let error = network.listen(front, Some("eth0")).map(|_| ());
        assert!(matches!(error, Err(ServerBindError::BindToDevice { .. })));

        let mut listener = network.listen(front, None).expect("a listener");
        let waiting = network.connect(client, front).expect("a client");
        network.fail_next_registration(ErrorKind::OutOfMemory);
        let failed = network.register_listener(&mut listener, Token(1));
        let failed = failed.map_err(|error| error.kind());
        assert_eq!(failed, Err(ErrorKind::OutOfMemory));
        network
            .register_listener(&mut listener, Token(1))
            .expect("only the next registration fails");
        let view = ListenerView {
            address: front,
            token: Some(Token(1)),
            queue: vec![waiting],
            is_full: false,
        };
        assert_eq!(network.listeners(), [view]);
        assert!(network.connection(waiting).queued);
        assert_eq!(network.epoll_wait(), [(Token(1), Ready::READABLE)]);

        let (stream, peer) = Network::accept(&network, &listener).expect("a client waits");
        assert_eq!((stream.id(), peer), (waiting, client));
        assert_eq!(stream.local_addr(), Some(front));
        assert!(!network.connection(waiting).queued);
        drop(listener);
        assert!(network.listeners().is_empty());
        assert_eq!(network.connect(client, front), refused);
        let phase = network.connection(waiting).phase;
        assert_eq!(phase, Phase::Established, "its connections outlive it");
    }

    /// Each has its own epoll, where a token names what is its own.
    #[test]
    fn two_processes_share_a_kernel_and_nothing_else() {
        let first = SimNetwork::new(64, 64);
        let second = first.another_process();
        let (front, client) = (address(1), address(2));
        let networks = [&first, &second];
        let mut streams = networks.map(|network| {
            let (id, mut stream) = network.accept(client, front);
            network
                .register(&mut stream, Token(1), Interest::READABLE)
                .expect("a registration");
            (id, stream)
        });
        for (nth, network) in networks.into_iter().enumerate() {
            let other = networks[1 - nth];
            let (id, _) = streams[nth];
            assert!(network.holds(id) && !other.holds(id));
            other.send(id, b"hello");
            assert!(other.is_quiet() && other.epoll_wait().is_empty());
            assert_eq!(network.epoll_wait(), [(Token(1), Ready::READABLE)]);
        }

        first.exit();
        let phases = streams
            .each_ref()
            .map(|(id, _)| second.connection(*id).phase);
        assert_eq!(phases, [Phase::Closed, Phase::Established]);
        let (id, stream) = &mut streams[1];
        first.send(*id, b", you");
        assert_eq!(stream.raw_read(&mut [0; 64]).expect("a read"), 10);
    }

    /// As with `SO_REUSEPORT`: each worker of Sōzu opens its own.
    #[test]
    fn the_port_of_a_client_says_which_listener_of_an_address_it_meets() {
        let first = SimNetwork::new(64, 64);
        let second = first.another_process();
        let front = address(1);
        let listeners = [&first, &second].map(|network| network.listen(front, None));
        let [one, other] = listeners.map(|listener| listener.expect("a listener"));
        let client = |port| SocketAddr::from(([192, 0, 2, 9], port));
        let queues = || {
            let views = first.listeners().into_iter();
            views.map(|its| its.queue.len()).collect::<Vec<_>>()
        };
        for port in 4000..4005 {
            first
                .connect(client(port), front)
                .expect("somebody listens");
        }
        assert_eq!(queues(), [3, 2]);

        // Nobody accepts there, and it still has its share.
        drop(one);
        for port in 4005..4007 {
            second
                .connect(client(port), front)
                .expect("one still listens");
        }
        assert_eq!(queues(), [4]);
        drop(other);
        let refused = Err(ErrorKind::ConnectionRefused);
        assert_eq!(first.connect(client(4007), front), refused);
    }

    /// The end of a process closes its epoll, and what other processes have stays.
    #[test]
    fn a_shared_listener_outlives_the_process_that_opened_it() {
        let first = SimNetwork::new(64, 64);
        let second = first.another_process();
        let (front, client) = (address(1), address(2));
        let mut listener = first.listen(front, None).expect("a listener");
        first
            .register_listener(&mut listener, Token(1))
            .expect("a registration");
        let heir = second.share(&listener);
        first.exit();
        let waiting = first.connect(client, front).expect("somebody has it");
        assert!(first.is_quiet(), "its epoll is closed");

        drop(listener);
        assert!(second.connection(waiting).queued);
        let (stream, _) = Network::accept(&second, &heir).expect("a client waits");
        assert!(second.holds(stream.id()));
        second.exit();
        assert!(first.listeners().is_empty());
    }

    /// As for a listener: what waits in the queue goes to the process that still has the
    /// socket.
    #[test]
    fn a_shared_udp_socket_outlives_the_process_that_opened_it() {
        let first = SimNetwork::new(0, 0);
        let second = first.another_process();
        let (front, client) = (address(1), address(2));
        let mut socket = first.bind_datagram(front, None).expect("a socket");
        first
            .register_datagram(&mut socket, Token(1))
            .expect("a registration");
        let heir = second.share_udp(&socket);
        first.exit();
        let bring = |payload: &[u8]| {
            first.bring(Datagram {
                from: client,
                to: front,
                payload: payload.to_owned(),
            })
        };
        assert_eq!(bring(b"hello"), Arrival::Queued);
        assert!(first.is_quiet(), "its epoll is closed");

        drop(socket);
        let mut buffer = [0; 8];
        let read = second.recv_from(&heir, &mut buffer);
        assert_eq!(read.expect("a datagram waits"), (5, client));
        second.exit();
        assert_eq!(bring(b"too late"), Arrival::Refused);
    }

    #[test]
    fn a_harness_counts_the_bytes_that_the_proxy_moved() {
        let network = SimNetwork::new(8, 8);
        let (peer, mut stream) = network.accept(address(1), address(2));
        network.send(peer, b"hello");
        assert_eq!(stream.peek(&mut [0; 2]).expect("a look"), 2);
        assert_eq!(stream.raw_read(&mut [0; 3]).expect("a read"), 3);
        assert_eq!(stream.raw_write(&[7; 100]).expect("a short write"), 8);
        assert_eq!(stream.bytes_sent(), Some(8));
        drop(stream);
        let view = network.connection(peer);
        assert_eq!((view.read, view.written), (3, 8), "they outlive the socket");
    }

    /// As `a_session_stream_tells_a_reset_from_an_end_of_stream` asks of a real
    /// socket (`crates/proto/src/socket.rs`).
    #[test]
    fn a_stream_tells_a_reset_from_an_end_of_stream() {
        type Call = fn(&mut SimStream) -> (usize, SocketResult);
        let read: Call = |stream| stream.socket_read(&mut [0; 8]);
        let write: Call = |stream| stream.socket_write(b"late");
        let vectored: Call = |stream| stream.socket_write_vectored(&[IoSlice::new(b"late")]);
        let network = SimNetwork::new(64, 64);

        for (name, call) in [("read", read), ("write", write), ("vectored", vectored)] {
            let (peer, mut stream) = network.accept(address(1), address(2));
            network.reset(peer);
            assert!(!stream.was_reset(), "{name}: nothing was asked yet");
            assert_eq!(call(&mut stream), (0, SocketResult::Closed), "{name}");
            assert!(stream.was_reset(), "{name}: the peer reset the connection");
            assert_eq!(read(&mut stream), (0, SocketResult::Closed), "{name}");
            assert!(stream.was_reset(), "{name}: the next EOF changes nothing");
        }

        let (peer, mut stream) = network.accept(address(1), address(2));
        network.end(peer);
        assert_eq!(read(&mut stream), (0, SocketResult::Closed));
        assert!(!stream.was_reset(), "the peer ended its stream");
    }

    /// As a TLS client whose alert is in the segment of its last bytes: see
    /// `FrontRustls::read_plaintext` (`crates/proto/src/socket.rs`).
    #[test]
    fn an_end_said_inside_the_stream_comes_with_the_last_bytes() {
        let network = SimNetwork::new(64, 64);
        let (peer, mut stream) = network.accept(address(1), address(2));
        network
            .register(&mut stream, Token(0), BOTH)
            .expect("a registration");
        let _connected = network.epoll_wait();
        let mut buf = [0; 4];

        network.send(peer, b"at last");
        network.say_the_end(peer);
        let ready = Ready::READABLE | Ready::WRITABLE;
        assert_eq!(network.epoll_wait(), [(Token(0), ready)], "nobody hung up");
        assert_eq!(stream.socket_read(&mut buf), (4, SocketResult::Continue));
        assert_eq!(stream.socket_read(&mut buf), (3, SocketResult::Closed));
        assert_eq!(stream.socket_read(&mut buf), (0, SocketResult::Closed));
        assert!(network.epoll_wait().is_empty(), "nothing else tells it");
        assert_eq!(stream.socket_write(b"bye"), (3, SocketResult::Continue));

        network.end(peer);
        let hup = ready | Ready::HUP;
        assert_eq!(network.epoll_wait(), [(Token(0), hup)]);
    }

    #[test]
    fn the_world_moves_between_two_calls() {
        let network = SimNetwork::new(64, 64);
        let (peer, mut stream) = network.accept(address(1), address(2));
        let mut left = 2;
        network.meanwhile(move |network| {
            if left > 0 {
                left -= 1;
                network.send(peer, b"x");
            }
        });
        let mut buf = [0; 8];
        assert_eq!(stream.socket_read(&mut buf), (1, SocketResult::WouldBlock));
        assert_eq!(stream.socket_read(&mut buf), (1, SocketResult::WouldBlock));
        assert_eq!(stream.socket_read(&mut buf), (0, SocketResult::WouldBlock));
    }

    /// A retry registers the new connection under the token of the one it
    /// replaces, and drops that one right after.
    #[test]
    fn a_token_goes_from_one_connection_to_the_next() {
        let network = SimNetwork::new(64, 64);
        let (_, mut first) = network.accept(address(1), address(9));
        let (_, mut second) = network.accept(address(2), address(9));
        for stream in [&mut first, &mut second] {
            network
                .register(stream, Token(3), BOTH)
                .expect("a registration");
        }
        drop(first);
        assert_eq!(network.epoll_wait(), [(Token(3), Ready::WRITABLE)]);
    }

    /// The events of the two would come under one name.
    #[test]
    #[should_panic(
        expected = "Token(3) names the connection with 192.0.2.1:1000 and the one with 192.0.2.2:1000"
    )]
    fn two_connections_cannot_share_a_token() {
        let network = SimNetwork::new(64, 64);
        let (_, mut first) = network.accept(address(1), address(9));
        let (_, mut second) = network.accept(address(2), address(9));
        for stream in [&mut first, &mut second] {
            network
                .register(stream, Token(3), BOTH)
                .expect("a registration");
        }
        network.epoll_wait();
    }
}
