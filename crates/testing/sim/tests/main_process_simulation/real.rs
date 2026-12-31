//! The worker of production that stands behind a simulated one (`worker.rs`), and does the
//! orders that this one treats.
//!
//! It has the thread to itself (`sozu_proto::thread`), and the clock of the machine. The
//! sockets that it listens on are those of the kernel, and they come and go by the ones of
//! production (`ScmSocket`). Nobody connects to them: it has a single client, which stays
//! until the simulation says that it leaves.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    env,
    io::{self, ErrorKind},
    net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    rc::Rc,
    time::{Instant, SystemTime},
};

use moonpool_walk::Rng;
use sozu_command_lib::{
    channel::Channel,
    listener_key::ListenerKey,
    logging::{LOGGER, setup_default_logging},
    proto::command::{ServerConfig, WorkerRequest, WorkerResponse},
    ready::Ready,
    scm_socket::{Listeners, ScmSocket},
    state::ConfigState,
};
use sozu_proto::{
    Interest, Protocol, ProxySession, Token,
    clock::{self, GivenClock},
    runtime::{Runtime, WorkerNetwork},
    server::{self, TIMER},
    socket::ServerBindError,
    thread::GivenThread,
    timer,
    transport::Network,
    turn::{AfterTurn, SharedSession},
    udp::{UdpNetwork, UdpProbeNetwork},
};
use sozu_runtime_moonpool::{Kernel, Socket, net::SimStream};
use sozu_sim::worker::Running;

use crate::worker::{identity, read_all, write};

/// What this worker runs on.
struct Machine;

impl Runtime for Machine {
    type Network = Listening;
    type Channel = Socket;
    type Handoff = ScmSocket;

    /// A simulation has one thread.
    fn run_aside(_name: &'static str, work: fn()) -> io::Result<()> {
        work();
        Ok(())
    }
}

/// The sockets that the worker listens on, by what the kernel calls them, each with its
/// listener when the worker opened it.
type Open = Rc<RefCell<BTreeMap<u64, Option<ListenerKey>>>>;

/// A network of these sockets only: nobody connects, and the worker dials nobody.
#[derive(Clone, Default)]
struct Listening {
    open: Open,
}

/// One of them.
#[derive(Debug)]
struct Listener {
    socket: OwnedFd,
    open: Open,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.open.borrow_mut().remove(&identity(&self.socket));
    }
}

impl Listening {
    fn have(&self, socket: OwnedFd, key: Option<ListenerKey>) -> Listener {
        let known = self.open.borrow_mut().insert(identity(&socket), key);
        assert!(known.is_none(), "the worker has a socket twice");
        Listener {
            socket,
            open: Rc::clone(&self.open),
        }
    }

    /// # Safety
    ///
    /// As for [`WorkerNetwork::listener_from_fd`].
    unsafe fn given(&self, fd: RawFd) -> Listener {
        // SAFETY: the caller says that nothing else owns it.
        self.have(unsafe { OwnedFd::from_raw_fd(fd) }, None)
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

impl Network for Listening {
    type Stream = SimStream;
    type Listener = Listener;

    fn dial(&self, address: SocketAddr, _unix_path: Option<&str>) -> io::Result<SimStream> {
        unreachable!("no client asked for {address}")
    }

    fn register(&self, _: &mut SimStream, _: Token, _: Interest) -> io::Result<()> {
        unreachable!("nobody is connected")
    }

    fn deregister(&self, _: &mut SimStream) -> io::Result<()> {
        unreachable!("nobody is connected")
    }

    fn listen(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<Listener, ServerBindError> {
        let socket = TcpListener::bind(place(address, interface));
        let socket = socket.map_err(ServerBindError::BindError)?;
        Ok(self.have(socket.into(), key(address, interface)))
    }

    fn set_listener_nodelay(&self, _: &Listener) -> io::Result<()> {
        Ok(())
    }

    fn register_listener(&self, _: &mut Listener, _: Token) -> io::Result<()> {
        Ok(())
    }

    fn deregister_listener(&self, _: &mut Listener) -> io::Result<()> {
        Ok(())
    }

    fn accept(&self, _: &Listener) -> io::Result<(SimStream, SocketAddr)> {
        Err(ErrorKind::WouldBlock.into())
    }
}

impl UdpProbeNetwork for Listening {
    type Datagram = Listener;

    fn connect_datagram(&self, address: SocketAddr) -> io::Result<Listener> {
        unreachable!("no client asked for {address}")
    }

    fn register_datagram(&self, _: &mut Listener, _: Token) -> io::Result<()> {
        Ok(())
    }

    fn deregister_datagram(&self, _: &mut Listener) -> io::Result<()> {
        Ok(())
    }

    fn send(&self, _: &Listener, _: &[u8]) -> io::Result<usize> {
        unreachable!("no datagram came")
    }

    fn recv(&self, _: &Listener, _: &mut [u8]) -> io::Result<usize> {
        Err(ErrorKind::WouldBlock.into())
    }
}

impl UdpNetwork for Listening {
    fn bind_datagram(
        &self,
        address: SocketAddr,
        interface: Option<&str>,
    ) -> Result<Listener, ServerBindError> {
        let socket = UdpSocket::bind(place(address, interface));
        let socket = socket.map_err(ServerBindError::BindError)?;
        Ok(self.have(socket.into(), key(address, interface)))
    }

    fn datagram_address(&self, listener: &Listener) -> io::Result<SocketAddr> {
        UdpSocket::from(listener.socket.try_clone()?).local_addr()
    }

    fn reregister_datagram(&self, _: &mut Listener, _: Token, _: Interest) -> io::Result<()> {
        Ok(())
    }

    fn send_to(&self, _: &Listener, _: &[u8], _: SocketAddr) -> io::Result<usize> {
        unreachable!("no datagram came")
    }

    fn recv_from(&self, _: &Listener, _: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        Err(ErrorKind::WouldBlock.into())
    }

    fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }
}

impl WorkerNetwork for Listening {
    fn listener_fd(&self, listener: &Listener) -> RawFd {
        listener.socket.as_raw_fd()
    }

    fn datagram_fd(&self, listener: &Listener) -> RawFd {
        listener.socket.as_raw_fd()
    }

    unsafe fn listener_from_fd(&self, fd: RawFd) -> Listener {
        // SAFETY: as the caller says.
        unsafe { self.given(fd) }
    }

    unsafe fn datagram_from_fd(&self, fd: RawFd) -> Listener {
        // SAFETY: as the caller says.
        unsafe { self.given(fd) }
    }
}

/// The client of a worker. It says nothing, and a soft stop waits for it.
struct Client {
    token: Token,
    has_left: Rc<Cell<bool>>,
}

impl ProxySession for Client {
    fn protocol(&self) -> Protocol {
        Protocol::HTTP
    }

    fn ready(&mut self, _: SharedSession) -> bool {
        self.has_left.get()
    }

    fn update_readiness(&mut self, _: Token, _: Ready) {}

    fn close(&mut self) {}

    fn timeout(&mut self, _: Token) -> bool {
        unreachable!("it has no timer")
    }

    fn last_event(&self) -> Instant {
        clock::now()
    }

    fn print_session(&self) {}

    fn frontend_token(&self) -> Token {
        self.token
    }

    fn shutting_down(&mut self) -> bool {
        self.has_left.get()
    }
}

/// The size of the channel. An order is always small.
const CHANNEL: usize = 1 << 20;

/// The process of a worker, and what its main process has of it.
pub struct Real {
    its: GivenThread<Running<Machine>>,
    open: Open,
    client: Token,
    has_client_left: Rc<Cell<bool>>,
    /// The other end of its channel.
    main: Channel<WorkerRequest, WorkerResponse, Socket>,
    /// The other end of the socket that its listening sockets go through, and its own end,
    /// which it only knows by number.
    scm: [UnixStream; 2],
    /// It left its event loop.
    pub is_over: bool,
}

impl Real {
    /// The process that was launched with `config`, `state` and the listening `sockets` of
    /// the worker that it replaces, message by message. It is there once it has done its
    /// first `order`, at the time `now` of the machine.
    pub fn start(
        config: ServerConfig,
        state: &ConfigState,
        sockets: &[Listeners],
        order: &WorkerRequest,
        now: Instant,
    ) -> Real {
        let kernel = Kernel {
            sizes: [CHANNEL; 2],
            cuts: false,
            only_changes: false,
        };
        // The seed is for what this kernel does not do.
        let (here, there) = Socket::pair(kernel, Rng::new(0));
        let sizes = [config.command_buffer_size, config.max_command_buffer_size];
        let mut main = Channel::with_stream(here, sizes[0], sizes[1]);
        write(&mut main, order);

        let (scm, its_scm) = UnixStream::pair().expect("a pair of sockets");
        for message in sockets {
            let sent = scm_socket(&scm).send_listeners(message);
            sent.expect("room for the sockets of a message");
        }

        let network = Listening::default();
        let open = Rc::clone(&network.open);
        let has_client_left = Rc::new(Cell::new(false));
        let mut its = GivenThread::new(|| {
            set_up_logger();
            let clock = GivenClock::new(now, SystemTime::UNIX_EPOCH);
            TIMER.set(timer::Builder::default().build_at(now));
            let watched = there.duplicate();
            let worker = server::Worker::try_new_from_config(
                network,
                Channel::with_stream(there, sizes[0], sizes[1]),
                scm_socket(&its_scm),
                config,
                state.produce_initial_state(),
                true,
            );
            let worker = worker.unwrap_or_else(|error| panic!("a worker does not start: {error}"));
            Running::new(worker, watched, clock)
        });
        let client = its.enter(|its| {
            let mut sessions = its.worker().sessions().borrow_mut();
            sessions.incr();
            let entry = sessions.slab.vacant_entry();
            let token = Token(entry.key());
            let has_left = Rc::clone(&has_client_left);
            entry.insert(Rc::new(RefCell::new(Client { token, has_left })));
            token
        });
        Real {
            its,
            open,
            client,
            has_client_left,
            main,
            scm: [scm, its_scm],
            is_over: false,
        }
    }

    /// Live until the time `now` of the machine.
    pub fn live(&mut self, now: Instant) {
        self.its.enter(|its| {
            loop {
                let left = now.saturating_duration_since(clock::now());
                its.advance(its.wait(left));
                match its.turn(Vec::new()) {
                    None => return,
                    Some(after) => assert_eq!(after, AfterTurn::Wait, "nobody told it to stop"),
                }
            }
        });
    }

    /// Do `order`, in one turn.
    pub fn obey(&mut self, order: &WorkerRequest) {
        write(&mut self.main, order);
        self.turn(Vec::new());
    }

    /// Its client leaves.
    pub fn lose_client(&mut self) {
        self.has_client_left.set(true);
        self.turn(vec![(self.client, Ready::READABLE | Ready::HUP)]);
    }

    fn turn(&mut self, events: Vec<(Token, Ready)>) {
        let after = self.its.enter(|its| its.turn(events));
        self.is_over = after.expect("something ends its wait") == AfterTurn::Stop;
    }

    /// What it said since the last time.
    pub fn hear(&mut self) -> Vec<WorkerResponse> {
        read_all(&mut self.main)
    }

    /// The listening sockets that it sent in one message, if it sent one.
    pub fn sent(&self) -> Option<Listeners> {
        let scm = ScmSocket {
            blocking: false,
            ..scm_socket(&self.scm[0])
        };
        scm.receive_listener_batch().ok()
    }

    /// The sockets that it listens on.
    pub fn open(&self) -> BTreeMap<u64, Option<ListenerKey>> {
        self.open.borrow().clone()
    }

    /// Look at the configuration that it applied.
    pub fn look<R>(&mut self, at: impl FnOnce(&ConfigState) -> R) -> R {
        self.its.enter(|its| at(its.worker().config_state()))
    }
}

/// `RUST_LOG` says how much of what the worker logs is written. Without it, its logger does
/// not start: it would say so for each worker, and a campaign launches thousands of them.
fn set_up_logger() {
    if env::var_os("RUST_LOG").is_some() {
        setup_default_logging(false, "off", "WRK").expect("the standard output is there");
    } else {
        LOGGER.with_borrow_mut(|logger| logger.set_directives(Vec::new()));
    }
}

fn scm_socket(end: &UnixStream) -> ScmSocket {
    ScmSocket::new(end.as_raw_fd()).expect("an open socket")
}
