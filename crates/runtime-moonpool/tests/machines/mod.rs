//! Two machines on a simulated network that is calm: the one of a worker, and the one of
//! its peers, which a test plays by hand. The world only moves when it is told to.

#![allow(dead_code, reason = "each file of tests uses its own part")]

use std::{
    cell::RefCell,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::{Pin, pin},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};

use futures::io::{AsyncRead, AsyncWrite};
use moonpool_core::{NetworkProvider, TimeProvider};
use moonpool_sim::{NetworkConfiguration, SimNetworkProvider, SimProviders, SimWorld};
use sozu_command_lib::ready::Ready;
use sozu_proto::Token;
use sozu_runtime_moonpool::MoonpoolNetwork;
use sozu_runtime_moonpool::net::{ConnectionId, Ending};

/// Where the worker listens.
pub const WORKER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 80);
/// Where its peers listen.
pub const PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)), 81);

/// What a peer holds of its connection, and of its listener.
pub type PeerStream = <SimNetworkProvider as NetworkProvider>::TcpStream;
pub type PeerListener = <SimNetworkProvider as NetworkProvider>::TcpListener;

pub struct Machines {
    world: Rc<RefCell<SimWorld>>,
    pub network: MoonpoolNetwork<SimProviders>,
    peers: SimNetworkProvider,
}

impl Machines {
    /// The buffers are those of the sockets of the worker.
    pub fn new(send_buffer: usize, receive_buffer: usize) -> Self {
        let world = SimWorld::new_with_network_config(NetworkConfiguration::fast_local());
        let providers = SimProviders::new(world.downgrade(), WORKER.ip());
        let peers = world.network_provider(PEER.ip());
        let network = MoonpoolNetwork::new(providers, send_buffer, receive_buffer);
        let world = Rc::new(RefCell::new(world));
        let there = Rc::clone(&world);
        network.reset_with(move |stream| {
            let world = there.borrow();
            world.close_connection_abort(stream.connection_id());
        });
        Machines {
            world,
            network,
            peers,
        }
    }

    /// Change how many clients wait for each listener that opens on Moonpool from now on.
    pub fn set_backlog(&self, capacity: usize) {
        let mut world = self.world.borrow_mut();
        world.set_network_config(NetworkConfiguration {
            accept_backlog_capacity: capacity,
            ..NetworkConfiguration::fast_local()
        });
    }

    /// The network, as the peers have it.
    pub fn peers(&self) -> SimNetworkProvider {
        self.peers.clone()
    }

    /// A pause of a peer.
    pub async fn sleep(&self, pause: Duration) {
        let time = self.world.borrow().time_provider();
        time.sleep(pause).await.expect("the world is there");
    }

    pub fn now(&self) -> Duration {
        self.world.borrow().now()
    }

    /// The next thing that is to happen happens, if there is any.
    pub fn step(&self) -> bool {
        let mut world = self.world.borrow_mut();
        let is_due = world.has_pending_events();
        world.step();
        is_due
    }

    /// Everything that can move does.
    pub fn settle(&self) {
        loop {
            while self.network.carry() {}
            if !self.step() {
                return;
            }
        }
    }

    /// What `future` gives, while the world moves.
    ///
    /// # Panics
    ///
    /// When it waits for something that does not come.
    pub fn wait<T>(&self, future: impl Future<Output = T>) -> T {
        let mut future = pin!(future);
        loop {
            if let Poll::Ready(value) = poll_once(future.as_mut()) {
                return value;
            }
            self.network.carry();
            assert!(self.step(), "nothing moves any more");
        }
    }

    /// The worker waits, and the world moves.
    ///
    /// # Panics
    ///
    /// As [`Self::wait`].
    pub fn worker_waits(&self, timeout: Option<Duration>) -> Vec<(Token, Ready)> {
        self.run(self.network.epoll_wait(timeout))
    }

    /// What `future` gives, while the world moves. As in a runtime, it is only polled when
    /// something woke it.
    ///
    /// # Panics
    ///
    /// As [`Self::wait`].
    pub fn run<T>(&self, future: impl Future<Output = T>) -> T {
        let bell = Arc::new(Bell::default());
        let waker = Waker::from(Arc::clone(&bell));
        let mut future = pin!(future);
        loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
                return value;
            }
            while !bell.take() {
                assert!(self.step(), "nothing moves, and everybody sleeps");
            }
        }
    }

    /// A peer of the worker listens on `address`.
    pub fn listen(&self, address: SocketAddr) -> PeerListener {
        let listener = self.wait(self.peers.bind(&address.to_string()));
        listener.expect("the address is free")
    }

    /// A peer of the worker connects to `address`.
    pub fn connect(&self, address: SocketAddr) -> io::Result<PeerStream> {
        self.wait(self.peers.connect(&address.to_string()))
    }

    /// The same, for a connect that may never end.
    pub fn start_to_connect(
        &self,
        address: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<PeerStream>>>> {
        let peers = self.peers.clone();
        Box::pin(async move { peers.connect(&address.to_string()).await })
    }

    /// A peer resets its connection.
    pub fn reset(&self, peer: &PeerStream) {
        let world = self.world.borrow();
        world.close_connection_abort(peer.connection_id());
    }

    /// The events that the worker would be told now.
    pub fn events(&self) -> Vec<(Token, Ready)> {
        let wait = pin!(self.network.epoll_wait(Some(Duration::ZERO)));
        match poll_once(wait) {
            Poll::Ready(events) => events,
            Poll::Pending => unreachable!("a wait of no time ends at once"),
        }
    }

    /// [`Self::events`], for a worker that watches one socket.
    pub fn only_event(&self) -> Option<Ready> {
        let events = self.events();
        assert!(events.len() <= 1, "one socket has one event: {events:?}");
        events.first().map(|(_, ready)| *ready)
    }

    /// What the worker wrote, and could not leave.
    pub fn unsent(&self, id: ConnectionId) -> usize {
        self.network.kernel().connection(id).unsent
    }

    /// All that a peer can read now, and how its stream ended.
    pub fn read(peer: &mut PeerStream) -> (Vec<u8>, Option<Ending>) {
        let mut cx = Context::from_waker(Waker::noop());
        let mut received = Vec::new();
        let mut buf = [0; 4096];
        loop {
            match Pin::new(&mut *peer).poll_read(&mut cx, &mut buf) {
                Poll::Ready(Ok(0)) => return (received, Some(Ending::Fin)),
                Poll::Ready(Ok(size)) => received.extend(&buf[..size]),
                Poll::Ready(Err(error)) => {
                    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
                    return (received, Some(Ending::Reset));
                }
                Poll::Pending => return (received, None),
            }
        }
    }

    /// A peer writes `bytes`, as far as the network takes them.
    pub fn write(peer: &mut PeerStream, bytes: &[u8]) -> io::Result<usize> {
        let mut cx = Context::from_waker(Waker::noop());
        let mut written = 0;
        while written < bytes.len() {
            match Pin::new(&mut *peer).poll_write(&mut cx, &bytes[written..])? {
                Poll::Ready(size) => written += size,
                Poll::Pending => break,
            }
        }
        Ok(written)
    }

    /// A peer ends its stream, and can still read.
    pub fn end(peer: &mut PeerStream) -> io::Result<()> {
        let mut cx = Context::from_waker(Waker::noop());
        match Pin::new(peer).poll_close(&mut cx)? {
            Poll::Ready(()) => Ok(()),
            Poll::Pending => unreachable!("a simulated stream ends at once"),
        }
    }
}

/// Remembers that it was woken.
#[derive(Default)]
pub struct Bell(AtomicBool);

impl Bell {
    /// Whether it was, since the last call.
    pub fn take(&self) -> bool {
        self.0.swap(false, Ordering::Relaxed)
    }
}

impl Wake for Bell {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub fn poll_once<T>(future: Pin<&mut (impl Future<Output = T> + ?Sized)>) -> Poll<T> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}
