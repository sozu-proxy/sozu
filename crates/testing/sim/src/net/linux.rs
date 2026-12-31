//! The same steps on a connection of [`SimNetwork`] and on a socket of the
//! machine, watched by its epoll. Every answer and every event has to be the same:
//! this is what makes a bug that a simulation finds a bug of production, and what
//! keeps the simulated kernel from being kinder than the real one.
//!
//! What carries the bytes between a [`SimNetwork`] and peers of its own can be compared
//! in the same way, as a [`Model`] (`crates/runtime-moonpool/tests/linux.rs`).
//!
//! What the two cannot share is how many bytes a full connection holds, because
//! Linux counts its own structures. [`Step::Crowd`] and [`Step::Fill`] write until
//! the connection is in the state they want, whatever that takes.

use std::{
    io::{self, ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream as PeerSocket},
    os::{
        fd::{AsRawFd, RawFd},
        linux::net::TcpStreamExt,
    },
    time::{Duration, Instant},
};

use mio::{Events, Poll};
use rand::{RngExt, SeedableRng, rngs::StdRng, seq::IndexedRandom};
use socket2::{Domain, SockRef, Socket, Type};
use sozu_command_lib::ready::Ready;
use sozu_proto::{
    Interest, Token,
    transport::{Network, Transport},
};
use sozu_runtime_mio::{
    network::MioNetwork,
    socket::{MioStream, stats::socket_snapshot},
};

use super::{ConnectionId, Ending, Phase, SimNetwork, SimStream};
use crate::{campaign_seeds, env_usize, seed_base};

pub mod listener;

/// How long the machine may take to do what the simulated kernel does at once.
const PATIENCE: Duration = Duration::from_secs(5);

const TOKEN: Token = Token(7);

/// How many bytes the buffers of a real socket are asked to hold.
const BUFFER: usize = 16 * 1024;

/// What [`Step::Crowd`] and [`Step::Fill`] write. Every other byte of the proxy is
/// something else, so the comparison can leave these ones out.
const FILLING: [u8; 1000] = [0; 1000];

/// How the connection starts.
#[derive(Debug, Clone, Copy)]
pub enum Opening {
    /// A client connected, and the proxy accepted.
    Accepted,
    /// The proxy dialed, and the peer accepted.
    Dialed,
    /// The proxy dialed, and nobody listens.
    Refused,
    /// The proxy dialed, and nobody answers.
    Silent,
}

#[derive(Debug, Clone, Copy)]
pub enum Step {
    Register(Interest),
    Deregister,
    EpollWait,
    Read(usize),
    Peek(usize),
    Write(usize),
    /// Write until epoll would not call the socket writable, but stop before a write
    /// is refused: only an event tells the proxy that there is no room.
    Crowd,
    /// Write until a write is refused, because neither the socket nor its peer has
    /// room left.
    Fill,
    Shutdown(Shutdown),
    ConnectOutcome,
    Addresses,
    PeerSends(usize),
    /// The peer receives everything there is.
    PeerReceives,
    PeerEnds,
    /// The peer receives everything there is, and closes its socket. What the
    /// proxy still writes resets the connection.
    PeerCloses,
    PeerResets,
}

/// What a step answered.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Done,
    Bytes(Vec<u8>),
    Written(usize),
    Failed(ErrorKind),
    Established(bool),
    Addresses { peer: bool, local: bool },
    Event(Option<Ready>),
}

/// What can be asked about a connection without changing it.
#[derive(Debug, PartialEq, Eq)]
pub struct Facts {
    pub state: &'static str,
    pub unread: usize,
    /// Whether the peer received everything, the end of the stream included. Only
    /// asked when a wake-up depends on it, because Linux may acknowledge 40 ms
    /// late.
    pub received: Option<bool>,
}

impl Facts {
    /// Those of a connection of `network`.
    pub fn of(network: &SimNetwork, id: ConnectionId) -> Self {
        let kernel = network.kernel.borrow();
        let socket = &kernel.sockets[id.0];
        let waits = socket.phase == Phase::Established && (socket.send_ended || socket.no_room);
        let received = socket.sending.is_empty() && (!socket.send_ended || socket.ending.is_some());
        Facts {
            state: simulated_state(socket),
            unread: socket.arrived.len(),
            received: waits.then_some(received),
        }
    }
}

/// Whether the epoll of `network` would call the connection writable.
pub fn is_writable(network: &SimNetwork, id: ConnectionId) -> bool {
    network.kernel.borrow().sockets[id.0].is_writable()
}

/// One of the two kernels, with one connection and its peer.
pub trait World {
    type Stream: Transport;

    fn stream(&mut self) -> &mut Self::Stream;
    fn register(&mut self, interest: Interest) -> io::Result<()>;
    fn deregister(&mut self) -> io::Result<()>;
    /// `expected`: the other world has an event, so this one may wait for it.
    fn epoll_wait(&mut self, expected: bool) -> Option<Ready>;
    fn crowd(&mut self);
    /// Why the last write was refused.
    fn fill(&mut self) -> ErrorKind;
    fn peer_sends(&mut self, bytes: &[u8]);
    /// What the peer receives.
    fn peer_receives(&mut self) -> Vec<u8>;
    fn peer_ends(&mut self);
    fn peer_closes(&mut self);
    fn peer_resets(&mut self);
    /// The proxy closes its socket. The peer receives what is left, and sees how
    /// the stream ended.
    fn close(self) -> (Vec<u8>, Ending);

    fn step(&mut self, step: Step, bytes: &[u8], expected: bool) -> Answer {
        let read = |size: io::Result<usize>, buf: Vec<u8>| match size {
            Ok(size) => Answer::Bytes(buf[..size].to_vec()),
            Err(error) => Answer::Failed(error.kind()),
        };
        let done = |answer: io::Result<()>| match answer {
            Ok(()) => Answer::Done,
            Err(error) => Answer::Failed(error.kind()),
        };
        match step {
            Step::Register(interest) => done(self.register(interest)),
            Step::Deregister => done(self.deregister()),
            Step::EpollWait => Answer::Event(self.epoll_wait(expected)),
            Step::Read(size) => {
                let mut buf = vec![0; size];
                read(self.stream().raw_read(&mut buf), buf)
            }
            Step::Peek(size) => {
                let mut buf = vec![0; size];
                read(self.stream().peek(&mut buf), buf)
            }
            Step::Write(_) => match self.stream().raw_write(bytes) {
                Ok(size) => Answer::Written(size),
                Err(error) => Answer::Failed(error.kind()),
            },
            Step::Crowd => {
                self.crowd();
                Answer::Done
            }
            Step::Fill => Answer::Failed(self.fill()),
            Step::Shutdown(how) => done(self.stream().shutdown(how)),
            Step::ConnectOutcome => match self.stream().connect_outcome() {
                Ok(established) => Answer::Established(established),
                Err(error) => Answer::Failed(error.kind()),
            },
            Step::Addresses => Answer::Addresses {
                peer: self.stream().peer_addr().is_some(),
                local: self.stream().local_addr().is_some(),
            },
            Step::PeerSends(_) => {
                self.peer_sends(bytes);
                Answer::Done
            }
            Step::PeerReceives => Answer::Bytes(self.peer_receives()),
            Step::PeerEnds => {
                self.peer_ends();
                Answer::Done
            }
            Step::PeerCloses => {
                let received = self.peer_receives();
                self.peer_closes();
                Answer::Bytes(received)
            }
            Step::PeerResets => {
                self.peer_resets();
                Answer::Done
            }
        }
    }
}

/// The world that is held to Linux. It does at once what the machine takes time for.
pub trait Model: World + Sized {
    fn open(opening: Opening) -> Self;
    /// Do all that is left to do, as long as nobody makes another step.
    fn settle(&mut self);
    fn facts(&self) -> Facts;
    /// Whether [`World::crowd`] or [`World::fill`] left the connection without room.
    fn is_full(&self) -> bool;
    /// The peer of an [`Opening::Silent`] accepts the connect at last, or nobody listens
    /// there any more.
    fn answer_late(&mut self, accepts: bool);
    /// Whether it is known to answer `step` otherwise than Linux as things are, and the
    /// comparison leaves the step out. Who says so writes why, and holds it with a test.
    fn differs(&self, _step: Step) -> bool {
        false
    }
}

/// A [`SimNetwork`] whose peers are played by hand.
pub struct Simulated {
    network: SimNetwork,
    id: ConnectionId,
    stream: SimStream,
    /// What the kernel of the peer holds, and its application did not receive.
    received: Vec<u8>,
    /// The kernel of the peer has no room left either.
    full: bool,
    peer_closed: bool,
}

impl Model for Simulated {
    fn open(opening: Opening) -> Self {
        let network = SimNetwork::new(4096, 1 << 20);
        let (peer, local) = (address(1), address(2));
        let (id, stream) = match opening {
            Opening::Accepted => network.accept(peer, local),
            Opening::Dialed | Opening::Refused | Opening::Silent => {
                let stream = network.dial(peer, None).expect("the connect starts");
                (stream.id(), stream)
            }
        };
        match opening {
            Opening::Dialed => network.establish(id),
            Opening::Refused => network.refuse(id, ErrorKind::ConnectionRefused),
            Opening::Accepted | Opening::Silent => {}
        }
        Simulated {
            network,
            id,
            stream,
            received: Vec::new(),
            full: false,
            peer_closed: false,
        }
    }

    /// The kernel of the peer takes what the proxy wrote.
    fn settle(&mut self) {
        if self.full {
            return;
        }
        let bytes = self.network.receive(self.id, usize::MAX);
        if self.peer_closed && !bytes.is_empty() {
            self.network.reset(self.id);
        }
        self.received.extend(bytes);
    }

    fn facts(&self) -> Facts {
        Facts::of(&self.network, self.id)
    }

    fn is_full(&self) -> bool {
        self.full
    }

    fn answer_late(&mut self, accepts: bool) {
        match accepts {
            true => self.network.establish(self.id),
            false => self.network.refuse(self.id, ErrorKind::ConnectionRefused),
        }
    }
}

impl World for Simulated {
    type Stream = SimStream;

    fn stream(&mut self) -> &mut SimStream {
        &mut self.stream
    }

    fn register(&mut self, interest: Interest) -> io::Result<()> {
        self.network.register(&mut self.stream, TOKEN, interest)
    }

    fn deregister(&mut self) -> io::Result<()> {
        self.network.deregister(&mut self.stream)
    }

    fn epoll_wait(&mut self, _expected: bool) -> Option<Ready> {
        let events = self.network.epoll_wait();
        assert!(
            events.len() <= 1,
            "one connection has one event: {events:?}"
        );
        events.first().map(|(_, ready)| *ready)
    }

    fn crowd(&mut self) {
        self.full = true;
        while is_writable(&self.network, self.id) {
            self.stream.raw_write(&FILLING).expect("some room");
        }
    }

    fn fill(&mut self) -> ErrorKind {
        self.full = true;
        loop {
            if let Err(error) = self.stream.raw_write(&FILLING) {
                return error.kind();
            }
        }
    }

    fn peer_sends(&mut self, bytes: &[u8]) {
        self.network.send(self.id, bytes);
    }

    fn peer_receives(&mut self) -> Vec<u8> {
        self.full = false;
        self.settle();
        std::mem::take(&mut self.received)
    }

    fn peer_ends(&mut self) {
        self.network.end(self.id);
    }

    fn peer_closes(&mut self) {
        self.network.end(self.id);
        self.peer_closed = true;
    }

    fn peer_resets(&mut self) {
        self.network.reset(self.id);
    }

    fn close(self) -> (Vec<u8>, Ending) {
        let Simulated {
            network,
            id,
            stream,
            mut received,
            ..
        } = self;
        drop(stream);
        received.extend(network.receive(id, usize::MAX));
        let ending = network.connection(id).ending;
        (received, ending.expect("the stream has an end"))
    }
}

struct Real {
    poll: Poll,
    network: MioNetwork,
    events: Events,
    stream: MioStream,
    /// `None` when nobody accepted the connection.
    peer: Option<PeerSocket>,
    /// Kept so that a silent peer stays silent.
    listener: Option<TcpListener>,
    _queued: Vec<PeerSocket>,
}

impl Real {
    fn new(opening: Opening) -> Self {
        let poll = Poll::new().expect("an epoll");
        let network = MioNetwork::of(&poll).expect("the same epoll");
        let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
        // Small buffers are filled in no time. An accepted socket inherits them.
        SockRef::from(&listener)
            .set_recv_buffer_size(BUFFER)
            .expect("a small receive buffer");
        let address = listener.local_addr().expect("the listener has an address");
        let mut queued = Vec::new();
        let (stream, peer, listener) = match opening {
            Opening::Accepted => {
                let peer = Socket::new(Domain::IPV4, Type::STREAM, None).expect("a socket");
                peer.set_recv_buffer_size(BUFFER)
                    .expect("a small receive buffer");
                peer.connect(&address.into()).expect("the client connects");
                let peer = PeerSocket::from(peer);
                let (stream, _) = listener.accept().expect("the proxy accepts");
                stream.set_nonblocking(true).expect("a socket for mio");
                (MioStream::from_std(stream), Some(peer), Some(listener))
            }
            Opening::Dialed => {
                let stream = network.dial(address, None).expect("the connect");
                let (peer, _) = listener.accept().expect("the peer accepts");
                (stream, Some(peer), Some(listener))
            }
            Opening::Refused => {
                drop(listener);
                let stream = network.dial(address, None).expect("the connect");
                (stream, None, None)
            }
            Opening::Silent => {
                // A full accept queue drops what else comes.
                // SAFETY: shrinks the backlog of a socket that this test owns.
                assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
                let short = Duration::from_millis(20);
                while let Ok(stream) = PeerSocket::connect_timeout(&address, short) {
                    queued.push(stream);
                }
                let stream = network.dial(address, None).expect("the connect");
                (stream, None, Some(listener))
            }
        };
        let socket = SockRef::from(&stream);
        socket
            .set_send_buffer_size(BUFFER)
            .expect("a small send buffer");
        // Some machines are set to call a socket writable later than Linux does.
        socket
            .set_tcp_notsent_lowat(u32::MAX)
            .expect("TCP_NOTSENT_LOWAT");
        if let Some(peer) = &peer {
            // Small writes leave at once.
            stream.set_nodelay(true).expect("TCP_NODELAY");
            peer.set_nodelay(true).expect("TCP_NODELAY");
            peer.set_nonblocking(true).expect("a peer that never waits");
        }
        Real {
            poll,
            network,
            events: Events::with_capacity(8),
            stream,
            peer,
            listener,
            _queued: queued,
        }
    }

    fn facts(&self, received: bool) -> Facts {
        Facts {
            state: state(&self.stream),
            unread: queued_bytes(self.stream.as_raw_fd(), libc::FIONREAD),
            received: received.then(|| self.unacknowledged() == 0),
        }
    }

    fn unacknowledged(&self) -> usize {
        queued_bytes(self.stream.as_raw_fd(), libc::TIOCOUTQ)
    }

    /// What the kernel counts for the bytes that wait, and the most that it takes.
    /// Reading them has no effect, where epoll or `poll(2)` would have one.
    fn send_memory(&self) -> (usize, usize) {
        // `SK_MEMINFO_SNDBUF`, `SK_MEMINFO_WMEM_QUEUED` and `SK_MEMINFO_VARS`, from
        // `linux/sock_diag.h`.
        const BUFFER_SIZE: usize = 3;
        const QUEUED: usize = 5;
        let mut memory = [0_u32; 9];
        let mut size = libc::socklen_t::try_from(size_of_val(&memory)).expect("a small size");
        // SAFETY: the kernel writes at most `size` bytes into `memory`, which outlives
        // the call.
        let status = unsafe {
            libc::getsockopt(
                self.stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_MEMINFO,
                memory.as_mut_ptr().cast(),
                &raw mut size,
            )
        };
        assert_eq!(status, 0, "{}", io::Error::last_os_error());
        let [queued, buffer] = [memory[QUEUED], memory[BUFFER_SIZE]];
        (queued as usize, buffer as usize)
    }

    /// Whether epoll would call the socket writable: `Socket::is_writable`, on what
    /// Linux counts.
    fn is_writable(&self) -> bool {
        let (queued, buffer) = self.send_memory();
        queued < buffer && buffer - queued >= queued / 2
    }

    fn unsent(&self) -> usize {
        queued_bytes(self.stream.as_raw_fd(), libc::SIOCOUTQNSD)
    }

    /// How many bytes the peer takes after the last one that it acknowledged.
    fn window(&self) -> usize {
        // `tcpi_snd_wnd`.
        const PEER_WINDOW: usize = 228 / size_of::<u32>();
        tcp_info(self.stream.as_raw_fd(), PEER_WINDOW) as usize
    }

    /// Write until the peer has no room left, so that what is written next stays in
    /// the socket until the peer receives. As long as there is room, Linux sends what
    /// waits, at once or after 200 ms: this depends on its version, and it makes the
    /// socket writable again.
    fn fill_peer(&mut self) -> io::Result<()> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let unsent = self.unsent();
            let on_the_way = self.unacknowledged().saturating_sub(unsent);
            let room = self.window().saturating_sub(on_the_way);
            if room == 0 && on_the_way == 0 {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "the peer is never full");
            if room > 0 && unsent == 0 {
                match self.stream.write(&vec![FILLING[0]; room]) {
                    Ok(_) => continue,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error),
                }
            }
            // What waits leaves first, and an acknowledgment may announce more room.
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Let the peer acknowledge now what it received. Linux may wait 40 ms for
    /// something else to send with it.
    fn acknowledge(&self) {
        if let Some(peer) = &self.peer {
            peer.set_quickack(true).expect("TCP_QUICKACK");
        }
    }

    fn peer(&mut self) -> &mut PeerSocket {
        self.peer.as_mut().expect("the peer is there")
    }
}

impl World for Real {
    type Stream = MioStream;

    fn stream(&mut self) -> &mut MioStream {
        &mut self.stream
    }

    fn register(&mut self, interest: Interest) -> io::Result<()> {
        self.network.register(&mut self.stream, TOKEN, interest)
    }

    fn deregister(&mut self) -> io::Result<()> {
        self.network.deregister(&mut self.stream)
    }

    fn epoll_wait(&mut self, expected: bool) -> Option<Ready> {
        let timeout = if expected { PATIENCE } else { Duration::ZERO };
        self.poll
            .poll(&mut self.events, Some(timeout))
            .expect("epoll_wait");
        self.events.iter().next().map(Ready::from)
    }

    fn crowd(&mut self) {
        self.fill_peer().expect("some room");
        while self.is_writable() {
            self.stream.write_all(&FILLING).expect("some room");
        }
    }

    fn fill(&mut self) -> ErrorKind {
        if let Err(error) = self.fill_peer() {
            return error.kind();
        }
        loop {
            if let Err(error) = self.stream.write(&FILLING) {
                return error.kind();
            }
        }
    }

    fn peer_sends(&mut self, bytes: &[u8]) {
        // It fails on a connection that the proxy reset. What arrived is compared
        // in any case, see `Facts`.
        let _ = self.peer().write_all(bytes);
    }

    fn peer_receives(&mut self) -> Vec<u8> {
        let mut received = Vec::new();
        let mut buf = [0; 4096];
        let deadline = Instant::now() + PATIENCE;
        loop {
            match self.peer().read(&mut buf) {
                Ok(0) => break,
                Ok(size) => received.extend(&buf[..size]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if self.unacknowledged() == 0 || Instant::now() > deadline {
                        break;
                    }
                    std::thread::yield_now();
                }
                Err(_) => break,
            }
        }
        received
    }

    fn peer_ends(&mut self) {
        // As for `peer_sends`.
        let _ = self.peer().shutdown(Shutdown::Write);
    }

    fn peer_closes(&mut self) {
        self.peer = None;
    }

    fn peer_resets(&mut self) {
        let peer = self.peer.take().expect("the peer is there");
        SockRef::from(&peer)
            .set_linger(Some(Duration::ZERO))
            .expect("SO_LINGER");
    }

    fn close(self) -> (Vec<u8>, Ending) {
        let Real { stream, peer, .. } = self;
        let mut peer = peer.expect("the peer is there");
        drop(stream);
        peer.set_nonblocking(false).expect("a peer that waits");
        peer.set_read_timeout(Some(PATIENCE)).expect("a timeout");
        let mut received = Vec::new();
        let ending = match peer.read_to_end(&mut received) {
            Ok(_) => Ending::Fin,
            Err(error) if error.kind() == ErrorKind::ConnectionReset => Ending::Reset,
            Err(error) => panic!("the stream has an end: {error}"),
        };
        (received, ending)
    }
}

/// The state of a connection of [`SimNetwork`], in the words of [`Facts`].
fn simulated_state(socket: &super::Socket) -> &'static str {
    match (socket.phase, socket.peer_ended, socket.send_ended) {
        (Phase::Connecting, _, _) => "connecting",
        (Phase::Closed, _, _) => "closed",
        (Phase::Established, false, false) => "open",
        (Phase::Established, true, false) => "the peer ended",
        (Phase::Established, false, true) => "the proxy ended",
        (Phase::Established, true, true) => "both ended",
    }
}

/// The state of a connection of the machine, in the same words.
fn state(stream: &MioStream) -> &'static str {
    match socket_snapshot(stream).expect("TCP_INFO").state {
        "SYN_SENT" => "connecting",
        "ESTABLISHED" => "open",
        "CLOSE_WAIT" => "the peer ended",
        "FIN_WAIT1" | "FIN_WAIT2" => "the proxy ended",
        "CLOSING" | "LAST_ACK" => "both ended",
        "CLOSE" | "TIME_WAIT" => "closed",
        other => other,
    }
}

/// The word `index` of `struct tcp_info`, from `linux/tcp.h`, of which `libc` does not
/// know the end.
fn tcp_info(fd: RawFd, index: usize) -> u32 {
    let mut info = [0_u32; 64];
    let mut size = libc::socklen_t::try_from(size_of_val(&info)).expect("a small size");
    // SAFETY: the kernel writes at most `size` bytes into `info`, which outlives the
    // call.
    let status = unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            info.as_mut_ptr().cast(),
            &raw mut size,
        )
    };
    assert_eq!(status, 0, "{}", io::Error::last_os_error());
    let written = size as usize / size_of::<u32>();
    assert!(index < written, "Linux 5.4 or later");
    info[index]
}

/// How many bytes wait in a queue of the socket: `FIONREAD` for what arrived,
/// `TIOCOUTQ` for what the peer did not acknowledge, the end of the stream included,
/// and `SIOCOUTQNSD` for the part of it that was never sent.
fn queued_bytes(fd: RawFd, queue: libc::Ioctl) -> usize {
    let mut bytes: libc::c_int = 0;
    // SAFETY: these requests write one `int`, and `bytes` outlives the call.
    let status = unsafe { libc::ioctl(fd, queue, &raw mut bytes) };
    assert_eq!(status, 0, "{}", io::Error::last_os_error());
    usize::try_from(bytes).expect("a queue has a size")
}

fn address(host: u8) -> SocketAddr {
    ([192, 0, 2, host], 1000).into()
}

/// The two worlds, and what is left of the peer.
pub struct Pair<M> {
    simulated: M,
    real: Real,
    /// The peer can still send.
    peer_sends: bool,
    /// The peer still has its socket.
    peer_holds: bool,
    /// What was done, for the message of a failure.
    steps: Vec<Step>,
    /// Numbers the bytes, so that no two neighbours are the same.
    next: u8,
}

impl<M: Model> Pair<M> {
    pub fn new(opening: Opening) -> Self {
        let connected = matches!(opening, Opening::Accepted | Opening::Dialed);
        let mut pair = Pair {
            simulated: M::open(opening),
            real: Real::new(opening),
            peer_sends: connected,
            peer_holds: connected,
            steps: Vec::new(),
            next: 0,
        };
        pair.settle();
        pair
    }

    /// Whether the peer is in a state to make this step.
    pub fn allows(&self, step: Step) -> bool {
        if self.simulated.differs(step) {
            return false;
        }
        match step {
            Step::PeerSends(_) | Step::PeerEnds => self.peer_sends,
            Step::PeerReceives | Step::PeerCloses | Step::PeerResets => self.peer_holds,
            Step::Fill => self.peer_holds,
            Step::Crowd => {
                let state = self.simulated.facts().state;
                self.peer_holds && (state == "open" || state == "the peer ended")
            }
            // The acknowledgments that come with what the peer sends may free a few
            // bytes of a full buffer, or not.
            Step::Write(_) => !self.simulated.is_full(),
            _ => true,
        }
    }

    /// Make the step in both worlds, and compare what they answer.
    pub fn step(&mut self, step: Step) -> Answer {
        self.steps.push(step);
        let size = match step {
            Step::Write(size) | Step::PeerSends(size) => size,
            _ => 0,
        };
        let bytes: Vec<u8> = (0..size)
            .map(|_| {
                self.next = self.next % 250 + 1;
                self.next
            })
            .collect();
        let simulated = self.simulated.step(step, &bytes, false);
        let expected = matches!(simulated, Answer::Event(Some(_)));
        let real = self.real.step(step, &bytes, expected);
        let clean = |answer: Answer| match answer {
            Answer::Bytes(mut bytes) => {
                bytes.retain(|byte| *byte != FILLING[0]);
                Answer::Bytes(bytes)
            }
            answer => answer,
        };
        let (simulated, real) = (clean(simulated), clean(real));
        assert_eq!(
            simulated, real,
            "simulated, then real, after {:?}",
            self.steps
        );

        match step {
            Step::PeerEnds => self.peer_sends = false,
            Step::PeerCloses | Step::PeerResets => {
                (self.peer_sends, self.peer_holds) = (false, false);
            }
            _ => {}
        }
        self.settle();
        if matches!(step, Step::Fill) {
            // Linux moved bytes to the peer while it filled up, and may have woken
            // the socket for the room this made. It is gone by now, but the
            // wake-up still brings an event if there is something else to tell.
            self.simulated.epoll_wait(false);
            self.real.epoll_wait(false);
        }
        simulated
    }

    /// Wait until the machine has done what the simulated kernel did at once. This
    /// also compares the two states.
    fn settle(&mut self) {
        self.simulated.settle();
        let expected = self.simulated.facts();
        let deadline = Instant::now() + PATIENCE;
        loop {
            let real = self.real.facts(expected.received.is_some());
            if real == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "simulated {expected:?}, real {real:?}, after {:?}",
                self.steps
            );
            self.real.acknowledge();
            std::thread::yield_now();
        }
    }

    /// The proxy closes its socket, and the peer sees the same end in both worlds.
    pub fn close(self) {
        // Once the connection is over, the peer knows its end already.
        if !self.peer_holds || self.simulated.facts().state == "closed" {
            return;
        }
        let steps = self.steps;
        let (mut simulated, how) = self.simulated.close();
        let (mut real, really) = self.real.close();
        simulated.retain(|byte| *byte != FILLING[0]);
        real.retain(|byte| *byte != FILLING[0]);
        assert_eq!(how, really, "the end that the peer sees, after {steps:?}");
        assert_eq!(simulated, real, "the last bytes, after {steps:?}");
    }
}

fn draw_interest(rng: &mut StdRng) -> Interest {
    match rng.random_range(0..4) {
        0 => Interest::READABLE,
        1 => Interest::WRITABLE,
        _ => Interest::READABLE | Interest::WRITABLE,
    }
}

fn draw(rng: &mut StdRng) -> Step {
    let sides = [Shutdown::Read, Shutdown::Write, Shutdown::Both];
    let size = rng.random_range(1..=600);
    match rng.random_range(0..100) {
        0..8 => Step::Register(draw_interest(rng)),
        8..10 => Step::Deregister,
        10..32 => Step::EpollWait,
        32..46 => Step::Read(size),
        46..50 => Step::Peek(size),
        50..60 => Step::Write(size),
        60..62 => Step::Crowd,
        62..64 => Step::Fill,
        64..67 => Step::Shutdown(*sides.choose(rng).expect("a side")),
        67..70 => Step::ConnectOutcome,
        70..72 => Step::Addresses,
        72..86 => Step::PeerSends(size),
        86..92 => Step::PeerReceives,
        92..95 => Step::PeerEnds,
        95..97 => Step::PeerCloses,
        _ => Step::PeerResets,
    }
}

/// Random steps on both kernels. The seeds are those of a sweep, and
/// `SOZU_NET_SIM_SEEDS` says how many.
pub fn compare_connections<M: Model>() {
    let count = env_usize("SOZU_NET_SIM_SEEDS").unwrap_or(400);
    for seed in campaign_seeds(seed_base(), count) {
        let mut rng = StdRng::seed_from_u64(seed);
        let opening = match rng.random_range(0..20) {
            0..10 => Opening::Accepted,
            10..17 => Opening::Dialed,
            17..19 => Opening::Refused,
            _ => Opening::Silent,
        };
        eprintln!("seed {seed}: {opening:?}");
        let mut pair = Pair::<M>::new(opening);
        // Most connections are watched from the start, as in the proxy.
        if rng.random_bool(0.7) {
            pair.step(Step::Register(draw_interest(&mut rng)));
        }
        for _ in 0..40 {
            let step = draw(&mut rng);
            if pair.allows(step) {
                pair.step(step);
            }
        }
        pair.close();
    }
}

/// On the loopback a connect has ended before anyone can wait for it. Here the
/// first `SYN` is dropped, and the answer comes to the one that Linux sends a second
/// later.
pub fn compare_late_connects<M: Model>() {
    let [mut accepted, mut refused] = [Opening::Silent; 2].map(|opening| {
        let mut pair = Pair::<M>::new(opening);
        pair.step(Step::Register(Interest::READABLE | Interest::WRITABLE));
        assert_eq!(pair.step(Step::EpollWait), Answer::Event(None));
        for step in [Step::Write(10), Step::Read(10)] {
            assert_eq!(pair.step(step), Answer::Failed(ErrorKind::WouldBlock));
        }
        pair
    });

    let queue = accepted.real.listener.as_ref().expect("the listener");
    queue.accept().expect("room for one more connection");
    accepted.simulated.answer_late(true);
    refused.real.listener = None;
    refused.simulated.answer_late(false);

    for pair in [&mut accepted, &mut refused] {
        pair.settle();
        let event = pair.step(Step::EpollWait);
        assert_ne!(event, Answer::Event(None), "the answer is an event");
    }
    assert_eq!(
        accepted.step(Step::ConnectOutcome),
        Answer::Established(true)
    );
    assert_eq!(
        refused.step(Step::ConnectOutcome),
        Answer::Failed(ErrorKind::ConnectionRefused)
    );
    for pair in [&mut accepted, &mut refused] {
        pair.step(Step::Write(10));
        pair.step(Step::Read(10));
    }
}

/// To SEE THIS RED: in `Kernel::send`, wake only when `arrived` was empty; in
/// `Socket::poll`, forget `no_room`; or in `Socket::read`, answer the error before
/// the bytes.
#[test]
fn a_connection_answers_like_one_of_linux() {
    compare_connections::<Simulated>();
}

#[test]
fn a_connect_that_ends_late_wakes_like_one_of_linux() {
    compare_late_connects::<Simulated>();
}

/// What the comparison counts on: nothing leaves a full connection before the peer
/// receives. Linux waits 200 ms before it sends the first part of a segment that the
/// peer has no room for.
///
/// To SEE THIS RED: do not call `fill_peer` in `Real::fill`.
#[test]
fn a_full_connection_stays_full() {
    for opening in [Opening::Accepted, Opening::Dialed] {
        let mut real = Real::new(opening);
        // A peer that received a large segment has room for more small ones.
        real.stream.write_all(&[1; 5000]).expect("some room");
        assert_eq!(real.fill(), ErrorKind::WouldBlock);
        let unsent = real.unsent();
        for wait in [0, 300] {
            real.peer_sends(&[1; 100]);
            std::thread::sleep(Duration::from_millis(wait));
            assert_eq!(real.unsent(), unsent, "{opening:?}, after {wait} ms");
        }
    }
}

/// Where Linux says that room is back, on what it counts itself: once a third of the
/// buffer is free, and once.
#[test]
fn linux_announces_room_once_a_third_is_free() {
    let mut real = Real::new(Opening::Accepted);
    real.register(Interest::WRITABLE).expect("a registration");
    real.fill();
    let _while_it_filled = real.epoll_wait(false);
    let mut announced = false;
    while real.unacknowledged() > 0 {
        let mut buf = [0; 512];
        let _ = real.peer().read(&mut buf);
        real.acknowledge();
        let before = real.is_writable();
        let event = real.epoll_wait(false);
        // Otherwise the acknowledgment came between the two.
        if before == real.is_writable() {
            assert_eq!(event.is_some(), before && !announced);
        }
        announced |= event.is_some();
    }
    assert!(
        announced,
        "the peer took everything, and room never came back"
    );
}
