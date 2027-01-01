//! The same steps on a UDP socket of [`SimNetwork`] and on one of the machine: what a read
//! gives, when epoll tells of it, and what the proxy hears when nobody listens.
//!
//! The socket is the one of a listener, which hears everybody, or the one of a flow, which
//! is connected to its backend. Two others speak to it: its peer, and a stranger. The proxy
//! may be two processes, which have the same socket when one gave it to the other.

use std::{
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as PeerSocket},
    os::fd::{AsFd as _, AsRawFd, RawFd},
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

use super::{PATIENCE, TOKEN, address, listener::of};
use crate::{campaign_seeds, env_usize, seed_base};

/// How many datagrams wait at a socket at most. They find room there, whatever their size.
const FEW: usize = 4;
/// What the queue of a real socket is asked to hold. Linux takes the most that it allows
/// (`net.core.rmem_max`), then twice as much: 416 KiB at least, for [`FEW`] times 65 KiB. A
/// socket that asks for nothing has half of this, which is not enough.
const ROOM: usize = 1 << 20;

/// Who speaks with the proxy: its peer, then the stranger.
const OTHERS: [usize; 2] = [0, 1];
const PEER: usize = 0;

/// The proxy does the first ones, and the first number says which of its two processes.
#[derive(Debug, Clone, Copy)]
enum Step {
    Register(usize),
    Reregister(usize, Interest),
    Deregister(usize),
    EpollWait(usize),
    /// It reads one datagram into a buffer of this size.
    Receive(usize, usize),
    /// It sends this many bytes to one of the others. A connected socket only sends to its
    /// peer.
    Send(usize, usize, usize),
    /// It gets the socket from the other process, which keeps it.
    Share(usize),
    /// It closes the socket, and the other process keeps it. Its epoll may still watch it.
    Close(usize),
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

    /// One of the processes, and its socket.
    fn proxy(
        &mut self,
        process: usize,
    ) -> (
        &Self::Network,
        &mut <Self::Network as UdpProbeNetwork>::Datagram,
    );
    fn share(&mut self, process: usize);
    /// The socket goes with the last process that has it.
    fn close(&mut self, process: usize);
    /// Where one of the others is.
    fn address(&self, other: usize) -> SocketAddr;
    fn is_connected(&self) -> bool;
    fn epoll_wait(&mut self, process: usize, expected: bool) -> Option<Ready>;
    /// Whether the datagram found a socket.
    fn sends(&mut self, other: usize, bytes: &[u8]) -> bool;
    fn receives(&mut self, other: usize, expected: usize) -> Vec<Vec<u8>>;
    fn closes(&mut self, other: usize);
    fn opens(&mut self, other: usize);
    /// Whether the proxy has something to read, and whether it was refused.
    fn facts(&self) -> [bool; 2];

    fn receive(&mut self, process: usize, size: usize) -> Answer {
        let mut buf = vec![0; size];
        let connected = self.is_connected();
        let (network, socket) = self.proxy(process);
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

    fn send(&mut self, process: usize, other: usize, bytes: &[u8]) -> Answer {
        let to = self.address(other);
        let connected = self.is_connected();
        let (network, socket) = self.proxy(process);
        let sent = match connected {
            true => UdpProbeNetwork::send(network, socket, bytes),
            false => network.send_to(socket, bytes, to),
        };
        answer(sent, Answer::Sent)
    }

    fn step(&mut self, step: Step, bytes: &[u8], expected: &Answer) -> Answer {
        let done = |outcome| answer(outcome, |()| Answer::Done);
        match step {
            Step::Register(process) => {
                let (network, socket) = self.proxy(process);
                done(network.register_datagram(socket, TOKEN))
            }
            Step::Reregister(process, interest) => {
                let (network, socket) = self.proxy(process);
                done(network.reregister_datagram(socket, TOKEN, interest))
            }
            Step::Deregister(process) => {
                let (network, socket) = self.proxy(process);
                done(network.deregister_datagram(socket))
            }
            Step::EpollWait(process) => {
                let expected = matches!(expected, Answer::Event(Some(_)));
                Answer::Event(self.epoll_wait(process, expected))
            }
            Step::Receive(process, size) => self.receive(process, size),
            Step::Send(process, other, _) => self.send(process, other, bytes),
            Step::Share(process) => {
                self.share(process);
                Answer::Done
            }
            Step::Close(process) => {
                self.close(process);
                Answer::Done
            }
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
    /// One for each process.
    networks: [SimNetwork; 2],
    sockets: [Option<SimUdp>; 2],
    local: SocketAddr,
    is_connected: bool,
    /// What each of the others received. `None` while its socket is closed.
    others: [Option<Vec<Vec<u8>>>; 2],
}

impl Simulated {
    fn new(is_connected: bool) -> Self {
        let network = SimNetwork::new(0, 0);
        let other = network.another_process();
        network.set_machine_address(address(LOCAL).ip());
        let socket = match is_connected {
            true => network.connect_datagram(address(2)).expect("a socket"),
            false => network
                .bind_datagram(address(LOCAL), None)
                .expect("a socket"),
        };
        Simulated {
            local: network.datagram_address(&socket).expect("its address"),
            networks: [network, other],
            sockets: [Some(socket), None],
            is_connected,
            others: OTHERS.map(|_| Some(Vec::new())),
        }
    }

    /// How many datagrams wait for the proxy.
    fn unread(&self) -> usize {
        self.networks[0].udp_sockets()[0].unread
    }

    /// How many wait for one of the others.
    fn unread_by(&self, other: usize) -> usize {
        self.others[other].as_ref().map_or(0, Vec::len)
    }

    /// What the proxy sent arrives at once.
    fn settle(&mut self) {
        for Datagram { from, to, payload } in self.networks[0].take_datagrams() {
            let mut others = OTHERS.into_iter();
            let other = others.find(|its| self.address(*its) == to);
            match &mut self.others[other.expect("one of the two")] {
                Some(received) => received.push(payload),
                None => self.networks[0].bring_refusal(from, to),
            }
        }
    }
}

impl World for Simulated {
    type Network = SimNetwork;

    fn proxy(&mut self, process: usize) -> (&SimNetwork, &mut SimUdp) {
        (&self.networks[process], of(&mut self.sockets, process))
    }

    fn share(&mut self, process: usize) {
        let socket = self.networks[process].share_udp(of(&mut self.sockets, 1 - process));
        self.sockets[process] = Some(socket);
    }

    fn close(&mut self, process: usize) {
        self.sockets[process] = None;
    }

    fn address(&self, other: usize) -> SocketAddr {
        address([2, 3][other])
    }

    fn is_connected(&self) -> bool {
        self.is_connected
    }

    fn epoll_wait(&mut self, process: usize, _expected: bool) -> Option<Ready> {
        let events = self.networks[process].epoll_wait();
        assert!(events.len() <= 1, "one socket has one event: {events:?}");
        events.first().map(|(_, ready)| *ready)
    }

    fn sends(&mut self, other: usize, bytes: &[u8]) -> bool {
        let arrival = self.networks[0].bring(Datagram {
            from: self.address(other),
            to: self.local,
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
        let view = &self.networks[0].udp_sockets()[0];
        [view.unread > 0, view.is_refused]
    }
}

struct Real {
    /// The epoll of each process.
    polls: [Poll; 2],
    networks: [MioNetwork; 2],
    events: Events,
    sockets: [Option<UdpSocket>; 2],
    local: SocketAddr,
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
    make_room(SockRef::from(&socket));
    socket
}

/// Give a socket the queue of [`ROOM`].
fn make_room(socket: SockRef) {
    let asked = socket.set_recv_buffer_size(ROOM);
    asked.expect("SO_RCVBUF");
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
        let polls = [(); 2].map(|()| Poll::new().expect("an epoll"));
        let networks = polls.each_ref().map(MioNetwork::of);
        let networks = networks.map(|network| network.expect("the same epoll"));
        let network = &networks[0];
        let others = [2, 3].map(|host| open(loopback(host)));
        let addresses = others.each_ref().map(|its| its.local_addr());
        let addresses = addresses.map(|its| its.expect("an address"));
        let socket = match is_connected {
            true => network.connect_datagram(addresses[PEER]).expect("a socket"),
            false => network
                .bind_datagram(loopback(LOCAL), None)
                .expect("a socket"),
        };
        make_room(SockRef::from(&socket));
        let real = Real {
            polls,
            events: Events::with_capacity(8),
            local: socket.local_addr().expect("its address"),
            networks,
            sockets: [Some(socket), None],
            is_connected,
            others: others.map(Some),
            addresses,
        };
        OTHERS.iter().for_each(|other| real.connect(*other));
        real
    }

    /// The others speak with the proxy only, so that they hear when it does not receive.
    fn connect(&self, other: usize) {
        let connected = self.other(other).connect(self.local);
        connected.expect("a UDP connect");
    }

    /// The socket, as long as a process has it.
    fn fd(&self) -> Option<RawFd> {
        self.sockets.iter().flatten().next().map(AsRawFd::as_raw_fd)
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

    fn proxy(&mut self, process: usize) -> (&MioNetwork, &mut UdpSocket) {
        (&self.networks[process], of(&mut self.sockets, process))
    }

    fn share(&mut self, process: usize) {
        let copy = of(&mut self.sockets, 1 - process)
            .as_fd()
            .try_clone_to_owned();
        let copy = PeerSocket::from(copy.expect("one more descriptor"));
        self.sockets[process] = Some(UdpSocket::from_std(copy));
    }

    fn close(&mut self, process: usize) {
        self.sockets[process] = None;
    }

    fn address(&self, other: usize) -> SocketAddr {
        self.addresses[other]
    }

    fn is_connected(&self) -> bool {
        self.is_connected
    }

    fn epoll_wait(&mut self, process: usize, expected: bool) -> Option<Ready> {
        let timeout = if expected { PATIENCE } else { Duration::ZERO };
        self.polls[process]
            .poll(&mut self.events, Some(timeout))
            .expect("epoll_wait");
        self.events.iter().next().map(Ready::from)
    }

    fn sends(&mut self, other: usize, bytes: &[u8]) -> bool {
        let queue = self.fd();
        let taken = || queue.map_or(0, received_memory);
        let before = taken();
        let from = SockRef::from(self.other(other));
        assert_eq!(from.send(bytes).expect("a datagram leaves"), bytes.len());
        wait_for(|| {
            let refused = from.take_error().expect("SO_ERROR");
            match refused.map(|error| error.kind()) {
                Some(ErrorKind::ConnectionRefused) => Some(false),
                Some(other) => panic!("{other} for a datagram"),
                None => (taken() > before).then_some(true),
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
        polled(self.fd().expect("a process has the socket"))
    }
}

struct Pair {
    simulated: Simulated,
    real: Real,
    /// Which processes have the socket.
    has_it: [bool; 2],
    /// Which epolls watch it. One goes on after its process closed the socket.
    watches: [bool; 2],
    is_open: [bool; 2],
    steps: Vec<Step>,
}

impl Pair {
    fn new(is_connected: bool) -> Self {
        Pair {
            simulated: Simulated::new(is_connected),
            real: Real::new(is_connected),
            has_it: [true, false],
            watches: [false; 2],
            is_open: [true; 2],
            steps: Vec::new(),
        }
    }

    fn allows(&self, step: Step) -> bool {
        match step {
            Step::Register(process)
            | Step::Reregister(process, _)
            | Step::Deregister(process)
            | Step::Receive(process, _) => self.has_it[process],
            Step::Send(process, other, _) => {
                self.has_it[process]
                    && (other == PEER || !self.simulated.is_connected)
                    && self.simulated.unread_by(other) < FEW
            }
            Step::Close(_) => self.has_it == [true; 2],
            // As for a listener: `Pair::allows` of `super::listener` says why.
            Step::Share(process) => !self.has_it[process] && !self.watches[process],
            Step::EpollWait(_) => true,
            Step::Sends(other, _) => self.is_open[other] && self.simulated.unread() < FEW,
            Step::Closes(other) | Step::Receives(other) => self.is_open[other],
            Step::Opens(other) => !self.is_open[other],
        }
    }

    /// Make the step in both worlds, and compare what they answer.
    fn step(&mut self, step: Step) -> Answer {
        self.steps.push(step);
        let first = self.steps.len();
        let bytes = match step {
            Step::Send(_, _, size) | Step::Sends(_, size) => size,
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
            Step::Register(process) => self.watches[process] = true,
            Step::Deregister(process) => self.watches[process] = false,
            Step::Share(process) => self.has_it[process] = true,
            Step::Close(process) => self.has_it[process] = false,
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

    /// Whoever has the socket closes it, and both worlds say so to the next datagram.
    fn close(mut self) {
        for process in (0..2).filter(|process| self.has_it[*process]) {
            self.simulated.close(process);
            self.real.close(process);
        }
        for other in OTHERS.into_iter().filter(|other| self.is_open[*other]) {
            let simulated = self.simulated.sends(other, b"too late");
            let real = self.real.sends(other, b"too late");
            assert_eq!([simulated, real], [false; 2], "after {:?}", self.steps);
        }
    }
}

fn draw(rng: &mut StdRng, processes: usize) -> Step {
    const BOTH: Interest = Interest::READABLE.add(Interest::WRITABLE);
    let process = rng.random_range(0..processes);
    let other = usize::from(rng.random_bool(0.3));
    let size = *[0, 1, 20, 1_000, 65_507]
        .choose(rng)
        .expect("one of the sizes");
    match rng.random_range(0..110) {
        0..6 => Step::Register(process),
        6..14 => {
            let is_both = rng.random_bool(0.5);
            Step::Reregister(process, if is_both { BOTH } else { Interest::READABLE })
        }
        14..16 => Step::Deregister(process),
        16..38 => Step::EpollWait(process),
        38..56 => {
            let size = [0, 10, 65_535].choose(rng).expect("one of the sizes");
            Step::Receive(process, *size)
        }
        56..58 => Step::Send(process, other, 65_508),
        58..70 => Step::Send(process, other, size),
        70..86 => Step::Sends(other, size),
        86..90 => Step::Receives(other),
        90..95 => Step::Closes(other),
        95..100 => Step::Opens(other),
        100..107 => Step::Share(process),
        _ => Step::Close(process),
    }
}

/// To SEE THIS RED: in `crates/runtime-moonpool/src/net/datagram.rs`, wake the reader only
/// when its queue was empty, wake the writer only once a write was refused, read what is in
/// the queue before a refusal, or give a connected socket what a stranger sends; in
/// `Kernel::wake_udp`, wake one process only; in `Kernel::close_udp`, unwatch the socket for
/// the process that closes it, or close it for all.
#[test]
fn a_udp_socket_answers_like_one_of_linux() {
    let count = env_usize("SOZU_NET_SIM_SEEDS").unwrap_or(400);
    for seed in campaign_seeds(seed_base(), count) {
        let mut rng = StdRng::seed_from_u64(seed);
        eprintln!("seed {seed}");
        let mut pair = Pair::new(rng.random_bool(0.6));
        if rng.random_bool(0.8) {
            pair.step(Step::Register(0));
        }
        let processes = rng.random_range(1..=2);
        for _ in 0..60 {
            let step = draw(&mut rng, processes);
            if pair.allows(step) {
                pair.step(step);
            }
        }
        pair.close();
    }
}

/// What comes first is kept, and nobody hears of the rest. How many datagrams make a full
/// queue is the only thing that differs.
#[test]
fn a_full_queue_loses_what_comes_last() {
    const SENT: usize = 200;
    let mut real = Real::new(false);
    let small = SockRef::from(&*of(&mut real.sockets, 0)).set_recv_buffer_size(1);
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
    let kept = read_all(&mut || real.receive(0, 100));
    let first: Vec<u8> = (0..kept.len()).map(|nth| nth as u8).collect();
    assert!(!kept.is_empty() && kept.len() < SENT, "{} kept", kept.len());
    assert_eq!(kept, first);

    let mut simulated = Simulated::new(false);
    simulated.networks[0].set_udp_queues(kept.len(), 1);
    let from: IpAddr = simulated.address(PEER).ip();
    let arrivals = (0..SENT).map(|nth| {
        simulated.networks[0].bring(Datagram {
            from: SocketAddr::new(from, simulated.address(PEER).port()),
            to: address(LOCAL),
            payload: vec![nth as u8; 100],
        })
    });
    let lost = arrivals.filter(|its| *its == Arrival::Lost).count();
    assert_eq!(lost, SENT - kept.len());
    assert_eq!(read_all(&mut || simulated.receive(0, 100)), kept);
}
