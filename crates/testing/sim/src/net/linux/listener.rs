//! The same steps on a [`SimListener`] and on a listening socket of the machine: who
//! waits to be accepted, in which order, what the epoll of the proxy says of it, and
//! what becomes of a client that nobody accepted.

use std::{
    io::{self, ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream as ClientSocket},
    os::fd::AsRawFd,
    time::{Duration, Instant},
};

use mio::{Events, Poll, net::TcpListener};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use socket2::SockRef;
use sozu_command_lib::ready::Ready;
use sozu_proto::transport::{Network, Transport};
use sozu_runtime_mio::{network::MioNetwork, socket::MioStream};

use super::{PATIENCE, TOKEN, address, queued_bytes, simulated_state, state, tcp_info};
use crate::{
    campaign_seeds, env_usize,
    net::{ConnectionId, Ending, SimListener, SimNetwork, SimStream},
    seed_base,
};

/// How long a client waits for the answer of a listener whose queue is full. Linux
/// would try again after a second.
const NO_ANSWER: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy)]
pub enum Step {
    Register,
    Deregister,
    EpollWait,
    Accept,
    /// The proxy reads from the client that has this number, once it accepted it.
    Read(usize),
    Connect,
    /// What the client that has this number does, whether it was accepted or not.
    Sends(usize),
    Ends(usize),
    Resets(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Done,
    Failed(ErrorKind),
    Event(Option<Ready>),
    /// The number of the client that the proxy accepted.
    Accepted(usize),
    Bytes(Vec<u8>),
}

/// One of the two kernels, with one listener and its clients. A client has the number
/// of the connect that opened it.
pub trait World {
    fn register(&mut self) -> io::Result<()>;
    fn deregister(&mut self) -> io::Result<()>;
    /// `expected`: see `World::epoll_wait` of the parent module.
    fn epoll_wait(&mut self, expected: bool) -> Option<Ready>;
    fn accept(&mut self) -> io::Result<usize>;
    fn read(&mut self, client: usize, buf: &mut [u8]) -> io::Result<usize>;
    /// `answers`: the other world has an answer, so this one may wait for it.
    fn connect(&mut self, answers: bool) -> Result<(), ErrorKind>;
    fn sends(&mut self, client: usize, byte: u8);
    fn ends(&mut self, client: usize);
    fn resets(&mut self, client: usize);
    /// How many clients wait to be accepted.
    fn waiting(&self) -> usize;
    /// The state of an accepted connection, and how many bytes the proxy can read.
    fn facts(&self, client: usize) -> (&'static str, usize);
    /// The proxy closes the listener.
    fn close(&mut self);
    /// How the stream ended for a client that nobody accepted.
    fn ending(&mut self, client: usize) -> Ending;

    fn step(&mut self, step: Step, byte: u8, expected: bool) -> Answer {
        let done = |answer: io::Result<()>| match answer {
            Ok(()) => Answer::Done,
            Err(error) => Answer::Failed(error.kind()),
        };
        match step {
            Step::Register => done(self.register()),
            Step::Deregister => done(self.deregister()),
            Step::EpollWait => Answer::Event(self.epoll_wait(expected)),
            Step::Accept => match self.accept() {
                Ok(client) => Answer::Accepted(client),
                Err(error) => Answer::Failed(error.kind()),
            },
            Step::Read(client) => {
                let mut buf = vec![0; 8];
                match self.read(client, &mut buf) {
                    Ok(size) => Answer::Bytes(buf[..size].to_vec()),
                    Err(error) => Answer::Failed(error.kind()),
                }
            }
            Step::Connect => done(self.connect(expected).map_err(io::Error::from)),
            Step::Sends(client) => {
                self.sends(client, byte);
                Answer::Done
            }
            Step::Ends(client) => {
                self.ends(client);
                Answer::Done
            }
            Step::Resets(client) => {
                self.resets(client);
                Answer::Done
            }
        }
    }
}

/// See `Model` of the parent module.
pub trait Model: World + Sized {
    fn open(backlog: usize) -> Self;
    fn settle(&mut self);
}

/// A [`SimNetwork`] whose clients are played by hand.
pub struct Simulated {
    network: SimNetwork,
    listener: Option<SimListener>,
    clients: Vec<ConnectionId>,
    accepted: Vec<SimStream>,
}

/// The listener and the clients of [`Simulated`].
const LOCAL: u8 = 1;

impl Model for Simulated {
    fn open(backlog: usize) -> Self {
        let network = SimNetwork::new(4096, 4096);
        network.set_backlog(backlog);
        let listener = network.listen(address(LOCAL), None).expect("a listener");
        Simulated {
            network,
            listener: Some(listener),
            clients: Vec::new(),
            accepted: Vec::new(),
        }
    }

    /// It has nothing left to do.
    fn settle(&mut self) {}
}

impl World for Simulated {
    fn register(&mut self) -> io::Result<()> {
        let listener = self.listener.as_mut().expect("the listener is open");
        self.network.register_listener(listener, TOKEN)
    }

    fn deregister(&mut self) -> io::Result<()> {
        let listener = self.listener.as_mut().expect("the listener is open");
        self.network.deregister_listener(listener)
    }

    fn epoll_wait(&mut self, _expected: bool) -> Option<Ready> {
        let events = self.network.epoll_wait();
        assert!(events.len() <= 1, "one listener has one event: {events:?}");
        events.first().map(|(_, ready)| *ready)
    }

    fn accept(&mut self) -> io::Result<usize> {
        let listener = self.listener.as_ref().expect("the listener is open");
        let (stream, peer) = Network::accept(&self.network, listener)?;
        assert_eq!(peer, self.network.connection(stream.id()).peer);
        let client = self.clients.iter().position(|id| *id == stream.id());
        self.accepted.push(stream);
        Ok(client.expect("a client that connected"))
    }

    fn read(&mut self, client: usize, buf: &mut [u8]) -> io::Result<usize> {
        let id = self.clients[client];
        let stream = self.accepted.iter_mut().find(|stream| stream.id() == id);
        stream.expect("an accepted client").raw_read(buf)
    }

    fn connect(&mut self, _answers: bool) -> Result<(), ErrorKind> {
        let peer = SocketAddr::from(([198, 51, 100, 1], 1000));
        let id = self.network.connect(peer, address(LOCAL))?;
        self.clients.push(id);
        Ok(())
    }

    fn sends(&mut self, client: usize, byte: u8) {
        self.network.send(self.clients[client], &[byte]);
    }

    fn ends(&mut self, client: usize) {
        self.network.end(self.clients[client]);
    }

    fn resets(&mut self, client: usize) {
        self.network.reset(self.clients[client]);
    }

    fn waiting(&self) -> usize {
        self.network.listeners()[0].queue.len()
    }

    fn facts(&self, client: usize) -> (&'static str, usize) {
        let kernel = self.network.kernel.borrow();
        let socket = &kernel.sockets[self.clients[client].0];
        (simulated_state(socket), socket.arrived.len())
    }

    fn close(&mut self) {
        self.listener = None;
    }

    fn ending(&mut self, client: usize) -> Ending {
        let ending = self.network.connection(self.clients[client]).ending;
        ending.expect("the stream has an end")
    }
}

struct Real {
    poll: Poll,
    network: MioNetwork,
    events: Events,
    listener: Option<TcpListener>,
    address: SocketAddr,
    /// `None` once the client closed its socket.
    clients: Vec<Option<ClientSocket>>,
    /// Where each client connected from.
    names: Vec<SocketAddr>,
    accepted: Vec<(usize, MioStream)>,
}

impl Real {
    fn new(backlog: usize) -> Self {
        let poll = Poll::new().expect("an epoll");
        let network = MioNetwork::of(&poll).expect("the same epoll");
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let listener = network.listen(any, None).expect("a listener");
        let address = listener.local_addr().expect("the listener has an address");
        let backlog = libc::c_int::try_from(backlog).expect("a small backlog");
        // SAFETY: changes the backlog of a socket that this test owns.
        let status = unsafe { libc::listen(listener.as_raw_fd(), backlog) };
        assert_eq!(status, 0, "{}", io::Error::last_os_error());
        Real {
            poll,
            network,
            events: Events::with_capacity(8),
            listener: Some(listener),
            address,
            clients: Vec::new(),
            names: Vec::new(),
            accepted: Vec::new(),
        }
    }

    fn client(&mut self, client: usize) -> &mut ClientSocket {
        let its = self.clients[client].as_mut();
        its.expect("the client has its socket")
    }
}

impl World for Real {
    fn register(&mut self) -> io::Result<()> {
        let listener = self.listener.as_mut().expect("the listener is open");
        self.network.register_listener(listener, TOKEN)
    }

    fn deregister(&mut self) -> io::Result<()> {
        let listener = self.listener.as_mut().expect("the listener is open");
        self.network.deregister_listener(listener)
    }

    fn epoll_wait(&mut self, expected: bool) -> Option<Ready> {
        let timeout = if expected { PATIENCE } else { Duration::ZERO };
        self.poll
            .poll(&mut self.events, Some(timeout))
            .expect("epoll_wait");
        self.events.iter().next().map(Ready::from)
    }

    fn accept(&mut self) -> io::Result<usize> {
        let listener = self.listener.as_ref().expect("the listener is open");
        let (stream, peer) = self.network.accept(listener)?;
        let client = self.names.iter().position(|name| *name == peer);
        let client = client.expect("a client that connected");
        self.accepted.push((client, stream));
        Ok(client)
    }

    fn read(&mut self, client: usize, buf: &mut [u8]) -> io::Result<usize> {
        let mut accepted = self.accepted.iter_mut();
        let (_, stream) = accepted.find(|(its, _)| *its == client).expect("accepted");
        stream.raw_read(buf)
    }

    fn connect(&mut self, answers: bool) -> Result<(), ErrorKind> {
        let patience = if answers { PATIENCE } else { NO_ANSWER };
        match ClientSocket::connect_timeout(&self.address, patience) {
            Ok(client) => {
                client.set_nodelay(true).expect("TCP_NODELAY");
                self.names.push(client.local_addr().expect("an address"));
                self.clients.push(Some(client));
                Ok(())
            }
            // The simulated kernel answers at once that the client has to wait.
            Err(error) if error.kind() == ErrorKind::TimedOut => Err(ErrorKind::WouldBlock),
            Err(error) => Err(error.kind()),
        }
    }

    fn sends(&mut self, client: usize, byte: u8) {
        self.client(client).write_all(&[byte]).expect("some room");
    }

    fn ends(&mut self, client: usize) {
        let ended = self.client(client).shutdown(Shutdown::Write);
        ended.expect("the client ends its stream");
    }

    fn resets(&mut self, client: usize) {
        let socket = self.clients[client].take();
        SockRef::from(&socket.expect("the client has its socket"))
            .set_linger(Some(Duration::ZERO))
            .expect("SO_LINGER");
    }

    fn waiting(&self) -> usize {
        // `tcpi_unacked`: the queue, for a socket that listens.
        const QUEUE: usize = 24 / size_of::<u32>();
        let listener = self.listener.as_ref().expect("the listener is open");
        tcp_info(listener.as_raw_fd(), QUEUE) as usize
    }

    fn facts(&self, client: usize) -> (&'static str, usize) {
        let mut accepted = self.accepted.iter();
        let (_, stream) = accepted.find(|(its, _)| *its == client).expect("accepted");
        let unread = queued_bytes(stream.as_raw_fd(), libc::FIONREAD);
        (state(stream), unread)
    }

    fn close(&mut self) {
        self.listener = None;
    }

    fn ending(&mut self, client: usize) -> Ending {
        let client = self.client(client);
        client.set_read_timeout(Some(PATIENCE)).expect("a timeout");
        match client.read(&mut [0; 1]) {
            Ok(0) => Ending::Fin,
            Err(error) if error.kind() == ErrorKind::ConnectionReset => Ending::Reset,
            other => panic!("the stream has an end: {other:?}"),
        }
    }
}

/// What a client can still do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Client {
    /// It can send.
    Open,
    /// It ended its stream, and still has its socket.
    Ended,
    Gone,
}

/// The two worlds, and what each of their clients can still do.
struct Pair<M> {
    simulated: M,
    real: Real,
    clients: Vec<Client>,
    accepted: Vec<usize>,
    /// What was done, for the message of a failure.
    steps: Vec<Step>,
}

impl<M: Model> Pair<M> {
    fn new(backlog: usize) -> Self {
        Pair {
            simulated: M::open(backlog),
            real: Real::new(backlog),
            clients: Vec::new(),
            accepted: Vec::new(),
            steps: Vec::new(),
        }
    }

    fn allows(&self, step: Step) -> bool {
        match step {
            Step::Read(client) => self.accepted.contains(&client),
            Step::Sends(client) | Step::Ends(client) => {
                self.clients.get(client) == Some(&Client::Open)
            }
            Step::Resets(client) => self.clients.get(client).is_some_and(|c| *c != Client::Gone),
            _ => true,
        }
    }

    /// Make the step in both worlds, and compare what they answer.
    fn step(&mut self, step: Step) -> Answer {
        self.steps.push(step);
        let byte = u8::try_from(self.steps.len() % 251).expect("a byte");
        let simulated = self.simulated.step(step, byte, false);
        let expected = matches!(simulated, Answer::Event(Some(_)))
            || (matches!(step, Step::Connect) && simulated == Answer::Done);
        let real = self.real.step(step, byte, expected);
        assert_eq!(
            simulated, real,
            "simulated, then real, after {:?}",
            self.steps
        );
        match (step, &simulated) {
            (Step::Connect, Answer::Done) => self.clients.push(Client::Open),
            (Step::Accept, Answer::Accepted(client)) => self.accepted.push(*client),
            (Step::Ends(client), _) => self.clients[client] = Client::Ended,
            (Step::Resets(client), _) => self.clients[client] = Client::Gone,
            _ => {}
        }
        self.settle();
        simulated
    }

    /// Wait until the machine has done what the simulated kernel did at once.
    fn settle(&mut self) {
        self.simulated.settle();
        let facts = |world: &dyn World| {
            let accepted = self.accepted.iter().map(|client| world.facts(*client));
            (world.waiting(), accepted.collect::<Vec<_>>())
        };
        let expected = facts(&self.simulated);
        let deadline = Instant::now() + PATIENCE;
        loop {
            let real = facts(&self.real);
            if real == expected {
                return;
            }
            let steps = &self.steps;
            assert!(
                Instant::now() < deadline,
                "simulated {expected:?}, real {real:?}, after {steps:?}"
            );
            std::thread::yield_now();
        }
    }

    /// The proxy closes the listener, and every client that it did not accept sees the
    /// same end in both worlds.
    fn close(mut self) {
        self.simulated.close();
        self.simulated.settle();
        self.real.close();
        for (client, its) in self.clients.iter().enumerate() {
            if *its == Client::Gone || self.accepted.contains(&client) {
                continue;
            }
            let simulated = self.simulated.ending(client);
            let real = self.real.ending(client);
            assert_eq!(simulated, real, "client {client}, after {:?}", self.steps);
        }
        for world in [&mut self.simulated as &mut dyn World, &mut self.real] {
            assert_eq!(world.connect(true), Err(ErrorKind::ConnectionRefused));
        }
    }
}

fn draw(rng: &mut StdRng, clients: usize) -> Step {
    // The last clients are those that nobody accepted yet.
    let client = clients.saturating_sub(rng.random_range(1..=6));
    match rng.random_range(0..100) {
        0..6 => Step::Register,
        6..9 => Step::Deregister,
        9..30 => Step::EpollWait,
        30..52 => Step::Accept,
        52..60 => Step::Read(client),
        60..82 => Step::Connect,
        82..92 => Step::Sends(client),
        92..96 => Step::Ends(client),
        _ => Step::Resets(client),
    }
}

/// Random steps on both kernels, as `compare_connections` of the parent module, whose
/// variable says how many seeds here too.
pub fn compare_listeners<M: Model>() {
    let count = env_usize("SOZU_NET_SIM_SEEDS").unwrap_or(400);
    for seed in campaign_seeds(seed_base(), count) {
        let mut rng = StdRng::seed_from_u64(seed);
        eprintln!("seed {seed}");
        // A full queue costs `NO_ANSWER` each time a client meets it.
        let backlog = if rng.random_bool(0.1) {
            rng.random_range(0..3)
        } else {
            64
        };
        let mut pair = Pair::<M>::new(backlog);
        if rng.random_bool(0.8) {
            pair.step(Step::Register);
        }
        for _ in 0..40 {
            let step = draw(&mut rng, pair.clients.len());
            if pair.allows(step) {
                pair.step(step);
            }
        }
        pair.close();
    }
}

/// To SEE THIS RED: in `SimNetwork::connect`, wake the listener only when its queue was
/// empty, or let the queue hold one connection less; in `Socket::leave_the_queue`, end
/// the stream instead of a reset.
#[test]
fn a_listener_answers_like_one_of_linux() {
    compare_listeners::<Simulated>();
}
