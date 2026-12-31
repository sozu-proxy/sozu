//! The network of a worker that runs on Moonpool.
//!
//! # Two halves
//!
//! A worker reads and writes a socket that answers at once, and counts on an epoll that
//! says each thing once. A runtime of Moonpool gives streams to poll, whose wakers say
//! something else: "poll me again". To translate one into the other would be to write the
//! rules of epoll a second time, and a translation that wakes the worker once too often
//! hides the wake-up that the worker forgot.
//!
//! So the worker has no stream of Moonpool. It has the sockets and the epoll of
//! [`SimNetwork`], which stand for the kernel of its machine and are compared with those
//! of Linux, call by call. [`MoonpoolNetwork`] is what lies between that kernel and the
//! other machines: it carries the bytes, the ends of stream, the resets and the
//! connects, in both directions.
//!
//! The wakers of Moonpool never reach the worker. They ring an [`Alarm`], the network
//! carries what there is to carry, and [`MoonpoolNetwork::epoll_wait`] goes on waiting
//! unless the kernel has an event.
//!
//! # When the bytes move
//!
//! While the worker waits. What it wrote leaves then, and what the others sent arrives.
//! The time of a simulation does not pass while a worker works, so nothing new can come
//! in between, but on a real machine it does. [`MoonpoolNetwork::arrive_in_two_parts`]
//! brings that back: part of what arrives is held, and shows between two calls that the
//! worker makes on its sockets.
//!
//! # What is left out
//!
//! - **A Unix socket**: `moonpool-core` 0.9 has none, and a dial to one is refused. It has
//!   no UDP socket either: see [`DatagramNetwork`].
//! - **A reset by the worker**: a stream of `moonpool-core` can be dropped, not reset, and
//!   a peer may see an end of stream where Linux gives it a reset. See
//!   [`MoonpoolNetwork::reset_with`].
//! - **A reset that comes behind an end of stream, or while the receive buffer is full**:
//!   no waker announces it. The network hears it the next time that anything rings.
//! - **Two listeners on one address**: Moonpool sees one.
//! - **The length of the queue of a listener**: Moonpool has a queue of its own in front of
//!   the one of the worker, and both have to be full before a client waits.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    fmt, future,
    future::Future,
    io::{self, ErrorKind},
    net::{IpAddr, SocketAddr},
    os::fd::RawFd,
    pin::{Pin, pin},
    rc::{Rc, Weak},
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};

use futures::io::{AsyncRead, AsyncWrite};
use moonpool_core::{
    LocalNetworkProvider, LocalProviders, LocalTcpListener, LocalTimeProvider, RandomProvider,
};
use sozu_command_lib::ready::Ready;
use sozu_proto::{
    Interest, Token,
    runtime::WorkerNetwork,
    socket::ServerBindError,
    transport::Network,
    udp::{UdpNetwork, UdpProbeNetwork},
};

use crate::{
    Socket,
    alarm::Alarm,
    datagrams::DatagramNetwork,
    net::{ConnectionId, Ending, Phase, SimListener, SimNetwork, SimStream, SimUdp},
};

/// How many bytes one poll of a stream carries at most.
const CHUNK: usize = 16 * 1024;

/// The number of a listening socket: it goes to no other worker (`Nothing`,
/// `crates/runtime-moonpool/src/worker.rs`).
const NO_DESCRIPTOR: RawFd = -1;

/// The token of the channel to the main process.
const CHANNEL: Token = Token(0);

/// The calls that the worker makes on its sockets before the second part of what arrived
/// shows, at most.
const CALLS_BEFORE_THE_REST: usize = 8;

type Stream<P> = <<P as LocalProviders>::Network as LocalNetworkProvider>::TcpStream;
type Listener<P> = <<P as LocalProviders>::Network as LocalNetworkProvider>::TcpListener;
type Waiting<T> = Pin<Box<dyn Future<Output = io::Result<T>>>>;

/// The network of one worker, and its epoll, over the providers `P`. A clone is the same
/// network.
///
/// It is the [`Network`] to give to the worker, and [`Self::epoll_wait`] the only wait of
/// its loop. See the head of the module for what it does in between.
pub struct MoonpoolNetwork<P: LocalProviders> {
    /// The sockets of the worker, and the epoll that watches them.
    kernel: SimNetwork,
    wire: Rc<Wire<P>>,
    /// What the worker hears its main process on, under [`CHANNEL`].
    channel: Rc<RefCell<Option<Socket>>>,
}

/// What lies between the kernel of the worker and the other machines.
struct Wire<P: LocalProviders> {
    providers: P,
    alarm: Arc<Alarm>,
    links: RefCell<BTreeMap<ConnectionId, Link<P>>>,
    doors: RefCell<BTreeMap<SocketAddr, Door<P>>>,
    reset: RefCell<Box<dyn Fn(Stream<P>)>>,
    /// How often what arrives comes in two parts.
    split: Cell<f64>,
    /// The calls that the worker still makes before the second parts show.
    calls_before_the_rest: Cell<usize>,
    /// What carries the datagrams of the worker, and the address of its machine there.
    datagrams: RefCell<Option<(DatagramNetwork<P>, IpAddr)>>,
    /// Whether some that came are held.
    are_datagrams_held: Cell<bool>,
}

/// The other half of one connection of the worker.
struct Link<P: LocalProviders> {
    state: LinkState<P>,
    /// What arrived, and the worker does not see yet.
    held: VecDeque<u8>,
    /// The peer ended its stream.
    peer_ended: bool,
    outgoing: Outgoing,
}

enum LinkState<P: LocalProviders> {
    Connecting(Waiting<Stream<P>>),
    Open(Stream<P>),
}

/// How far the stream that the worker sends is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outgoing {
    Open,
    /// The worker ended it, and everything before that left.
    Closing,
    Closed,
}

/// What became of a connection that was looked at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    Stays,
    /// Neither side has anything left to say, or to hear.
    Over,
    /// The worker's side reset it, and the peer has to hear it.
    Reset,
}

/// The other half of a listener of the worker.
enum Door<P: LocalProviders> {
    Binding(Waiting<Listener<P>>),
    Open {
        listener: Rc<Listener<P>>,
        next: Waiting<(Stream<P>, String)>,
    },
}

impl<P: LocalProviders> MoonpoolNetwork<P> {
    /// A network without connections. The sockets hold up to `send_buffer` bytes that the
    /// worker wrote and `receive_buffer` bytes that it did not read. What fits in neither
    /// waits in Moonpool, and holds the peer back.
    pub fn new(providers: P, send_buffer: usize, receive_buffer: usize) -> Self {
        let wire = Rc::new(Wire {
            providers,
            alarm: Arc::default(),
            links: RefCell::default(),
            doors: RefCell::default(),
            reset: RefCell::new(Box::new(drop)),
            split: Cell::new(0.0),
            calls_before_the_rest: Cell::new(0),
            datagrams: RefCell::default(),
            are_datagrams_held: Cell::new(false),
        });
        let kernel = SimNetwork::new(send_buffer, receive_buffer);
        let there: Weak<Wire<P>> = Rc::downgrade(&wire);
        kernel.meanwhile(move |kernel| {
            if let Some(wire) = there.upgrade() {
                wire.while_the_worker_works(kernel);
            }
        });
        MoonpoolNetwork {
            kernel,
            wire,
            channel: Rc::default(),
        }
    }

    /// Reset a stream with `reset`, instead of dropping it, when the worker's side resets
    /// a connection: it closed one that had bytes to read, or a byte came for a socket
    /// that is closed. A harness that drives its own `SimWorld` can do what
    /// [`moonpool_core`] cannot ask.
    pub fn reset_with(&self, reset: impl Fn(Stream<P>) + 'static) {
        *self.wire.reset.borrow_mut() = Box::new(reset);
    }

    /// Have what arrives come in two parts, this often (from 0, never, to 1), the second
    /// one while the worker works. The random source of the providers says where to cut.
    pub fn arrive_in_two_parts(&self, probability: f64) {
        debug_assert!((0.0..=1.0).contains(&probability), "a probability");
        self.wire.split.set(probability);
    }

    /// Have `network` carry the datagrams of the worker, whose machine is at `address`
    /// there. Without it, the worker has no UDP socket.
    pub fn exchange_datagrams(&self, network: &DatagramNetwork<P>, address: IpAddr) {
        network.add_worker(address, &self.kernel);
        *self.wire.datagrams.borrow_mut() = Some((network.clone(), address));
    }

    /// An error when nobody carries datagrams: a socket that nobody could reach would only
    /// make the worker wait.
    fn check_datagrams(&self) -> io::Result<()> {
        match *self.wire.datagrams.borrow() {
            Some(_) => Ok(()),
            None => Err(ErrorKind::Unsupported.into()),
        }
    }

    /// The sockets of the worker, and what a harness can see and change of them.
    pub fn kernel(&self) -> &SimNetwork {
        &self.kernel
    }

    /// The wait of the worker: until epoll has events, or `timeout` has passed. Nothing
    /// else ends it. In particular the network may carry bytes that the worker is not told
    /// of, and then it goes on waiting, as on Linux.
    pub async fn epoll_wait(&self, timeout: Option<Duration>) -> Vec<(Token, Ready)> {
        let mut deadline = pin!(async {
            match timeout {
                Some(Duration::ZERO) => {}
                // Without a clock any more there is no time to wait for.
                Some(timeout) => drop(self.wire.providers.time().sleep(timeout).await),
                None => future::pending().await,
            }
        });
        future::poll_fn(|cx| {
            let events = self.poll_events(cx);
            if events.is_empty() {
                deadline.as_mut().poll(cx).map(|()| events)
            } else {
                Poll::Ready(events)
            }
        })
        .await
    }

    /// The events that there are, once the network has nothing more to carry. `cx` wakes
    /// when it has again.
    fn poll_events(&self, cx: &Context) -> Vec<(Token, Ready)> {
        self.wire.alarm.set_sleeper(cx.waker());
        loop {
            let holds = self.carry();
            let channel = self.channel.borrow();
            let channel = channel.as_ref().map_or(Ready::EMPTY, Socket::poll);
            let channel = (!channel.is_empty()).then_some((CHANNEL, channel));
            let mut events = self.kernel.epoll_wait();
            events.extend(channel);
            // What is held would arrive on its own while the worker sleeps.
            if !(events.is_empty() && holds) {
                return events;
            }
        }
    }

    /// Close the sockets that the worker leaves, as the end of its process does, and wait
    /// until everything that it wrote has left: a kernel goes on by itself.
    pub(crate) async fn drain(&self) {
        self.kernel.exit();
        future::poll_fn(|cx| {
            self.wire.alarm.set_sleeper(cx.waker());
            self.carry();
            let links = self.wire.links.borrow();
            if links.values().all(|link| link.outgoing == Outgoing::Closed) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        if let Some((network, address)) = self.wire.datagrams.take() {
            network.remove_worker(address);
        }
    }

    /// Have [`Self::epoll_wait`] report the events of `channel`, to the main process. Who
    /// writes on its other end wakes the [`Self::alarm`].
    pub(crate) fn watch_channel(&self, channel: Socket) {
        channel.watch();
        *self.channel.borrow_mut() = Some(channel);
    }

    /// Close what [`Self::watch_channel`] was given.
    pub(crate) fn close_channel(&self) {
        self.channel.borrow_mut().take();
    }

    /// What has the network look again at what there is to carry.
    pub(crate) fn alarm(&self) -> Arc<Alarm> {
        Arc::clone(&self.wire.alarm)
    }

    /// The clock of the providers.
    pub(crate) fn time(&self) -> &P::Time {
        self.wire.providers.time()
    }

    /// Carry what can be carried now, without taking the events, and say whether part of
    /// it is held. [`Self::epoll_wait`] does it, again and again. This is for a harness
    /// that wants to look at the sockets in between.
    pub fn carry(&self) -> bool {
        self.wire.carry(&self.kernel)
    }
}

impl<P: LocalProviders> Clone for MoonpoolNetwork<P> {
    fn clone(&self) -> Self {
        MoonpoolNetwork {
            kernel: self.kernel.clone(),
            wire: Rc::clone(&self.wire),
            channel: Rc::clone(&self.channel),
        }
    }
}

impl<P: LocalProviders> fmt::Debug for MoonpoolNetwork<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let links = self.wire.links.try_borrow().map_or(0, |links| links.len());
        write!(f, "a network of Moonpool that carries {links} connections")
    }
}

impl<P: LocalProviders> Network for MoonpoolNetwork<P> {
    type Stream = SimStream;
    type Listener = SimListener;

    fn dial(&self, address: SocketAddr, unix_path: Option<&str>) -> io::Result<SimStream> {
        if unix_path.is_some() {
            return Err(ErrorKind::Unsupported.into());
        }
        let stream = self.kernel.dial(address, None)?;
        let network = self.wire.providers.network().clone();
        let connect = async move { network.connect(&address.to_string()).await };
        let link = Link::new(LinkState::Connecting(Box::pin(connect)));
        self.wire.links.borrow_mut().insert(stream.id(), link);
        Ok(stream)
    }

    fn register(&self, stream: &mut SimStream, token: Token, interest: Interest) -> io::Result<()> {
        self.kernel.register(stream, token, interest)
    }

    fn deregister(&self, stream: &mut SimStream) -> io::Result<()> {
        self.kernel.deregister(stream)
    }

    fn listen(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<SimListener, ServerBindError> {
        self.kernel.listen(address, interface)
    }

    fn set_listener_nodelay(&self, listener: &SimListener) -> io::Result<()> {
        self.kernel.set_listener_nodelay(listener)
    }

    fn register_listener(&self, listener: &mut SimListener, token: Token) -> io::Result<()> {
        self.kernel.register_listener(listener, token)
    }

    fn deregister_listener(&self, listener: &mut SimListener) -> io::Result<()> {
        self.kernel.deregister_listener(listener)
    }

    fn accept(&self, listener: &SimListener) -> io::Result<(SimStream, SocketAddr)> {
        Network::accept(&self.kernel, listener)
    }
}

impl<P: LocalProviders> UdpProbeNetwork for MoonpoolNetwork<P> {
    type Datagram = SimUdp;

    fn connect_datagram(&self, address: SocketAddr) -> io::Result<SimUdp> {
        self.check_datagrams()?;
        self.kernel.connect_datagram(address)
    }

    fn register_datagram(&self, socket: &mut SimUdp, token: Token) -> io::Result<()> {
        self.kernel.register_datagram(socket, token)
    }

    fn deregister_datagram(&self, socket: &mut SimUdp) -> io::Result<()> {
        self.kernel.deregister_datagram(socket)
    }

    fn send(&self, socket: &SimUdp, payload: &[u8]) -> io::Result<usize> {
        UdpProbeNetwork::send(&self.kernel, socket, payload)
    }

    fn recv(&self, socket: &SimUdp, buffer: &mut [u8]) -> io::Result<usize> {
        self.kernel.recv(socket, buffer)
    }
}

impl<P: LocalProviders> UdpNetwork for MoonpoolNetwork<P> {
    fn bind_datagram(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<SimUdp, ServerBindError> {
        self.check_datagrams()
            .map_err(ServerBindError::SocketCreationError)?;
        self.kernel.bind_datagram(address, interface)
    }

    fn datagram_address(&self, socket: &SimUdp) -> io::Result<SocketAddr> {
        self.kernel.datagram_address(socket)
    }

    fn reregister_datagram(
        &self,
        socket: &mut SimUdp,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        self.kernel.reregister_datagram(socket, token, interest)
    }

    fn send_to(&self, socket: &SimUdp, payload: &[u8], address: SocketAddr) -> io::Result<usize> {
        self.kernel.send_to(socket, payload, address)
    }

    fn recv_from(&self, socket: &SimUdp, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.kernel.recv_from(socket, buffer)
    }

    fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }
}

impl<P: LocalProviders> WorkerNetwork for MoonpoolNetwork<P> {
    fn listener_fd(&self, _listener: &SimListener) -> RawFd {
        NO_DESCRIPTOR
    }

    fn datagram_fd(&self, _datagram: &SimUdp) -> RawFd {
        NO_DESCRIPTOR
    }

    unsafe fn listener_from_fd(&self, _fd: RawFd) -> SimListener {
        unreachable!("a worker on Moonpool is handed no socket")
    }

    unsafe fn datagram_from_fd(&self, _fd: RawFd) -> SimUdp {
        unreachable!("a worker on Moonpool is handed no socket")
    }
}

impl<P: LocalProviders> Wire<P> {
    /// See [`MoonpoolNetwork::carry`].
    fn carry(&self, kernel: &SimNetwork) -> bool {
        let waker = Waker::from(Arc::clone(&self.alarm));
        let mut cx = Context::from_waker(&waker);
        self.open_doors(kernel, &mut cx);

        let mut holds = self.carry_datagrams(&waker);
        let mut links = self.links.borrow_mut();
        let mut gone = Vec::new();
        for (id, link) in links.iter_mut() {
            // What was held arrives before anything else does.
            link.show(kernel, *id);
            let fate = link.carry(kernel, *id, &mut cx, |size| self.cut(size));
            holds |= !link.held.is_empty();
            if fate != Fate::Stays {
                gone.push((*id, fate));
            }
        }
        for (id, fate) in gone {
            if let Some(LinkState::Open(stream)) = links.remove(&id).map(|link| link.state)
                && fate == Fate::Reset
            {
                (self.reset.borrow())(stream);
            }
        }
        holds
    }

    /// What the worker sent leaves, and what came for it arrives, all or only the first part.
    /// Whether the rest is held.
    fn carry_datagrams(&self, waker: &Waker) -> bool {
        let datagrams = self.datagrams.borrow();
        let Some((network, address)) = &*datagrams else {
            return false;
        };
        let count = network.exchange(*address, waker);
        let first = match self.are_datagrams_held.take() {
            true => None,
            false => self.cut(count),
        };
        network.show(*address, first.unwrap_or(count));
        self.are_datagrams_held.set(first.is_some());
        first.is_some()
    }

    /// Bind what the worker listens on, and take the clients that come, as long as the
    /// queue of the worker has room. Moonpool keeps the others waiting, as Linux does.
    fn open_doors(&self, kernel: &SimNetwork, cx: &mut Context) {
        let mut doors = self.doors.borrow_mut();
        let listeners = kernel.listeners();
        doors.retain(|address, _| listeners.iter().any(|its| its.address == *address));
        for address in listeners.into_iter().map(|its| its.address) {
            let door = doors.entry(address).or_insert_with(|| {
                let network = self.providers.network().clone();
                let bind = async move { network.bind(&address.to_string()).await };
                Door::Binding(Box::pin(bind))
            });
            let has_room = || {
                let mut there = kernel.listeners().into_iter();
                there.any(|its| its.address == address && !its.is_full)
            };
            while has_room() {
                let Poll::Ready((stream, peer)) = door.poll_client(address, cx) else {
                    break;
                };
                let id = kernel.connect(peer, address).expect("a listener with room");
                let link = Link::new(LinkState::Open(stream));
                self.links.borrow_mut().insert(id, link);
            }
        }
    }

    /// Where to cut `size` bytes that arrived, if they come in two parts: the first one is
    /// never empty, or the worker would hear nothing.
    fn cut(&self, size: usize) -> Option<usize> {
        let split = self.split.get();
        let random = self.providers.random();
        if size < 2 || split == 0.0 || !random.random_bool(split) {
            return None;
        }
        let calls = random.random_range(1..CALLS_BEFORE_THE_REST + 1);
        self.calls_before_the_rest.set(calls);
        Some(random.random_range(1..size))
    }

    /// The worker makes a call on one of its sockets: what is held arrives, when it is
    /// time.
    fn while_the_worker_works(&self, kernel: &SimNetwork) {
        let calls = self.calls_before_the_rest.get();
        self.calls_before_the_rest.set(calls.saturating_sub(1));
        if calls == 1 {
            for (id, link) in self.links.borrow_mut().iter_mut() {
                link.show(kernel, *id);
            }
            if self.are_datagrams_held.take()
                && let Some((network, address)) = &*self.datagrams.borrow()
            {
                network.show(*address, usize::MAX);
            }
        }
    }
}

impl<P: LocalProviders> Door<P> {
    /// The next client of the listener at `address`, with where it comes from.
    ///
    /// # Panics
    ///
    /// When Moonpool refuses the address: the scenario put two machines on it, and no
    /// client would ever come.
    fn poll_client(
        &mut self,
        address: SocketAddr,
        cx: &mut Context,
    ) -> Poll<(Stream<P>, SocketAddr)> {
        loop {
            match self {
                Door::Binding(bind) => {
                    let Poll::Ready(bound) = bind.as_mut().poll(cx) else {
                        return Poll::Pending;
                    };
                    let bound = bound.unwrap_or_else(|error| {
                        panic!("the worker listens on {address}, and Moonpool cannot: {error}")
                    });
                    let listener = Rc::new(bound);
                    let next = Self::next(&listener);
                    *self = Door::Open { listener, next };
                }
                Door::Open { listener, next } => {
                    let Poll::Ready(client) = next.as_mut().poll(cx) else {
                        return Poll::Pending;
                    };
                    *next = Self::next(listener);
                    // A client that gave up before it was accepted is none.
                    let Ok((stream, peer)) = client else {
                        continue;
                    };
                    let peer = peer.parse().expect("Moonpool names a peer by its address");
                    return Poll::Ready((stream, peer));
                }
            }
        }
    }

    fn next(listener: &Rc<Listener<P>>) -> Waiting<(Stream<P>, String)> {
        let listener = Rc::clone(listener);
        Box::pin(async move { listener.accept().await })
    }
}

impl<P: LocalProviders> Link<P> {
    fn new(state: LinkState<P>) -> Self {
        Link {
            state,
            held: VecDeque::new(),
            peer_ended: false,
            outgoing: Outgoing::Open,
        }
    }

    /// Give the worker what was held.
    fn show(&mut self, kernel: &SimNetwork, id: ConnectionId) {
        if !self.held.is_empty() {
            let bytes = Vec::from(std::mem::take(&mut self.held));
            arrive(kernel, id, &bytes);
        }
    }

    /// Carry what can be, in both directions. `cut` says where to cut what arrives.
    fn carry(
        &mut self,
        kernel: &SimNetwork,
        id: ConnectionId,
        cx: &mut Context,
        cut: impl Fn(usize) -> Option<usize>,
    ) -> Fate {
        if let LinkState::Connecting(connect) = &mut self.state {
            if kernel.connection(id).phase == Phase::Closed {
                // The worker gave it up.
                return Fate::Over;
            }
            match connect.as_mut().poll(cx) {
                Poll::Pending => return Fate::Stays,
                Poll::Ready(Ok(stream)) => {
                    self.state = LinkState::Open(stream);
                    kernel.establish(id);
                }
                Poll::Ready(Err(error)) => {
                    kernel.refuse(id, error.kind());
                    return Fate::Over;
                }
            }
        }

        // Whatever Moonpool calls it, a stream that fails is one that the peer reset, or
        // that the network cut: Linux knows no other end but the two of `Self::receive`
        // and `Self::send`.
        let carried = self.send(kernel, id, cx);
        if carried
            .and_then(|()| self.receive(kernel, id, cx, cut))
            .is_err()
        {
            kernel.reset(id);
            return Fate::Over;
        }

        let view = kernel.connection(id);
        let both_ended = self.peer_ended && view.ending == Some(Ending::Fin);
        match view.phase {
            Phase::Closed if !both_ended => Fate::Reset,
            Phase::Closed if self.outgoing == Outgoing::Closed => Fate::Over,
            _ => Fate::Stays,
        }
    }

    /// What the worker wrote leaves, as far as the window of the peer goes, and the end of
    /// its stream behind the last byte.
    fn send(&mut self, kernel: &SimNetwork, id: ConnectionId, cx: &mut Context) -> io::Result<()> {
        let LinkState::Open(stream) = &mut self.state else {
            return Ok(());
        };
        let mut stream = Pin::new(stream);
        while self.outgoing == Outgoing::Open {
            let bytes = kernel.unsent(id, CHUNK);
            if bytes.is_empty() {
                kernel.receive(id, 0);
                if kernel.connection(id).ending == Some(Ending::Fin) {
                    self.outgoing = Outgoing::Closing;
                }
                break;
            }
            match stream.as_mut().poll_write(cx, &bytes)? {
                Poll::Ready(0) => return Err(ErrorKind::WriteZero.into()),
                Poll::Ready(size) => drop(kernel.receive(id, size)),
                Poll::Pending => break,
            }
        }
        match self.outgoing {
            // Some runtimes keep bytes until they are told to send them. When it is not
            // done, it rings.
            Outgoing::Open => drop(stream.poll_flush(cx)?),
            Outgoing::Closing => {
                if stream.poll_close(cx)?.is_ready() {
                    self.outgoing = Outgoing::Closed;
                }
            }
            Outgoing::Closed => {}
        }
        Ok(())
    }

    /// What the peer sent arrives, as far as the worker has room for it. The rest stays in
    /// Moonpool, where it holds the peer back.
    fn receive(
        &mut self,
        kernel: &SimNetwork,
        id: ConnectionId,
        cx: &mut Context,
        cut: impl Fn(usize) -> Option<usize>,
    ) -> io::Result<()> {
        let LinkState::Open(stream) = &mut self.state else {
            return Ok(());
        };
        let mut stream = Pin::new(stream);
        let mut buf = [0; CHUNK];
        while self.held.is_empty() && kernel.connection(id).phase != Phase::Closed {
            let room = kernel.receive_room(id).min(CHUNK);
            if room == 0 {
                // Nothing is read, but a reset is heard all the same.
                if self.outgoing == Outgoing::Open {
                    let _ready = stream.poll_write(cx, &[])?;
                }
                return Ok(());
            }
            match stream.as_mut().poll_read(cx, &mut buf[..room])? {
                Poll::Pending => return Ok(()),
                Poll::Ready(0) => {
                    if !self.peer_ended {
                        self.peer_ended = true;
                        kernel.end(id);
                    }
                    return Ok(());
                }
                Poll::Ready(size) => {
                    let first = cut(size).unwrap_or(size);
                    self.held.extend(&buf[first..size]);
                    arrive(kernel, id, &buf[..first]);
                }
            }
        }
        Ok(())
    }
}

/// `bytes` come to the kernel of the worker, which has room for them. It may have no
/// reader for them any more, and then it resets the connection.
fn arrive(kernel: &SimNetwork, id: ConnectionId, bytes: &[u8]) {
    let taken = kernel.send(id, bytes);
    debug_assert!(
        taken == bytes.len() || kernel.connection(id).phase == Phase::Closed,
        "{taken} bytes of {} arrived on {id:?}",
        bytes.len()
    );
}
