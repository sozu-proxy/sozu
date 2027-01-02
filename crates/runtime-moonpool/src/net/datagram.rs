//! The UDP sockets of a [`SimNetwork`], which answer like Linux's.
//!
//! As for a connection, nothing moves by itself. The harness takes what the proxy sent with
//! [`SimNetwork::take_datagrams`], and [`SimNetwork::bring`] is how one reaches the proxy.
//!
//! # Events
//!
//! - **What wakes the reader**: each datagram that found room in the queue of its socket.
//!   One read takes one datagram, and what does not fit in its buffer is lost. What stays
//!   in the queue wakes nobody again.
//! - **What wakes the writer**: each datagram that leaves, as long as less than half of the
//!   send buffer is taken. A connection says so only to somebody who met a full buffer, a
//!   UDP socket says it every time.
//! - **What a refusal does**: the machine that nobody listens on answers with an ICMP
//!   message. The next call on a connected socket fails for it, before it gives what is in
//!   the queue, and epoll tells of it at once. A socket that is not connected never hears
//!   of it.
//!
//! `crates/testing/sim/src/linux/datagram.rs` compares every answer and every event with
//! those of a real socket. What it cannot compare is how many datagrams a queue holds:
//! Linux counts the bytes of its own structures, and here [`SimNetwork::set_udp_queues`]
//! says how many there are.
//!
//! # Several processes
//!
//! Two sockets may share an address, as `SO_REUSEPORT` lets those of Sōzu do, and
//! [`SimNetwork::bring`] says which one a datagram meets. One socket can also be in several
//! processes ([`SimNetwork::share_udp`]), as a listener: each of their epolls tells of a
//! datagram, and the first process that reads has it.
//!
//! # What is left out
//!
//! Broadcast and multicast, a refusal other than that of a port, and a socket of IPv6 that
//! hears IPv4.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use sozu_command_lib::ready::Ready;
use sozu_proto::{
    Interest, Token,
    socket::ServerBindError,
    udp::{UdpNetwork, UdpProbeNetwork},
};

use super::{Kernel, Mask, ProcessId, SimNetwork, Source, Wake, Watch};

/// One datagram, on its way from an address to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Datagram {
    pub from: SocketAddr,
    pub to: SocketAddr,
    pub payload: Vec<u8>,
}

/// What became of a datagram that reached the machine of the proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// It waits in the queue of a socket.
    Queued,
    /// The queue was full. Nobody hears of it.
    Lost,
    /// No socket receives what this peer sends there. The kernel says so to the sender,
    /// which [`SimNetwork::bring_refusal`] does on the other machine.
    Refused,
}

/// What a harness can see of a UDP socket that is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UdpView {
    pub local: SocketAddr,
    /// The only one it exchanges datagrams with, when it is connected.
    pub peer: Option<SocketAddr>,
    /// The token that its events come under for the process that looks, when it
    /// registered it.
    pub token: Option<Token>,
    /// How many datagrams wait for the proxy to read them.
    pub unread: usize,
    /// How many found the queue full.
    pub lost: usize,
    /// How many the proxy sent, and are still there.
    pub unsent: usize,
    /// The refusal that no call told the proxy yet.
    pub is_refused: bool,
}

/// One UDP socket, numbered in the order they open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct UdpId(usize);

/// The UDP part of the kernel.
pub(super) struct Udp {
    pub(super) sockets: BTreeMap<UdpId, UdpSocket>,
    /// How many were open since the start.
    opened: usize,
    /// What the proxy sent, in order, and nobody carried yet.
    leaving: VecDeque<(UdpId, Datagram)>,
    /// How many datagrams the queues of a socket hold.
    receive_queue: usize,
    send_queue: usize,
    /// The addresses that a socket sends from when it was bound to none.
    ipv4: Ipv4Addr,
    ipv6: Ipv6Addr,
}

pub(super) struct UdpSocket {
    /// The processes that have it. It is closed with the last one.
    pub(super) holders: BTreeSet<ProcessId>,
    local: SocketAddr,
    peer: Option<SocketAddr>,
    /// What the epoll of each process watches it for. An epoll goes on when its process
    /// closes the socket and another one still has it.
    pub(super) watches: BTreeMap<ProcessId, Watch>,
    arrived: VecDeque<Datagram>,
    lost: usize,
    unsent: usize,
    /// `SO_ERROR`, which is only ever the refusal of the peer.
    is_refused: bool,
}

/// How many datagrams of a few bytes the default buffers of Linux hold, more or less.
const QUEUE: usize = 256;

/// The first of the ports that the kernel chooses itself (`ip_local_port_range`), and how
/// many there are.
const FIRST_PORT: u16 = 32_768;
const PORTS: usize = 28_232;

/// What fits in an IP packet behind its header and the one of UDP. The length that IPv6
/// announces does not count its own header.
const MAX_PAYLOAD_OF_IPV4: usize = 65_535 - 20 - 8;
const MAX_PAYLOAD_OF_IPV6: usize = 65_535 - 8;

/// `EDESTADDRREQ` and `EMSGSIZE`: [`ErrorKind`] has no name for them.
const NO_DESTINATION: i32 = 89;
const MESSAGE_TOO_LONG: i32 = 90;

/// What the harness does to the UDP sockets.
impl SimNetwork {
    /// How many datagrams the queues of each socket hold from now on, one for those that
    /// the proxy did not read, and one for those that did not leave.
    pub fn set_udp_queues(&self, receive: usize, send: usize) {
        let udp = &mut self.kernel.borrow_mut().udp;
        (udp.receive_queue, udp.send_queue) = (receive, send);
    }

    /// The address of the machine, which the datagrams of a socket that is bound to none
    /// come from.
    pub fn set_machine_address(&self, address: IpAddr) {
        let udp = &mut self.kernel.borrow_mut().udp;
        match address {
            IpAddr::V4(address) => udp.ipv4 = address,
            IpAddr::V6(address) => udp.ipv6 = address,
        }
    }

    /// Every UDP socket that is open, the oldest first.
    pub fn udp_sockets(&self) -> Vec<UdpView> {
        let kernel = self.kernel.borrow();
        let sockets = kernel.udp.sockets.values();
        sockets.map(|its| its.view(self.process)).collect()
    }

    /// Give this process a descriptor of `socket`, whichever process has it, as
    /// [`Self::share`] does for a listener. They have one queue, and any of them can read it.
    pub fn share_udp(&self, socket: &SimUdp) -> SimUdp {
        let mut kernel = self.kernel.borrow_mut();
        let is_new = kernel.udp.socket(socket.id).holders.insert(self.process);
        assert!(is_new, "the process has {socket:?} already");
        drop(kernel);
        SimUdp {
            network: self.clone(),
            id: socket.id,
        }
    }

    /// A datagram reaches the machine. A connected socket has what its peer sends to its
    /// port, and one that is bound to the address has the rest. When several share the
    /// address, the port of the sender says which one it meets, as for a client that
    /// [connects](Self::connect).
    pub fn bring(&self, datagram: Datagram) -> Arrival {
        let mut kernel = self.kernel.borrow_mut();
        let Some(id) = kernel.udp.receiver(datagram.from, datagram.to) else {
            return Arrival::Refused;
        };
        let room = kernel.udp.receive_queue;
        let socket = kernel.udp.socket(id);
        if socket.arrived.len() >= room {
            socket.lost += 1;
            return Arrival::Lost;
        }
        socket.arrived.push_back(datagram);
        kernel.wake_udp(id, Wake::Readable);
        Arrival::Queued
    }

    /// The machine at `to` says that nobody receives there what came from `from`, an
    /// address of this machine.
    pub fn bring_refusal(&self, from: SocketAddr, to: SocketAddr) {
        let mut kernel = self.kernel.borrow_mut();
        let Some(id) = kernel.udp.receiver(to, from) else {
            return;
        };
        let socket = kernel.udp.socket(id);
        if socket.peer.is_some() {
            socket.is_refused = true;
            kernel.wake_udp(id, Wake::State);
        }
    }

    /// Have `socket`, which is bound, exchange datagrams with `peer` only. The proxy never
    /// does it, a peer of its may.
    ///
    /// # Panics
    ///
    /// When datagrams wait in its queue: Linux leaves them there, whoever sent them.
    pub fn connect_udp(&self, socket: &SimUdp, peer: SocketAddr) {
        let mut kernel = self.kernel.borrow_mut();
        let machine = kernel.udp.machine(peer);
        let socket = kernel.udp.socket(socket.id);
        assert!(
            socket.arrived.is_empty(),
            "the socket at {} has datagrams of others",
            socket.local
        );
        if socket.local.ip().is_unspecified() {
            socket.local.set_ip(machine);
        }
        socket.peer = Some(peer);
    }

    /// Take what the proxy sent, in order. It leaves room behind it. A socket may be closed
    /// since.
    pub fn take_datagrams(&self) -> Vec<Datagram> {
        let mut kernel = self.kernel.borrow_mut();
        let mut left = Vec::new();
        while let Some((id, datagram)) = kernel.udp.leaving.pop_front() {
            left.push(datagram);
            let send_queue = kernel.udp.send_queue;
            if let Some(socket) = kernel.udp.sockets.get_mut(&id) {
                socket.unsent -= 1;
                if socket.is_writable(send_queue) {
                    kernel.wake_udp(id, Wake::Writable);
                }
            }
        }
        left
    }

    /// Open a socket at `local`, whose port may be 0.
    fn open_udp(&self, local: SocketAddr, peer: Option<SocketAddr>) -> SimUdp {
        let mut kernel = self.kernel.borrow_mut();
        let id = kernel.udp.open(local, peer, self.process);
        kernel.check_invariants();
        drop(kernel);
        SimUdp {
            network: self.clone(),
            id,
        }
    }

    /// The event of a datagram socket is wanted from now on, and epoll looks at once
    /// (`ep_insert`, `ep_modify`).
    fn watch_udp(&self, kernel: &mut Kernel, id: UdpId, watch: Watch) {
        kernel.udp.socket(id).watches.insert(self.process, watch);
        if kernel.udp_event(id, self.process).is_some() {
            kernel.tell(self.process, Source::Udp(id));
        }
    }

    /// Whether the epoll of this process watches a datagram socket.
    fn watches_udp(&self, kernel: &mut Kernel, id: UdpId) -> bool {
        kernel.udp.socket(id).watches.contains_key(&self.process)
    }
}

/// A UDP socket of a [`SimNetwork`], as the proxy holds it. Dropping it closes it, as
/// `close(2)` does, unless another process has it too ([`SimNetwork::share_udp`]). What it
/// sent leaves all the same.
pub struct SimUdp {
    network: SimNetwork,
    id: UdpId,
}

impl fmt::Debug for SimUdp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UDP socket {}", self.id.0)
    }
}

impl Drop for SimUdp {
    fn drop(&mut self) {
        // As for a `SimStream`.
        let Ok(mut kernel) = self.network.kernel.try_borrow_mut() else {
            return;
        };
        kernel.close_udp(self.id, self.network.process);
        kernel.check_invariants();
    }
}

impl UdpProbeNetwork for SimNetwork {
    type Datagram = SimUdp;

    fn connect_datagram(&self, address: SocketAddr) -> io::Result<SimUdp> {
        let mut kernel = self.call();
        if let Some(error) = kernel.failing_dials.get(&address).copied() {
            kernel.failed_dials.push(address);
            return Err(error.into());
        }
        let local = SocketAddr::new(kernel.udp.machine(address), 0);
        drop(kernel);
        Ok(self.open_udp(local, Some(address)))
    }

    fn register_datagram(&self, socket: &mut SimUdp, token: Token) -> io::Result<()> {
        let mut kernel = self.call();
        if let Some(error) = kernel.failing_registration.take() {
            return Err(error.into());
        }
        if self.watches_udp(&mut kernel, socket.id) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let interest = Interest::READABLE;
        self.watch_udp(&mut kernel, socket.id, Watch { token, interest });
        Ok(())
    }

    fn deregister_datagram(&self, socket: &mut SimUdp) -> io::Result<()> {
        match self.call().unwatch_udp(socket.id, self.process) {
            Some(_) => Ok(()),
            None => Err(ErrorKind::NotFound.into()),
        }
    }

    fn send(&self, socket: &SimUdp, payload: &[u8]) -> io::Result<usize> {
        let mut kernel = self.call();
        let peer = kernel.udp.socket(socket.id).peer;
        let peer = peer.ok_or_else(|| io::Error::from_raw_os_error(NO_DESTINATION))?;
        kernel.udp.send(socket.id, peer, payload)
    }

    fn recv(&self, socket: &SimUdp, buffer: &mut [u8]) -> io::Result<usize> {
        self.recv_from(socket, buffer).map(|(size, _)| size)
    }
}

impl UdpNetwork for SimNetwork {
    fn bind_datagram(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<SimUdp, ServerBindError> {
        drop(self.call());
        match interface {
            Some(interface) => Err(ServerBindError::BindToDevice {
                address,
                interface: interface.to_owned(),
                error: ErrorKind::NotFound.into(),
            }),
            None => Ok(self.open_udp(address, None)),
        }
    }

    fn datagram_address(&self, socket: &SimUdp) -> io::Result<SocketAddr> {
        Ok(self.kernel.borrow_mut().udp.socket(socket.id).local)
    }

    fn reregister_datagram(
        &self,
        socket: &mut SimUdp,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        let mut kernel = self.call();
        if !self.watches_udp(&mut kernel, socket.id) {
            return Err(ErrorKind::NotFound.into());
        }
        self.watch_udp(&mut kernel, socket.id, Watch { token, interest });
        Ok(())
    }

    fn send_to(&self, socket: &SimUdp, payload: &[u8], address: SocketAddr) -> io::Result<usize> {
        self.call().udp.send(socket.id, address, payload)
    }

    fn recv_from(&self, socket: &SimUdp, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.call().udp.socket(socket.id).receive(buffer)
    }

    fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }
}

impl Kernel {
    /// Every epoll that watches a UDP socket hears that it changed: see [`Kernel::wake`].
    fn wake_udp(&mut self, id: UdpId, wake: Wake) {
        self.check_invariants();
        let watches = self.udp.socket(id).watches.iter();
        let asked = watches.filter(|(_, its)| wake.is_asked(its.interest));
        let asked: Vec<ProcessId> = asked.map(|(process, _)| *process).collect();
        for process in asked {
            self.tell(process, Source::Udp(id));
        }
    }

    /// What the epoll of `process` has to say about a UDP socket that it watches.
    pub(super) fn udp_event(&mut self, id: UdpId, process: ProcessId) -> Option<(Token, Ready)> {
        let send_queue = self.udp.send_queue;
        let socket = self.udp.socket(id);
        let watch = socket.watches.get(&process);
        let Watch { token, interest } = *watch.expect("epoll only looks at what it watches");
        let mask = socket.poll(send_queue).asked(interest);
        (!mask.is_empty()).then(|| (token, mask.into()))
    }

    /// The epoll of `process` forgets a UDP socket, and what it had to say about it.
    pub(super) fn unwatch_udp(&mut self, id: UdpId, process: ProcessId) -> Option<Watch> {
        self.forget(process, Source::Udp(id));
        self.udp.socket(id).watches.remove(&process)
    }

    /// A process closes a UDP socket. After [`SimNetwork::exit`] it has none.
    pub(super) fn close_udp(&mut self, id: UdpId, process: ProcessId) {
        let Some(socket) = self.udp.sockets.get_mut(&id) else {
            return;
        };
        if !socket.holders.remove(&process) || !socket.holders.is_empty() {
            return;
        }
        for process in (0..self.woken.len()).map(ProcessId) {
            self.unwatch_udp(id, process);
        }
        self.udp.sockets.remove(&id);
    }
}

impl Default for Udp {
    fn default() -> Self {
        Udp {
            sockets: BTreeMap::new(),
            opened: 0,
            leaving: VecDeque::new(),
            receive_queue: QUEUE,
            send_queue: QUEUE,
            ipv4: Ipv4Addr::LOCALHOST,
            ipv6: Ipv6Addr::LOCALHOST,
        }
    }
}

impl Udp {
    fn open(
        &mut self,
        mut local: SocketAddr,
        peer: Option<SocketAddr>,
        process: ProcessId,
    ) -> UdpId {
        if local.port() == 0 {
            local.set_port(self.free_port());
        }
        let id = UdpId(self.opened);
        self.opened += 1;
        self.sockets.insert(
            id,
            UdpSocket {
                holders: BTreeSet::from([process]),
                local,
                peer,
                watches: BTreeMap::new(),
                arrived: VecDeque::new(),
                lost: 0,
                unsent: 0,
                is_refused: false,
            },
        );
        id
    }

    /// The next port that no socket has.
    fn free_port(&self) -> u16 {
        let port = |nth: usize| FIRST_PORT + ((self.opened + nth) % PORTS) as u16;
        let is_free = |port: &u16| self.sockets.values().all(|its| its.local.port() != *port);
        let free = (0..PORTS).map(port).find(is_free);
        free.expect("a machine has fewer sockets than ports")
    }

    /// The address of the machine that somebody at `address` sees.
    fn machine(&self, address: SocketAddr) -> IpAddr {
        match address {
            SocketAddr::V4(_) => self.ipv4.into(),
            SocketAddr::V6(_) => self.ipv6.into(),
        }
    }

    /// A socket that is open.
    fn socket(&mut self, id: UdpId) -> &mut UdpSocket {
        let its = self.sockets.get_mut(&id);
        its.expect("a UDP socket stays until the proxy closes it")
    }

    /// Who receives what `from` sends to `to` (`__udp4_lib_lookup`).
    fn receiver(&self, from: SocketAddr, to: SocketAddr) -> Option<UdpId> {
        let score = |socket: &UdpSocket| match socket.peer {
            Some(peer) if (peer, socket.local) == (from, to) => Some(2),
            None if socket.local == to => Some(1),
            None if socket.is_wildcard_of(to) => Some(0),
            _ => None,
        };
        let scores = self.sockets.iter().map(|(id, its)| (*id, score(its)));
        let best = scores.clone().filter_map(|(_, score)| score).max()?;
        let there: Vec<UdpId> = scores
            .filter(|(_, score)| *score == Some(best))
            .map(|(id, _)| id)
            .collect();
        Some(there[usize::from(from.port()) % there.len()])
    }

    /// `udp_sendmsg`.
    fn send(&mut self, id: UdpId, to: SocketAddr, payload: &[u8]) -> io::Result<usize> {
        let most = match to {
            SocketAddr::V4(_) => MAX_PAYLOAD_OF_IPV4,
            SocketAddr::V6(_) => MAX_PAYLOAD_OF_IPV6,
        };
        if payload.len() > most {
            return Err(io::Error::from_raw_os_error(MESSAGE_TOO_LONG));
        }
        let (send_queue, machine) = (self.send_queue, self.machine(to));
        let socket = self.socket(id);
        if std::mem::take(&mut socket.is_refused) {
            return Err(ErrorKind::ConnectionRefused.into());
        }
        if socket.unsent >= send_queue {
            return Err(ErrorKind::WouldBlock.into());
        }
        socket.unsent += 1;
        let mut from = socket.local;
        if from.ip().is_unspecified() {
            from.set_ip(machine);
        }
        let size = payload.len();
        let payload = payload.to_owned();
        self.leaving.push_back((id, Datagram { from, to, payload }));
        Ok(size)
    }

    /// The sockets that the epoll of `process` watches, and their tokens.
    pub(super) fn watched_by(
        &self,
        process: ProcessId,
    ) -> impl Iterator<Item = (SocketAddr, Token)> {
        let its = self.sockets.values();
        its.filter_map(move |its| Some((its.local, its.watches.get(&process)?.token)))
    }

    pub(super) fn check_invariants(&self) {
        for (id, socket) in &self.sockets {
            let leaving = self.leaving.iter().filter(|(from, _)| from == id).count();
            debug_assert_eq!(socket.unsent, leaving, "{id:?} counts what it sent");
            debug_assert!(
                !socket.holders.is_empty(),
                "{id:?} is open, and no process has it"
            );
            debug_assert!(
                socket.peer.is_some() || !socket.is_refused,
                "only a connected socket hears of a refusal"
            );
            let is_for_it = |its: &Datagram| match socket.peer {
                Some(peer) => (its.from, its.to) == (peer, socket.local),
                None => its.to == socket.local || socket.is_wildcard_of(its.to),
            };
            debug_assert!(
                socket.arrived.iter().all(is_for_it),
                "{id:?} has the datagram of another socket"
            );
        }
    }
}

impl UdpSocket {
    /// Whether it receives what comes for `address`, and for all the others of the machine.
    fn is_wildcard_of(&self, address: SocketAddr) -> bool {
        self.local.ip().is_unspecified()
            && self.local.is_ipv4() == address.is_ipv4()
            && self.local.port() == address.port()
    }

    /// `sock_writeable`.
    fn is_writable(&self, send_queue: usize) -> bool {
        self.unsent * 2 < send_queue
    }

    /// `udp_poll`.
    fn poll(&self, send_queue: usize) -> Mask {
        Mask {
            readable: !self.arrived.is_empty(),
            writable: self.is_writable(send_queue),
            error: self.is_refused,
            ..Mask::default()
        }
    }

    /// `udp_recvmsg`: a refusal comes first, then one datagram for each call.
    fn receive(&mut self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        if std::mem::take(&mut self.is_refused) {
            return Err(ErrorKind::ConnectionRefused.into());
        }
        let Some(Datagram { from, payload, .. }) = self.arrived.pop_front() else {
            return Err(ErrorKind::WouldBlock.into());
        };
        let size = payload.len().min(buffer.len());
        buffer[..size].copy_from_slice(&payload[..size]);
        Ok((size, from))
    }

    fn view(&self, process: ProcessId) -> UdpView {
        UdpView {
            local: self.local,
            peer: self.peer,
            token: self.watches.get(&process).map(|watch| watch.token),
            unread: self.arrived.len(),
            lost: self.lost,
            unsent: self.unsent,
            is_refused: self.is_refused,
        }
    }
}
