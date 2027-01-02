//! The network of the workers.
//!
//! A listening socket is one of the kernel: it goes from a process to another one as in
//! production (`ScmSocket`), and Linux says how long it lives. Nobody connects to it, nor
//! writes to it. It has a double in a network held in memory ([`SimNetwork`]), where the
//! visitors and the letters come. That one is open as long as a process has the socket: a
//! worker, the main process, or a message between them that nobody has read ([`Street`]).

use std::{
    cell::RefCell,
    collections::BTreeMap,
    fmt,
    io::{self, ErrorKind},
    net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    rc::Rc,
    time::Instant,
};

use sozu_command_lib::{
    listener_key::ListenerKey,
    proto::command::{ListenerType, request::RequestType},
    ready::Ready,
    state::ConfigState,
};
use sozu_proto::{
    Interest, Token, clock,
    runtime::WorkerNetwork,
    socket::ServerBindError,
    transport::Network,
    turn::AfterTurn,
    udp::{UdpNetwork, UdpProbeNetwork},
};
use sozu_runtime_moonpool::net::{Datagram, SimListener, SimNetwork, SimStream, SimUdp, UdpView};

use crate::{
    files::LETTERS,
    letters::{MAILBOX, Turn},
    objects::listener_of,
    secured,
    traffic::Street,
    worker::identity,
};

/// The sockets that a worker listens on, by what the kernel calls them, each with its
/// listener when the worker opened it.
pub type Open = Rc<RefCell<BTreeMap<u64, Option<ListenerKey>>>>;

/// The network of one worker.
#[derive(Clone)]
pub struct Doors {
    pub sim: SimNetwork,
    pub open: Open,
    pub street: Rc<RefCell<Street>>,
    /// The number of its process.
    pub worker: u32,
}

/// A listening socket of a worker.
pub struct Socket {
    socket: OwnedFd,
    open: Open,
    street: Rc<RefCell<Street>>,
}

impl fmt::Debug for Socket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.socket)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let socket = identity(&self.socket);
        self.open.borrow_mut().remove(&socket);
        self.street.borrow_mut().is_let_go(socket);
    }
}

/// One where clients connect, with its double.
#[derive(Debug)]
pub struct Door {
    socket: Socket,
    double: SimListener,
}

/// A UDP socket.
#[derive(Debug)]
pub struct Mailbox {
    /// The one of the kernel, for a worker that listens on it.
    socket: Option<Socket>,
    /// Nobody writes to the listeners of a crowd.
    double: Option<SimUdp>,
}

impl Mailbox {
    fn double(&self) -> &SimUdp {
        let double = self.double.as_ref();
        double.expect("one through which somebody writes")
    }
}

/// Where a listener is on this machine, which does not have the interface of a crowd.
fn place(address: SocketAddr, interface: Option<&str>) -> SocketAddr {
    match interface {
        Some(_) => (Ipv4Addr::LOCALHOST, 0).into(),
        None => address,
    }
}

fn key(address: SocketAddr, interface: Option<&str>) -> Option<ListenerKey> {
    Some(ListenerKey {
        address,
        interface: interface.map(str::to_owned),
    })
}

impl Doors {
    pub fn new(street: &Rc<RefCell<Street>>, worker: u32) -> Self {
        Doors {
            sim: street.borrow().another_process(),
            open: Open::default(),
            street: Rc::clone(street),
            worker,
        }
    }

    /// The worker starts with the configuration `state`.
    pub fn starts_with(&self, state: &ConfigState) {
        let mut street = self.street.borrow_mut();
        street.is_told_what_to_show(self.worker, secured::given(state));
    }

    /// The worker begins a turn. Returns what happened to its sockets since the last one.
    pub fn begins_a_turn(&self) -> Vec<(Token, Ready)> {
        self.street.borrow_mut().begins_a_turn(self.worker);
        self.sim.epoll_wait()
    }

    /// The worker ended a turn with the configuration `state`, and does what `after` says. It
    /// has heard all that was sent by `heard_until`. The world around goes on, in `haste` or
    /// not ([`Street::moves`]).
    pub fn ends_a_turn(
        &self,
        state: &ConfigState,
        after: AfterTurn,
        heard_until: Instant,
        haste: bool,
    ) {
        let mut street = self.street.borrow_mut();
        street.is_served(&Turn {
            worker: self.worker,
            network: &self.sim,
            state,
            now: clock::now(),
            heard_until,
        });
        match after {
            AfterTurn::Wait => {
                street.keeps_nobody(self.worker, &self.sim, state, clock::now());
            }
            AfterTurn::Stop => street.leaves_nothing(self.worker, &self.sim),
        }
        street.moves(self.worker, clock::now(), haste);
    }

    /// The worker, whose configuration is `state`, is about to do `order`.
    pub fn is_told(&self, order: &RequestType, state: &ConfigState) {
        let mut street = self.street.borrow_mut();
        let present = secured::changed(street.shown_by(self.worker), order, state);
        match order {
            RequestType::SoftStop(_) => street.is_told_to_leave(self.worker, clock::now()),
            RequestType::HardStop(_) => street.is_told_to_stop(self.worker),
            RequestType::RemoveCluster(cluster) => {
                street.is_told_to_forget(self.worker, cluster);
            }
            RequestType::RemoveListener(listener) => {
                street.is_told_to_remove(self.worker, listener.address.into(), state);
            }
            _ => {}
        }
        if self.ends_flows(order) {
            street.is_told_to_end_flows(self.worker);
        }
        street.is_told_what_to_show(self.worker, present);
    }

    /// Whether `order` ends the flows of the worker. One that gave its sockets away has none to
    /// close, and keeps its flows.
    fn ends_flows(&self, order: &RequestType) -> bool {
        let listener = ListenerKey::from(LETTERS);
        let is_about_it = listener_of(order) == Some((ListenerType::Udp.into(), listener));
        match order {
            RequestType::SoftStop(_) | RequestType::HardStop(_) => true,
            RequestType::RemoveListener(_) => is_about_it,
            RequestType::DeactivateListener(_) => is_about_it && self.mailbox().is_some(),
            _ => false,
        }
    }

    /// The socket where the worker reads letters, if it has one.
    pub fn mailbox(&self) -> Option<UdpView> {
        let sockets = self.sim.udp_sockets().into_iter();
        let mut its = sockets.filter(|socket| socket.token.is_some());
        its.find(|socket| socket.peer.is_none())
    }

    fn have(&self, socket: OwnedFd, key: Option<ListenerKey>) -> Socket {
        let its = identity(&socket);
        let known = self.open.borrow_mut().insert(its, key);
        assert!(known.is_none(), "the worker has a socket twice");
        self.street.borrow_mut().is_held(its);
        Socket {
            socket,
            open: Rc::clone(&self.open),
            street: Rc::clone(&self.street),
        }
    }

    /// # Safety
    ///
    /// As for [`WorkerNetwork::listener_from_fd`].
    unsafe fn given(&self, fd: RawFd) -> Socket {
        // SAFETY: the caller says that nothing else owns it.
        self.have(unsafe { OwnedFd::from_raw_fd(fd) }, None)
    }
}

impl Network for Doors {
    type Stream = SimStream;
    type Listener = Door;

    fn dial(&self, address: SocketAddr, unix_path: Option<&str>) -> io::Result<SimStream> {
        let stream = self.sim.dial(address, unix_path)?;
        self.street.borrow_mut().is_dialed(stream.id(), address);
        Ok(stream)
    }

    fn register(&self, stream: &mut SimStream, token: Token, interest: Interest) -> io::Result<()> {
        self.sim.register(stream, token, interest)
    }

    fn deregister(&self, stream: &mut SimStream) -> io::Result<()> {
        self.sim.deregister(stream)
    }

    fn listen(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<Door, ServerBindError> {
        let socket = TcpListener::bind(place(address, interface));
        let socket = OwnedFd::from(socket.map_err(ServerBindError::BindError)?);
        let double = self.sim.listen(address, None)?;
        self.street.borrow_mut().watch(&socket, &double);
        Ok(Door {
            socket: self.have(socket, key(address, interface)),
            double,
        })
    }

    fn set_listener_nodelay(&self, door: &Door) -> io::Result<()> {
        self.sim.set_listener_nodelay(&door.double)
    }

    fn register_listener(&self, door: &mut Door, token: Token) -> io::Result<()> {
        self.sim.register_listener(&mut door.double, token)
    }

    fn deregister_listener(&self, door: &mut Door) -> io::Result<()> {
        self.sim.deregister_listener(&mut door.double)
    }

    fn accept(&self, door: &Door) -> io::Result<(SimStream, SocketAddr)> {
        let (stream, peer) = Network::accept(&self.sim, &door.double)?;
        self.street
            .borrow_mut()
            .is_accepted(stream.id(), self.worker);
        Ok((stream, peer))
    }
}

impl UdpProbeNetwork for Doors {
    type Datagram = Mailbox;

    fn connect_datagram(&self, address: SocketAddr) -> io::Result<Mailbox> {
        Ok(Mailbox {
            socket: None,
            double: Some(self.sim.connect_datagram(address)?),
        })
    }

    fn register_datagram(&self, mailbox: &mut Mailbox, token: Token) -> io::Result<()> {
        match &mut mailbox.double {
            Some(double) => self.sim.register_datagram(double, token),
            None => Ok(()),
        }
    }

    fn deregister_datagram(&self, mailbox: &mut Mailbox) -> io::Result<()> {
        match &mut mailbox.double {
            Some(double) => self.sim.deregister_datagram(double),
            None => Ok(()),
        }
    }

    fn send(&self, mailbox: &Mailbox, payload: &[u8]) -> io::Result<usize> {
        UdpProbeNetwork::send(&self.sim, mailbox.double(), payload)
    }

    fn recv(&self, mailbox: &Mailbox, buffer: &mut [u8]) -> io::Result<usize> {
        self.recv_from(mailbox, buffer).map(|(size, _)| size)
    }
}

impl UdpNetwork for Doors {
    fn bind_datagram(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<Mailbox, ServerBindError> {
        let socket = UdpSocket::bind(place(address, interface));
        let socket = OwnedFd::from(socket.map_err(ServerBindError::BindError)?);
        let double = match interface {
            Some(_) => None,
            None => Some(self.sim.bind_datagram(MAILBOX, None)?),
        };
        let mut street = self.street.borrow_mut();
        street.watch_mailbox(&socket, double.as_ref());
        drop(street);
        Ok(Mailbox {
            socket: Some(self.have(socket, key(address, interface))),
            double,
        })
    }

    fn datagram_address(&self, mailbox: &Mailbox) -> io::Result<SocketAddr> {
        match &mailbox.socket {
            Some(socket) => UdpSocket::from(socket.socket.try_clone()?).local_addr(),
            None => self.sim.datagram_address(mailbox.double()),
        }
    }

    fn reregister_datagram(
        &self,
        mailbox: &mut Mailbox,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        match &mut mailbox.double {
            Some(double) => self.sim.reregister_datagram(double, token, interest),
            None => Ok(()),
        }
    }

    fn send_to(&self, mailbox: &Mailbox, payload: &[u8], address: SocketAddr) -> io::Result<usize> {
        self.sim.send_to(mailbox.double(), payload, address)
    }

    fn recv_from(&self, mailbox: &Mailbox, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let Some(double) = &mailbox.double else {
            return Err(ErrorKind::WouldBlock.into());
        };
        let (size, from) = self.sim.recv_from(double, buffer)?;
        let read = Datagram {
            from,
            to: self.sim.datagram_address(double)?,
            payload: buffer[..size].to_owned(),
        };
        self.street.borrow_mut().is_read(self.worker, read);
        Ok((size, from))
    }

    fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }
}

impl WorkerNetwork for Doors {
    fn listener_fd(&self, door: &Door) -> RawFd {
        door.socket.socket.as_raw_fd()
    }

    fn datagram_fd(&self, mailbox: &Mailbox) -> RawFd {
        let socket = mailbox.socket.as_ref().expect("one that it listens on");
        socket.socket.as_raw_fd()
    }

    unsafe fn listener_from_fd(&self, fd: RawFd) -> Door {
        // SAFETY: as the caller says.
        let socket = unsafe { self.given(fd) };
        let street = self.street.borrow();
        let double = street.double(identity(&socket.socket), &self.sim);
        Door { socket, double }
    }

    unsafe fn datagram_from_fd(&self, fd: RawFd) -> Mailbox {
        // SAFETY: as the caller says.
        let socket = unsafe { self.given(fd) };
        let street = self.street.borrow();
        Mailbox {
            double: street.mailbox(identity(&socket.socket), &self.sim),
            socket: Some(socket),
        }
    }
}
