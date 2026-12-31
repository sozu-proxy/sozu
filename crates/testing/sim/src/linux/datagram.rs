//! The same steps on a UDP socket of [`SimNetwork`] and on one of the machine: what a read
//! gives, when epoll tells of it, and what the proxy hears when nobody listens.
//!
//! The socket is the one of a listener, which hears everybody, or the one of a flow, which
//! is connected to its backend. Two others speak to it: its peer, and a stranger.

use std::{
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as PeerSocket},
    os::fd::{AsRawFd, RawFd},
    time::{Duration, Instant},
};

use mio::{Events, Poll, net::UdpSocket};
use rand::{RngExt, SeedableRng, rngs::StdRng, seq::IndexedRandom};
use socket2::SockRef;
use sozu_command_lib::ready::Ready;
use sozu_proto::{
    Interest,
    udp::{UdpNetwork, UdpProbeNetwork},
};
use sozu_runtime_mio::network::MioNetwork;
use sozu_runtime_moonpool::net::{Arrival, Datagram, SimNetwork, SimUdp};

use super::{PATIENCE, TOKEN, address};
use crate::{campaign_seeds, env_usize, seed_base};

/// Who speaks with the proxy: its peer, then the stranger.
const OTHERS: [usize; 2] = [0, 1];
const PEER: usize = 0;

#[derive(Debug, Clone, Copy)]
enum Step {
    Register,
    Reregister(Interest),
    Deregister,
    EpollWait,
    /// The proxy reads one datagram into a buffer of this size.
    Receive(usize),
    /// The proxy sends this many bytes to one of the others. A connected socket only sends
    /// to its peer.
    Send(usize, usize),
    /// One of the others sends this many bytes to the proxy.
    Sends(usize, usize),
    /// What one of the others received.
    Receives(usize),
    /// Its socket closes, or opens again.
    Closes(usize),
    Opens(usize),
}

#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Done,
    Failed(ErrorKind),
    Event(Option<Ready>),
    Received(usize, Vec<u8>),
    Sent(usize),
    /// Whether somebody receives there.
    Heard(bool),
    All(Vec<Vec<u8>>),
}

fn answer<T>(outcome: io::Result<T>, then: impl FnOnce(T) -> Answer) -> Answer {
    outcome.map_or_else(|error| Answer::Failed(error.kind()), then)
}

/// A machine whose proxy has one UDP socket. `expected`: the other world has something
/// there, so this one may wait for it.
trait World {
    type Network: UdpNetwork;

    fn proxy(
        &mut self,
    ) -> (
        &Self::Network,
        &mut <Self::Network as UdpProbeNetwork>::Datagram,
    );
    /// Where one of the others is.
    fn address(&self, other: usize) -> SocketAddr;
    fn is_connected(&self) -> bool;
    fn epoll_wait(&mut self, expected: bool) -> Option<Ready>;
    /// Whether the datagram found a socket.
    fn sends(&mut self, other: usize, bytes: &[u8]) -> bool;
    fn receives(&mut self, other: usize, expected: usize) -> Vec<Vec<u8>>;
    fn closes(&mut self, other: usize);
    fn opens(&mut self, other: usize);
    /// Whether the proxy has something to read, and whether it was refused.
    fn facts(&self) -> [bool; 2];

    fn receive(&mut self, size: usize) -> Answer {
        let mut buf = vec![0; size];
        let connected = self.is_connected();
        let (network, socket) = self.proxy();
        let received = match connected {
            true => network.recv(socket, &mut buf).map(|size| (size, None)),
            false => network
                .recv_from(socket, &mut buf)
                .map(|(size, from)| (size, Some(from))),
        };
        answer(received, |(size, from)| {
            let other = match from {
                Some(from) => OTHERS.into_iter().find(|its| self.address(*its) == from),
                None => Some(PEER),
            };
            Answer::Received(other.expect("one of the two"), buf[..size].to_vec())
        })
    }

    fn send(&mut self, other: usize, bytes: &[u8]) -> Answer {
        let to = self.address(other);
        let connected = self.is_connected();
        let (network, socket) = self.proxy();
        let sent = match connected {
            true => UdpProbeNetwork::send(network, socket, bytes),
            false => network.send_to(socket, bytes, to),
        };
        answer(sent, Answer::Sent)
    }

    fn step(&mut self, step: Step, bytes: &[u8], expected: &Answer) -> Answer {
        let done = |outcome| answer(outcome, |()| Answer::Done);
        match step {
            Step::Register => {
                let (network, socket) = self.proxy();
                done(network.register_datagram(socket, TOKEN))
            }
            Step::Reregister(interest) => {
                let (network, socket) = self.proxy();
                done(network.reregister_datagram(socket, TOKEN, interest))
            }
            Step::Deregister => {
                let (network, socket) = self.proxy();
                done(network.deregister_datagram(socket))
            }
            Step::EpollWait => {
                let expected = matches!(expected, Answer::Event(Some(_)));
                Answer::Event(self.epoll_wait(expected))
            }
            Step::Receive(size) => self.receive(size),
            Step::Send(other, _) => self.send(other, bytes),
            Step::Sends(other, _) => Answer::Heard(self.sends(other, bytes)),
            Step::Receives(other) => {
                let expected = match expected {
                    Answer::All(all) => all.len(),
                    _ => 0,
                };
                Answer::All(self.receives(other, expected))
            }
            Step::Closes(other) => {
                self.closes(other);
                Answer::Done
            }
            Step::Opens(other) => {
                self.opens(other);
                Answer::Done
            }
        }
    }
}

/// The addresses of the proxy and of the others in [`Simulated`].
const LOCAL: u8 = 1;

struct Simulated {
    network: SimNetwork,
    socket: SimUdp,
    is_connected: bool,
    /// What each of the others received. `None` while its socket is closed.
    others: [Option<Vec<Vec<u8>>>; 2],
}

impl Simulated {
    fn new(is_connected: bool) -> Self {
        let network = SimNetwork::new(0, 0);
        network.set_machine_address(address(LOCAL).ip());
        let socket = match is_connected {
            true => network.connect_datagram(address(2)).expect("a socket"),
            false => network
                .bind_datagram(address(LOCAL), None)
                .expect("a socket"),
        };
        Simulated {
            network,
            socket,
            is_connected,
            others: OTHERS.map(|_| Some(Vec::new())),
        }
    }

    /// What the proxy sent arrives at once.
    fn settle(&mut self) {
        for Datagram { from, to, payload } in self.network.take_datagrams() {
            let mut others = OTHERS.into_iter();
            let other = others.find(|its| self.address(*its) == to);
            match &mut self.others[other.expect("one of the two")] {
                Some(received) => received.push(payload),
                None => self.network.bring_refusal(from, to),
            }
        }
    }
}

impl World for Simulated {
    type Network = SimNetwork;

    fn proxy(&mut self) -> (&SimNetwork, &mut SimUdp) {
        (&self.network, &mut self.socket)
    }

    fn address(&self, other: usize) -> SocketAddr {
        address([2, 3][other])
    }

    fn is_connected(&self) -> bool {
        self.is_connected
    }

    fn epoll_wait(&mut self, _expected: bool) -> Option<Ready> {
        let events = self.network.epoll_wait();
        assert!(events.len() <= 1, "one socket has one event: {events:?}");
        events.first().map(|(_, ready)| *ready)
    }

    fn sends(&mut self, other: usize, bytes: &[u8]) -> bool {
        let to = self.network.datagram_address(&self.socket);
        let arrival = self.network.bring(Datagram {
            from: self.address(other),
            to: to.expect("its address"),
            payload: bytes.to_owned(),
        });
        assert_ne!(arrival, Arrival::Lost, "the queue has room for every step");
        arrival == Arrival::Queued
    }

    fn receives(&mut self, other: usize, _expected: usize) -> Vec<Vec<u8>> {
        let received = self.others[other].as_mut();
        std::mem::take(received.expect("its socket is open"))
    }

    fn closes(&mut self, other: usize) {
        self.others[other] = None;
    }

    fn opens(&mut self, other: usize) {
        self.others[other] = Some(Vec::new());
    }

    fn facts(&self) -> [bool; 2] {
        let view = &self.network.udp_sockets()[0];
        [view.unread > 0, view.is_refused]
    }
}

struct Real {
    poll: Poll,
    network: MioNetwork,
    events: Events,
    socket: UdpSocket,
    is_connected: bool,
    others: [Option<PeerSocket>; 2],
    addresses: [SocketAddr; 2],
}

/// An address of the loopback that no other process of the tests uses, so that a port that
/// is closed stays free.
fn loopback(host: u8) -> SocketAddr {
    let [_, _, high, low] = std::process::id().to_be_bytes();
    SocketAddr::from((Ipv4Addr::new(127, high | 1, low, host), 0))
}

fn open(address: SocketAddr) -> PeerSocket {
    let socket = PeerSocket::bind(address).expect("a free port");
    socket.set_nonblocking(true).expect("O_NONBLOCK");
    socket
}

/// What `poll(2)` says of the socket, without taking anything from it.
fn polled(fd: RawFd) -> [bool; 2] {
    let mut asked = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `asked` is one valid `pollfd`, and the call does not wait.
    let count = unsafe { libc::poll(&raw mut asked, 1, 0) };
    assert!(count >= 0, "{}", io::Error::last_os_error());
    [libc::POLLIN, libc::POLLERR].map(|flag| asked.revents & flag != 0)
}

/// How many bytes the receive queue of the socket takes from the kernel
/// (`SK_MEMINFO_RMEM_ALLOC`).
fn received_memory(fd: RawFd) -> u32 {
    let mut memory = [0_u32; 9];
    let mut size = libc::socklen_t::try_from(size_of_val(&memory)).expect("a small size");
    // SAFETY: the kernel writes at most `size` bytes, which `memory` has.
    let status = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_MEMINFO,
            memory.as_mut_ptr().cast(),
            &raw mut size,
        )
    };
    assert_eq!(status, 0, "{}", io::Error::last_os_error());
    memory[0]
}

impl Real {
    fn new(is_connected: bool) -> Self {
        let poll = Poll::new().expect("an epoll");
        let network = MioNetwork::of(&poll).expect("the same epoll");
        let others = [2, 3].map(|host| open(loopback(host)));
        let addresses = others.each_ref().map(|its| its.local_addr());
        let addresses = addresses.map(|its| its.expect("an address"));
        let socket = match is_connected {
            true => network.connect_datagram(addresses[PEER]).expect("a socket"),
            false => network
                .bind_datagram(loopback(LOCAL), None)
                .expect("a socket"),
        };
        let real = Real {
            poll,
            network,
            events: Events::with_capacity(8),
            socket,
            is_connected,
            others: others.map(Some),
            addresses,
        };
        OTHERS.iter().for_each(|other| real.connect(*other));
        real
    }

    /// The others speak with the proxy only, so that they hear when it does not receive.
    fn connect(&self, other: usize) {
        let proxy = self.socket.local_addr().expect("its address");
        let connected = self.other(other).connect(proxy);
        connected.expect("a UDP connect");
    }

    fn other(&self, other: usize) -> &PeerSocket {
        self.others[other].as_ref().expect("its socket is open")
    }
}

/// What `look` finds, as soon as it finds something. It has to, within [`PATIENCE`].
fn wait_for<T>(mut look: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < deadline, "the machine did not do it");
        std::thread::yield_now();
    }
}

impl World for Real {
    type Network = MioNetwork;

    fn proxy(&mut self) -> (&MioNetwork, &mut UdpSocket) {
        (&self.network, &mut self.socket)
    }

    fn address(&self, other: usize) -> SocketAddr {
        self.addresses[other]
    }

    fn is_connected(&self) -> bool {
        self.is_connected
    }

    fn epoll_wait(&mut self, expected: bool) -> Option<Ready> {
        let timeout = if expected { PATIENCE } else { Duration::ZERO };
        self.poll
            .poll(&mut self.events, Some(timeout))
            .expect("epoll_wait");
        self.events.iter().next().map(Ready::from)
    }

    fn sends(&mut self, other: usize, bytes: &[u8]) -> bool {
        let fd = self.socket.as_raw_fd();
        let before = received_memory(fd);
        let from = SockRef::from(self.other(other));
        assert_eq!(from.send(bytes).expect("a datagram leaves"), bytes.len());
        wait_for(|| {
            let refused = from.take_error().expect("SO_ERROR");
            match refused.map(|error| error.kind()) {
                Some(ErrorKind::ConnectionRefused) => Some(false),
                Some(other) => panic!("{other} for a datagram"),
                None => (received_memory(fd) > before).then_some(true),
            }
        })
    }

    fn receives(&mut self, other: usize, expected: usize) -> Vec<Vec<u8>> {
        let mut all = Vec::new();
        let mut buf = vec![0; 65_536];
        let mut take = |all: &mut Vec<Vec<u8>>| match self.other(other).recv(&mut buf) {
            Ok(size) => all.push(buf[..size].to_vec()),
            Err(error) => assert_eq!(error.kind(), ErrorKind::WouldBlock),
        };
        wait_for(|| {
            take(&mut all);
            (all.len() >= expected).then_some(())
        });
        // And nothing more.
        take(&mut all);
        all
    }

    fn closes(&mut self, other: usize) {
        self.others[other] = None;
    }

    fn opens(&mut self, other: usize) {
        self.others[other] = Some(open(self.addresses[other]));
        self.connect(other);
    }

    fn facts(&self) -> [bool; 2] {
        polled(self.socket.as_raw_fd())
    }
}

struct Pair {
    simulated: Simulated,
    real: Real,
    is_open: [bool; 2],
    steps: Vec<Step>,
}

impl Pair {
    fn new(is_connected: bool) -> Self {
        Pair {
            simulated: Simulated::new(is_connected),
            real: Real::new(is_connected),
            is_open: [true; 2],
            steps: Vec::new(),
        }
    }

    fn allows(&self, step: Step) -> bool {
        match step {
            Step::Send(other, _) => other == PEER || !self.simulated.is_connected,
            Step::Sends(other, _) | Step::Closes(other) | Step::Receives(other) => {
                self.is_open[other]
            }
            Step::Opens(other) => !self.is_open[other],
            _ => true,
        }
    }

    /// Make the step in both worlds, and compare what they answer.
    fn step(&mut self, step: Step) -> Answer {
        self.steps.push(step);
        let first = self.steps.len();
        let bytes = match step {
            Step::Send(_, size) | Step::Sends(_, size) => size,
            _ => 0,
        };
        let bytes: Vec<u8> = (first..first + bytes)
            .map(|its| (its % 251) as u8)
            .collect();
        let simulated = self.simulated.step(step, &bytes, &Answer::Done);
        let real = self.real.step(step, &bytes, &simulated);
        let steps = &self.steps;
        assert_eq!(simulated, real, "simulated, then real, after {steps:?}");
        match step {
            Step::Closes(other) => self.is_open[other] = false,
            Step::Opens(other) => self.is_open[other] = true,
            _ => {}
        }
        self.simulated.settle();
        let expected = self.simulated.facts();
        let deadline = Instant::now() + PATIENCE;
        while self.real.facts() != expected {
            let real = self.real.facts();
            assert!(
                Instant::now() < deadline,
                "simulated {expected:?}, real {real:?}, after {steps:?}"
            );
            std::thread::yield_now();
        }
        simulated
    }
}

fn draw(rng: &mut StdRng) -> Step {
    const BOTH: Interest = Interest::READABLE.add(Interest::WRITABLE);
    let other = usize::from(rng.random_bool(0.3));
    let size = *[0, 1, 20, 1_000, 65_507]
        .choose(rng)
        .expect("one of the sizes");
    match rng.random_range(0..100) {
        0..6 => Step::Register,
        6..14 => Step::Reregister(if rng.random_bool(0.5) {
            BOTH
        } else {
            Interest::READABLE
        }),
        14..16 => Step::Deregister,
        16..38 => Step::EpollWait,
        38..56 => Step::Receive(*[0, 10, 65_535].choose(rng).expect("one of the sizes")),
        56..58 => Step::Send(other, 65_508),
        58..70 => Step::Send(other, size),
        70..86 => Step::Sends(other, size),
        86..90 => Step::Receives(other),
        90..95 => Step::Closes(other),
        _ => Step::Opens(other),
    }
}

/// To SEE THIS RED: in `crates/runtime-moonpool/src/net/datagram.rs`, wake the reader only
/// when its queue was empty, wake the writer only once a write was refused, read what is in
/// the queue before a refusal, or give a connected socket what a stranger sends.
#[test]
fn a_udp_socket_answers_like_one_of_linux() {
    let count = env_usize("SOZU_NET_SIM_SEEDS").unwrap_or(400);
    for seed in campaign_seeds(seed_base(), count) {
        let mut rng = StdRng::seed_from_u64(seed);
        eprintln!("seed {seed}");
        let mut pair = Pair::new(rng.random_bool(0.6));
        if rng.random_bool(0.8) {
            pair.step(Step::Register);
        }
        for _ in 0..60 {
            let step = draw(&mut rng);
            if pair.allows(step) {
                pair.step(step);
            }
        }
    }
}

/// What comes first is kept, and nobody hears of the rest. How many datagrams make a full
/// queue is the only thing that differs.
#[test]
fn a_full_queue_loses_what_comes_last() {
    const SENT: usize = 200;
    let mut real = Real::new(false);
    let small = SockRef::from(&real.socket).set_recv_buffer_size(1);
    small.expect("SO_RCVBUF");
    for nth in 0..SENT {
        let sent = real.other(PEER).send(&[nth as u8; 100]);
        assert_eq!(sent.expect("a datagram leaves"), 100);
    }
    let read_all = |world: &mut dyn FnMut() -> Answer| {
        let mut read = Vec::new();
        while let Answer::Received(PEER, bytes) = world() {
            read.push(bytes[0]);
        }
        read
    };
    let kept = read_all(&mut || real.receive(100));
    let first: Vec<u8> = (0..kept.len()).map(|nth| nth as u8).collect();
    assert!(!kept.is_empty() && kept.len() < SENT, "{} kept", kept.len());
    assert_eq!(kept, first);

    let mut simulated = Simulated::new(false);
    simulated.network.set_udp_queues(kept.len(), 1);
    let from: IpAddr = simulated.address(PEER).ip();
    let arrivals = (0..SENT).map(|nth| {
        simulated.network.bring(Datagram {
            from: SocketAddr::new(from, simulated.address(PEER).port()),
            to: address(LOCAL),
            payload: vec![nth as u8; 100],
        })
    });
    let lost = arrivals.filter(|its| *its == Arrival::Lost).count();
    assert_eq!(lost, SENT - kept.len());
    assert_eq!(read_all(&mut || simulated.receive(100)), kept);
}
