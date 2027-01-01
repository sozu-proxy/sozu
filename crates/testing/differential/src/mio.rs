//! A worker as in production, `Server` on mio, with its peers on tokio.

use std::{
    io::ErrorKind,
    mem,
    net::{
        IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdListener, TcpStream as StdStream, UdpSocket,
    },
    os::{
        fd::{AsRawFd, IntoRawFd},
        unix::net::UnixStream,
    },
    rc::Rc,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};

use moonpool_core::{LocalNetworkProvider, LocalTcpListener, Providers, TokioProviders};
use moonpool_walk::Rng;
use socket2::{Domain, SockRef, Socket, Type};
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        Event, ListenerType, ProtobufAccessLog, ResponseStatus, WorkerRequest, WorkerResponse,
        request::RequestType, response_content::ContentType,
    },
    ready::Ready,
    scm_socket::{Listeners, ScmSocket},
};
use sozu_lib::server::Server;
use tokio::io::unix::AsyncFd;

use crate::{
    Places, Record, Scenario, Traffic, World,
    changes::{BACKENDS, FRONTS},
    logs::AccessLog,
    orders::{initial_state, server_config},
    play::{self, Sites, Stream, play},
    scenario::ROOMS,
};

const WORKER: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
/// Where Linux connects from, to any address of the loopback.
const CLIENTS: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// How long a peer waits before it says that the worker is stuck.
const PATIENCE: Duration = Duration::from_secs(20);

/// How long the main process waits before it looks for an answer again.
const A_WHILE: Duration = Duration::from_millis(1);

/// Play `scenario`, in real time.
pub fn run(scenario: &Scenario) -> Record {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let providers = TokioProviders::new();
        let network = Providers::network(&providers).clone();
        let listen = async |at: SocketAddr| {
            let listener = LocalNetworkProvider::bind(&network, &at.to_string()).await;
            listener.expect("a free port")
        };
        let any_port = |machine| SocketAddr::new(backend_ip(machine), 0);
        let backends = listen(any_port(0)).await;
        let backend = LocalTcpListener::local_addr(&backends).expect("an address");
        let mut sites: [_; BACKENDS] = [
            listen(any_port(0)).await,
            listen(any_port(1)).await,
            listen(any_port(2)).await,
        ];
        let beside = beside();

        // The worker inherits its socket, so nobody can take its port meanwhile.
        let front = StdListener::bind((WORKER, 0)).expect("a free port");
        front.set_nonblocking(true).expect("a socket of its own");
        // A connection has the room of its listener. Without a limit the loopback, whose segments
        // are long, gives it megabytes, and no answer ever waits for a client. Linux doubles what
        // it is told.
        let room = ROOMS[Rng::new(scenario.seed ^ 0x6d_696f).below(3) as usize];
        let sized = SockRef::from(&front).set_send_buffer_size(room / 2);
        sized.expect("a socket of its own");
        // A port that is taken and that nobody listens on refuses connections. One whose queue
        // is full ignores them.
        let take = |ip| {
            let socket = Socket::new(Domain::IPV4, Type::STREAM, None).expect("a socket");
            // The worker listens there too, when it is told to.
            socket.set_reuse_port(true).expect("a socket of its own");
            let any_port = SocketAddr::new(ip, 0);
            socket.bind(&any_port.into()).expect("a free port");
            socket
        };
        let nobody = take(backend_ip(0));
        let nobody_at = at(&nobody);
        let ports: [_; FRONTS] = std::array::from_fn(|_| take(WORKER));
        let _who_fills_its_queue = scenario.has_a_backend_that_never_accepts().then(|| {
            nobody.listen(0).expect("a bound socket");
            StdStream::connect(nobody_at).expect("room for one")
        });

        let mut places = Places {
            front: front.local_addr().expect("an address"),
            backend: backend.parse().expect("an address"),
            nobody: nobody_at,
            clients: CLIENTS,
            senders: None,
            sites: Sites {
                fronts: ports.each_ref().map(at),
                backends: sites.each_ref().map(|its| {
                    let at = LocalTcpListener::local_addr(its).expect("an address");
                    at.parse().expect("an address")
                }),
                beside: at(&beside[0]).port(),
            },
        };
        let (wrote, logs) = mpsc::channel();
        let mut _its_network = None;
        if let Some(network) = scenario.network() {
            _its_network = Some(keep(network).await);
            let [first, second, third] = network;
            let worker = Ipv4Addr::new(first, second, third, 1);
            places.are_on(network, worker.into());
            // Where a backend hears datagrams, a probe may still open a connection.
            for (listens, at) in sites.iter_mut().zip(places.sites.backends) {
                *listens = listen(at).await;
            }
        }
        let world = World::new(providers, places, Rc::new(reset), PATIENCE, false);
        let start = || Worker::start(scenario, &places, front, wrote);
        let record = play(&world, &OnLinux, scenario, backends, sites, start).await;
        let logs = logs.recv().expect("a worker that is over");
        world.judge(record, &logs, scenario)
    })
}

/// Have a network of the loopback, with all its ports, as long as what this gives lives. A
/// port of UDP cannot be kept for a worker that opens it later: whoever keeps it gets some
/// of its datagrams.
async fn keep([first, second, third]: [u8; 3]) -> StdListener {
    /// Any number, the same for every process.
    const PORT: u16 = 4_321;
    let keeper = Ipv4Addr::new(first, second, third, 1);
    loop {
        match StdListener::bind((keeper, PORT)) {
            Ok(keeper) => return keeper,
            // Another run has it.
            Err(_) => tokio::time::sleep(A_WHILE).await,
        }
    }
}

/// The datagrams of Linux.
struct OnLinux;

impl play::Udp for OnLinux {
    type Socket = AsyncFd<UdpSocket>;

    fn open(&self, address: SocketAddr) -> Self::Socket {
        let socket = UdpSocket::bind(address).expect("a free address");
        socket.set_nonblocking(true).expect("a socket of its own");
        // SAFETY: the socket owns its descriptor, and nothing replaces nor closes it while
        // the `AsyncFd` has it.
        let socket = unsafe { AsyncFd::register(socket) };
        socket.expect("a runtime")
    }
}

impl play::Datagrams for AsyncFd<UdpSocket> {
    fn send(&self, payload: &[u8], to: SocketAddr) {
        let sent = self.get_ref().send_to(payload, to);
        assert_eq!(sent.expect("room"), payload.len());
    }

    fn take(&self, buffer: &mut [u8]) -> Option<(usize, SocketAddr)> {
        let received = self.get_ref().recv_from(buffer);
        match received {
            Err(error) if error.kind() == ErrorKind::WouldBlock => None,
            received => Some(received.expect("a bound socket")),
        }
    }

    async fn wait(&self, buffer: &mut [u8]) -> (usize, SocketAddr) {
        loop {
            let mut ready = self.readable().await.expect("a runtime");
            if let Ok(received) = ready.try_io(|its| its.get_ref().recv_from(buffer)) {
                return received.expect("a bound socket");
            }
        }
    }
}

/// The address of a machine that serves.
fn backend_ip(machine: u8) -> IpAddr {
    Ipv4Addr::new(127, 0, 0, 3 + machine).into()
}

fn at(socket: &Socket) -> SocketAddr {
    let address = socket.local_addr().expect("an address").as_socket();
    address.expect("an address")
}

/// Take a port that is free on every machine of the backends, for as long as these live. A
/// listener may come there too.
fn beside() -> [Socket; BACKENDS] {
    let take = |machine: u8, port: u16| {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).expect("a socket");
        // Nobody listens on this one, so another that says the same may.
        socket.set_reuse_address(true).expect("a socket of its own");
        let place = SocketAddr::new(backend_ip(machine), port);
        socket.bind(&place.into()).map(|()| socket)
    };
    loop {
        let first = take(0, 0).expect("a free port");
        let port = at(&first).port();
        if let (Ok(second), Ok(third)) = (take(1, port), take(2, port)) {
            return [first, second, third];
        }
    }
}

/// Close a connection so that its peer hears a reset.
fn reset(stream: Stream<TokioProviders>) {
    let socket = SockRef::from(stream.get_ref());
    let set = socket.set_linger(Some(Duration::ZERO));
    set.expect("a connected socket");
}

/// The thread of a worker, seen from its main process.
struct Worker {
    channel: Channel<WorkerRequest, WorkerResponse>,
    thread: JoinHandle<()>,
    asked: usize,
    news: Vec<Event>,
    _scm: ScmSocket,
}

impl Worker {
    /// What it logs of its requests goes to `wrote`, once it is over.
    fn start(
        scenario: &Scenario,
        places: &Places,
        front: StdListener,
        wrote: mpsc::Sender<Vec<ProtobufAccessLog>>,
    ) -> Self {
        let config = server_config(scenario);
        let state = initial_state(scenario, places, true);
        let sizes = (config.command_buffer_size, config.max_command_buffer_size);
        let (mut channel, its_channel) = Channel::generate(sizes.0, sizes.1).expect("a channel");
        channel.nonblocking().expect("a socket of its own");
        let (scm, its_scm) = UnixStream::pair().expect("a pair of sockets");
        let scm = ScmSocket::new(scm.into_raw_fd()).expect("a socket");
        let its_scm = ScmSocket::new(its_scm.into_raw_fd()).expect("a socket");
        let mut listeners = Listeners::default();
        let inherited = match &scenario.traffic {
            // It opens its sockets when it is told to.
            Traffic::Changed(_) => Vec::new(),
            traffic if traffic.listener() == ListenerType::Udp => Vec::new(),
            _ => vec![(places.front.into(), front.as_raw_fd())],
        };
        match scenario.traffic.listener() {
            ListenerType::Http => listeners.http = inherited,
            ListenerType::Https => listeners.tls = inherited,
            ListenerType::Tcp => listeners.tcp = inherited,
            ListenerType::Udp => listeners.udp = inherited,
        }
        scm.send_listeners(&listeners).expect("a socket to send on");
        let thread = thread::spawn(move || {
            let log = AccessLog::start("MIO");
            let server = Server::try_new_from_config(its_channel, its_scm, config, state, false);
            server.expect("a worker").run();
            wrote.send(log.end()).expect("a test that waits");
        });
        Worker {
            channel,
            thread,
            asked: 0,
            news: Vec::new(),
            _scm: scm,
        }
    }

    /// Move what waits in the channel. `false` when the worker is not there any more.
    fn exchange(&mut self) -> bool {
        self.channel
            .handle_events(Ready::READABLE | Ready::WRITABLE);
        self.channel.run().is_ok()
    }

    /// The end of an order among what came, and the events before it go to the news.
    fn next_answer(&mut self) -> Option<WorkerResponse> {
        loop {
            let answer = self.channel.read_message().ok()?;
            if answer.status() != ResponseStatus::Processing {
                return Some(answer);
            }
            let content = answer.content.and_then(|content| content.content_type);
            if let Some(ContentType::Event(event)) = content {
                self.news.push(event);
            }
        }
    }
}

impl play::Worker for Worker {
    async fn ask(&mut self, order: RequestType) -> WorkerResponse {
        self.asked += 1;
        let id = format!("{}", self.asked);
        let request = WorkerRequest::new(id.clone(), order.into());
        self.channel.write_message(&request).expect("a worker");
        // The peers go on meanwhile: a worker that stops waits for them.
        loop {
            let is_there = self.exchange();
            while let Some(answer) = self.next_answer() {
                if answer.id == id {
                    return answer;
                }
            }
            assert!(is_there, "a worker answers");
            tokio::time::sleep(A_WHILE).await;
        }
    }

    fn news(&mut self) -> Vec<Event> {
        self.exchange();
        while self.next_answer().is_some() {}
        mem::take(&mut self.news)
    }

    async fn gone(self) {
        while !self.thread.is_finished() {
            tokio::time::sleep(A_WHILE).await;
        }
        self.thread.join().expect("a worker does not panic");
    }
}
