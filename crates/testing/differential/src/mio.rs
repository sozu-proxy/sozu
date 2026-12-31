//! A worker as in production, `Server` on mio, with its peers on tokio.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdListener, TcpStream as StdStream},
    os::{
        fd::{AsRawFd, IntoRawFd},
        unix::net::UnixStream,
    },
    rc::Rc,
    thread::{self, JoinHandle},
    time::Duration,
};

use moonpool_core::{LocalNetworkProvider, LocalTcpListener, Providers, TokioProviders};
use socket2::{Domain, SockRef, Socket, Type};
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        ListenerType, ResponseStatus, WorkerRequest, WorkerResponse, request::RequestType,
    },
    ready::Ready,
    scm_socket::{Listeners, ScmSocket},
};
use sozu_lib::server::Server;

use crate::{
    Places, Record, Scenario, Traffic, World,
    changes::{BACKENDS, FRONTS},
    orders::{initial_state, server_config, set_logs},
    play::{self, Sites, Stream, play},
};

const WORKER: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
const BACKENDS_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));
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
        let listener = async || {
            let any_port = SocketAddr::new(BACKENDS_IP, 0).to_string();
            let listener = LocalNetworkProvider::bind(&network, &any_port).await;
            listener.expect("a free port")
        };
        let backends = listener().await;
        let backend = LocalTcpListener::local_addr(&backends).expect("an address");
        let sites: [_; BACKENDS] = [listener().await, listener().await, listener().await];

        // The worker inherits its socket, so nobody can take its port meanwhile.
        let front = StdListener::bind((WORKER, 0)).expect("a free port");
        front.set_nonblocking(true).expect("a socket of its own");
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
        let at = |socket: &Socket| {
            let address = socket.local_addr().expect("an address").as_socket();
            address.expect("an address")
        };
        let nobody = take(BACKENDS_IP);
        let nobody_at = at(&nobody);
        let ports: [_; FRONTS] = std::array::from_fn(|_| take(WORKER));
        let _who_fills_its_queue = scenario.has_a_backend_that_never_accepts().then(|| {
            nobody.listen(0).expect("a bound socket");
            StdStream::connect(nobody_at).expect("room for one")
        });

        let places = Places {
            front: front.local_addr().expect("an address"),
            backend: backend.parse().expect("an address"),
            nobody: nobody_at,
            clients: CLIENTS,
            sites: Sites {
                fronts: ports.each_ref().map(at),
                backends: sites.each_ref().map(|its| {
                    let at = LocalTcpListener::local_addr(its).expect("an address");
                    at.parse().expect("an address")
                }),
            },
        };
        let worker = Worker::start(scenario, &places, front);
        let world = World::new(providers, places, Rc::new(reset), PATIENCE);
        play(&world, scenario, backends, sites, worker).await
    })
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
    _scm: ScmSocket,
}

impl Worker {
    fn start(scenario: &Scenario, places: &Places, front: StdListener) -> Self {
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
            _ => vec![(places.front.into(), front.as_raw_fd())],
        };
        match scenario.traffic.listener() {
            ListenerType::Http => listeners.http = inherited,
            ListenerType::Https => listeners.tls = inherited,
            ListenerType::Tcp => listeners.tcp = inherited,
            ListenerType::Udp => unreachable!("no scenario has it"),
        }
        scm.send_listeners(&listeners).expect("a socket to send on");
        let thread = thread::spawn(move || {
            set_logs("MIO");
            let server = Server::try_new_from_config(its_channel, its_scm, config, state, false);
            server.expect("a worker").run();
        });
        Worker {
            channel,
            thread,
            asked: 0,
            _scm: scm,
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
            self.channel
                .handle_events(Ready::READABLE | Ready::WRITABLE);
            let moved = self.channel.run();
            while let Ok(answer) = self.channel.read_message() {
                if answer.id == id && answer.status() != ResponseStatus::Processing {
                    return answer;
                }
            }
            moved.expect("a worker that answers");
            tokio::time::sleep(A_WHILE).await;
        }
    }

    async fn gone(self) {
        while !self.thread.is_finished() {
            tokio::time::sleep(A_WHILE).await;
        }
        self.thread.join().expect("a worker does not panic");
    }
}
