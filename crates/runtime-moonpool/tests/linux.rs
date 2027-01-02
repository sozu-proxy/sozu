//! The network of a worker on Moonpool, held to the one of Linux.
//!
//! `sozu_sim::linux` makes the same random steps on a socket of the machine, watched
//! by a real epoll, and on a model of it. The model here is the whole chain: the worker's
//! side is a [`MoonpoolNetwork`], the peer holds a stream of Moonpool, and the bytes, the
//! ends of stream, the resets and the connects cross a simulated network in between, a
//! calm one. What the worker is told and what the peer sees have to be the same as over
//! the loopback of Linux.
//!
//! # What the comparison plays itself
//!
//! Two things that Linux does and that Moonpool 0.9 has no call for. The tests of
//! `moonpool.rs`, beside this file, hold what it does instead, and fail the day it
//! changes.
//!
//! - A reset, on either side: `SimWorld::close_connection_abort`.
//! - The reset that a peer answers with when bytes come for a socket that it closed.

#![cfg(target_os = "linux")]

mod machines;

use std::io::{self, ErrorKind};

use moonpool_core::TcpListenerTrait;
use sozu_command_lib::ready::Ready;
use sozu_proto::{
    Interest, Token,
    transport::{Network, Transport},
};
use sozu_runtime_moonpool::net::{ConnectionId, Ending, SimListener, SimStream};
use sozu_sim::linux::{
    self, Facts, Opening, Step, compare_connections, compare_late_connects, listener,
};

use machines::{Machines, PEER, PeerListener, PeerStream, WORKER};

const TOKEN: Token = Token(7);

/// What fills a connection, which the comparison leaves out.
const FILLING: [u8; 1000] = [0; 1000];

/// One connection of a worker, whose peer is on another machine.
struct Connection {
    machines: Machines,
    id: ConnectionId,
    /// `None` once the worker closed it.
    stream: Option<SimStream>,
    peer: Option<PeerStream>,
    /// Kept so that a silent peer stays silent, with who came before the worker.
    listener: Option<PeerListener>,
    _queued: Vec<PeerStream>,
    /// What the peer took from its machine, for a step to come.
    received: Vec<u8>,
    ending: Option<Ending>,
    full: bool,
    peer_closed: bool,
}

impl Connection {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.as_mut().expect("it is open").raw_write(bytes)
    }

    /// Write until the peer has no room left.
    fn fill_peer(&mut self) -> io::Result<()> {
        self.full = true;
        while self.machines.unsent(self.id) == 0 {
            self.write(&FILLING)?;
            self.machines.settle();
        }
        Ok(())
    }
}

impl linux::Model for Connection {
    fn open(opening: Opening) -> Self {
        // The bytes that the peer does not receive fit in the window of Moonpool, 64 KiB.
        let machines = Machines::new(4096, 1 << 20);
        let mut listener = None;
        let mut queued = Vec::new();
        let (stream, peer) = match opening {
            Opening::Accepted => {
                let its = machines.network.listen(WORKER, None).expect("a listener");
                machines.settle();
                let peer = machines.connect(WORKER).expect("the client connects");
                machines.settle();
                let accepted = Network::accept(&machines.network, &its);
                let (stream, _) = accepted.expect("the worker accepts");
                (stream, Some(peer))
            }
            Opening::Dialed => {
                let its = machines.listen(PEER);
                let stream = machines.network.dial(PEER, None).expect("the connect");
                machines.settle();
                let (peer, _) = machines.wait(its.accept()).expect("the peer accepts");
                (stream, Some(peer))
            }
            Opening::Refused => {
                let stream = machines.network.dial(PEER, None).expect("the connect");
                (stream, None)
            }
            Opening::Silent => {
                machines.set_backlog(1);
                listener = Some(machines.listen(PEER));
                queued.push(machines.connect(PEER).expect("room for one"));
                let stream = machines.network.dial(PEER, None).expect("the connect");
                (stream, None)
            }
        };
        machines.settle();
        Connection {
            id: stream.id(),
            machines,
            stream: Some(stream),
            peer,
            listener,
            _queued: queued,
            received: Vec::new(),
            ending: None,
            full: false,
            peer_closed: false,
        }
    }

    /// The machine of the peer takes what the worker wrote.
    fn settle(&mut self) {
        self.machines.settle();
        let Some(peer) = self.peer.as_mut().filter(|_| !self.full) else {
            return;
        };
        loop {
            let (bytes, ending) = Machines::read(peer);
            self.ending = self.ending.or(ending);
            if self.peer_closed && !bytes.is_empty() {
                self.machines.reset(peer);
            }
            let is_done = bytes.is_empty();
            self.received.extend(bytes);
            // What the peer took makes room for more.
            self.machines.settle();
            if is_done {
                break;
            }
        }
    }

    fn facts(&self) -> Facts {
        Facts::of(self.machines.network.kernel(), self.id)
    }

    fn is_full(&self) -> bool {
        self.full
    }

    fn answer_late(&mut self, accepts: bool) {
        let listener = self.listener.take().expect("a listener that is full");
        if accepts {
            let first = self.machines.wait(listener.accept());
            let (first, _) = first.expect("the one that came before");
            self._queued.push(first);
            self.listener = Some(listener);
        }
    }

    /// A machine of Moonpool that resets a connection drops what it did not read, and
    /// says at once that there is room for more. What waited on the other side leaves
    /// before the reset comes, and with it the end of the stream: the connection is over
    /// for both, where that of Linux is reset. See `moonpool.rs`.
    fn differs(&self, step: Step) -> bool {
        let state = self.facts().state;
        matches!(step, Step::PeerResets)
            && self.full
            && (state == "the proxy ended" || state == "both ended")
    }
}

impl linux::World for Connection {
    type Stream = SimStream;

    fn stream(&mut self) -> &mut SimStream {
        self.stream.as_mut().expect("it is open")
    }

    fn register(&mut self, interest: Interest) -> io::Result<()> {
        let stream = self.stream.as_mut().expect("it is open");
        self.machines.network.register(stream, TOKEN, interest)
    }

    fn deregister(&mut self) -> io::Result<()> {
        let stream = self.stream.as_mut().expect("it is open");
        self.machines.network.deregister(stream)
    }

    fn epoll_wait(&mut self, _expected: bool) -> Option<Ready> {
        self.machines.only_event()
    }

    fn crowd(&mut self) {
        self.fill_peer().expect("some room");
        while linux::is_writable(self.machines.network.kernel(), self.id) {
            self.write(&FILLING).expect("some room");
        }
    }

    fn fill(&mut self) -> ErrorKind {
        if let Err(error) = self.fill_peer() {
            return error.kind();
        }
        loop {
            if let Err(error) = self.write(&FILLING) {
                return error.kind();
            }
        }
    }

    fn peer_sends(&mut self, bytes: &[u8]) {
        // It fails on a connection that the worker reset, as on Linux.
        let peer = self.peer.as_mut().expect("the peer is there");
        let _ = Machines::write(peer, bytes);
    }

    fn peer_receives(&mut self) -> Vec<u8> {
        self.full = false;
        linux::Model::settle(self);
        std::mem::take(&mut self.received)
    }

    fn peer_ends(&mut self) {
        // As for `peer_sends`.
        let _ = Machines::end(self.peer.as_mut().expect("the peer is there"));
    }

    fn peer_closes(&mut self) {
        self.peer_ends();
        self.peer_closed = true;
    }

    fn peer_resets(&mut self) {
        let peer = self.peer.take().expect("the peer is there");
        self.machines.reset(&peer);
    }

    fn close(mut self) -> (Vec<u8>, Ending) {
        self.stream = None;
        self.full = false;
        linux::Model::settle(&mut self);
        let ending = self.ending.expect("the stream has an end");
        (self.received, ending)
    }
}

/// The listener of a worker, whose clients are on another machine.
struct Listener {
    machines: Machines,
    /// `None` once the worker closed it.
    listener: Option<SimListener>,
    /// The clients that connected, `None` once one closed its socket, and the connection
    /// of each at the worker's.
    clients: Vec<(Option<PeerStream>, ConnectionId)>,
    accepted: Vec<SimStream>,
}

impl Listener {
    fn listener(&mut self) -> &mut SimListener {
        self.listener.as_mut().expect("the listener is open")
    }

    fn client(&mut self, client: usize) -> &mut PeerStream {
        let its = self.clients[client].0.as_mut();
        its.expect("the client has its socket")
    }
}

impl listener::Model for Listener {
    /// The machine of the worker runs nothing else.
    const PROCESSES: usize = 1;

    fn open(backlog: usize) -> Self {
        let machines = Machines::new(4096, 4096);
        machines.network.kernel().set_backlog(backlog);
        let listener = machines.network.listen(WORKER, None).expect("a listener");
        machines.settle();
        Listener {
            machines,
            listener: Some(listener),
            clients: Vec::new(),
            accepted: Vec::new(),
        }
    }

    fn settle(&mut self) {
        self.machines.settle();
    }
}

impl listener::World for Listener {
    fn register(&mut self, _process: usize) -> io::Result<()> {
        let network = self.machines.network.clone();
        network.register_listener(self.listener(), TOKEN)
    }

    fn deregister(&mut self, _process: usize) -> io::Result<()> {
        let network = self.machines.network.clone();
        network.deregister_listener(self.listener())
    }

    fn epoll_wait(&mut self, _process: usize, _expected: bool) -> Option<Ready> {
        self.machines.only_event()
    }

    fn accept(&mut self, _process: usize) -> io::Result<usize> {
        let network = self.machines.network.clone();
        let (stream, peer) = Network::accept(&network, self.listener())?;
        assert_eq!(peer, network.kernel().connection(stream.id()).peer);
        let client = self.clients.iter().position(|(_, id)| *id == stream.id());
        self.accepted.push(stream);
        Ok(client.expect("a client that connected"))
    }

    fn close(&mut self, _process: usize) {
        self.listener = None;
    }

    fn share(&mut self, _process: usize) {
        unreachable!("one process has the listener from the start");
    }

    fn read(&mut self, client: usize, buf: &mut [u8]) -> io::Result<usize> {
        let id = self.clients[client].1;
        let stream = self.accepted.iter_mut().find(|stream| stream.id() == id);
        stream.expect("an accepted client").raw_read(buf)
    }

    /// The listener of Moonpool has a queue of its own in front of the worker's, so a
    /// client that finds both full waits as on Linux, but later: see `moonpool.rs`. Here
    /// it does not even try.
    fn connect(&mut self, _answers: bool) -> Result<(), ErrorKind> {
        let network = self.machines.network.kernel().clone();
        if network.listeners().iter().any(|its| its.is_full) {
            return Err(ErrorKind::WouldBlock);
        }
        let client = self.machines.connect(WORKER);
        let client = client.map_err(|error| error.kind())?;
        self.machines.settle();
        let (id, _) = network.connections().pop().expect("it came in");
        self.clients.push((Some(client), id));
        Ok(())
    }

    fn sends(&mut self, client: usize, byte: u8) {
        let sent = Machines::write(self.client(client), &[byte]);
        assert_eq!(sent.expect("an open connection"), 1);
    }

    fn ends(&mut self, client: usize) {
        Machines::end(self.client(client)).expect("the client ends its stream");
    }

    fn resets(&mut self, client: usize) {
        let peer = self.clients[client].0.take();
        let peer = peer.expect("the client has its socket");
        self.machines.reset(&peer);
    }

    fn waiting(&self) -> usize {
        self.machines.network.kernel().listeners()[0].queue.len()
    }

    fn facts(&self, client: usize) -> (&'static str, usize) {
        let facts = Facts::of(self.machines.network.kernel(), self.clients[client].1);
        (facts.state, facts.unread)
    }

    fn ending(&mut self, client: usize) -> Ending {
        let (_, ending) = Machines::read(self.client(client));
        ending.expect("the stream has an end")
    }
}

#[test]
fn a_connection_answers_like_one_of_linux() {
    compare_connections::<Connection>();
}

#[test]
fn a_connect_that_ends_late_wakes_like_one_of_linux() {
    compare_late_connects::<Connection>();
}

#[test]
fn a_listener_answers_like_one_of_linux() {
    listener::compare_listeners::<Listener>();
}
