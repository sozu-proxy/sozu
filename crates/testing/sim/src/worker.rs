//! A whole worker held in memory, that serves one HTTP listener.
//!
//! [`Worker`] is `sozu_proto::server::Worker`, the one of production, over the sockets of a
//! [`SimNetwork`]: its event loop, its accept queue, its proxies, its limits, the timer
//! wheel and the metrics. This module is what is around it: the clock, the wait for the
//! events, and a main process that sends it orders and hears the answers. Several of them
//! can share a thread: each has its own timers, metrics, clock and logger
//! ([`GivenThread`]).

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use moonpool_walk::Rng;
use slab::Slab;
use sozu_command_lib::{
    channel::Channel,
    logging::setup_default_logging,
    proto::command::{
        ActivateListener, AddBackend, Cluster, HttpListenerConfig, ListenerType,
        QueryMetricsOptions, RemoveBackend, RequestHttpFrontend, ResponseStatus, ServerConfig,
        SoftStop, WorkerRequest, WorkerResponse, filtered_metrics::Inner as Metric,
        request::RequestType, response_content::ContentType,
    },
    ready::Ready,
};
use sozu_proto::{
    Protocol, Token,
    admission::{BUFFERS_PER_SESSION, TIME_TO_SPEAK},
    backends::BackendMap,
    clock::{self, GivenClock},
    metrics::{METRICS, names},
    pool::Pool,
    runtime::Runtime,
    server::{self, ListenSession, SessionManager, TIMER},
    thread::GivenThread,
    timer,
    turn::{AfterTurn, SharedSession},
};

use sozu_runtime_moonpool::{
    Kernel, Socket,
    in_memory::{FirstWorker, InMemory},
    net::{ConnectionId, SimNetwork},
};

use crate::event_loop;

/// The size of a worker.
#[derive(Debug, Clone)]
pub struct Limits {
    /// How many buffers its sessions share, and how large each is.
    pub buffers: usize,
    pub buffer_size: usize,
    pub connections: usize,
    /// Whether it closes the sessions of clients that it serves to take a new one in,
    /// rather than have that one wait. It always does it with those who said nothing yet.
    pub evicts: bool,
    /// How many connections one client address can hold to one cluster. 0 is no
    /// limit.
    pub connections_per_ip: u64,
}

pub struct Worker {
    network: SimNetwork,
    address: SocketAddr,
    its: RefCell<GivenThread<Its>>,
    /// Its sessions and their buffers. A look at them needs none of the variables of its
    /// thread, and the harness has many between two turns.
    sessions: Rc<RefCell<SessionManager>>,
    pool: Rc<RefCell<Pool>>,
    /// The other end of its channel, and how many orders were sent on it.
    main: RefCell<Channel<WorkerRequest, WorkerResponse, Socket>>,
    orders: Cell<usize>,
    /// Those that were not answered yet.
    unanswered: RefCell<BTreeMap<String, RequestType>>,
    /// It left its event loop.
    is_over: Cell<bool>,
}

/// A worker of production in its event loop, on whatever a harness has it run on. Its clock
/// is the one of its thread, so it lives in a [`GivenThread`].
pub struct Running<R: Runtime<Channel = Socket>> {
    worker: server::Worker<R>,
    /// The descriptor of its end of the channel that its poller watches.
    channel: Socket,
    /// When its wait began, and when it ends if no event does it before. `None` when only an
    /// event can.
    waits_since: Instant,
    wakes_at: Option<Instant>,
    /// The last field, since the others read it.
    clock: GivenClock,
}

/// What a worker has on its thread.
struct Its {
    pool: Rc<RefCell<Pool>>,
    backends: Rc<RefCell<BackendMap>>,
    running: Running<InMemory>,
}

/// The gauges that a worker without any client does not have at 0: how large it is, for
/// how long it has been there, and the tokens that no session holds.
const OF_THE_WORKER: [&str; 9] = [
    names::buffer::CAPACITY,
    names::client::CONNECTIONS_MAX,
    names::process::UPTIME_SECONDS,
    names::server::LIVE,
    names::slab::ACCEPT_THRESHOLD_PERCENT,
    names::slab::CAPACITY,
    names::slab::ENTRIES,
    names::slab::LISTENER_ENTRIES,
    names::slab::USAGE_PERCENT,
];

/// The gauges of what the sessions hold that the worker sets once in a turn.
const SAMPLED: [&str; 2] = [
    names::buffer::USAGE_PERCENT,
    names::client::CONNECTIONS_PERCENT,
];

/// How long a turn takes. The worker tells the clients that came during this turn from
/// those that had the time to speak, so its clock moves from a turn to the next.
const TURN: Duration = Duration::from_micros(1);

/// Room for every order that a harness sends between two turns.
const CHANNEL: usize = 1 << 20;

/// The size that the buffers of the channel start with. They grow with what they hold.
/// A channel clears them when it goes, byte by byte: with one of [`CHANNEL`], a seed
/// spends half its time there.
const CHANNEL_BUFFER: u64 = 4 << 10;

impl<R: Runtime<Channel = Socket>> Running<R> {
    /// Have `worker` begin to wait. `channel` is another descriptor of its end of the
    /// channel to its main process.
    pub fn new(worker: server::Worker<R>, channel: Socket, clock: GivenClock) -> Self {
        channel.watch();
        let mut running = Running {
            worker,
            channel,
            waits_since: clock::now(),
            wakes_at: None,
            clock,
        };
        running.worker.start();
        running.begin_to_wait();
        running
    }

    pub fn worker(&self) -> &server::Worker<R> {
        &self.worker
    }

    fn begin_to_wait(&mut self) {
        let wait = self.worker.before_wait();
        self.waits_since = clock::now();
        self.wakes_at = wait.map(|wait| self.waits_since + wait);
    }

    /// When its wait began. The turn that ends it has heard all that was sent by then, and
    /// judges by this date those who said nothing.
    pub fn waits_since(&self) -> Instant {
        self.waits_since
    }

    /// Let `time` pass.
    pub fn advance(&self, time: Duration) {
        self.clock.advance(time);
    }

    /// How long it waits for an event from now on, `at_most` that long.
    pub fn wait(&self, at_most: Duration) -> Duration {
        self.wakes_at.map_or(at_most, |at| {
            at.saturating_duration_since(clock::now()).min(at_most)
        })
    }

    /// One turn, if one of the `events` of its network, an order or a deadline ends its
    /// wait. A turn that nothing asked for would hide what the worker forgot to wake up for.
    pub fn turn(&mut self, mut events: Vec<(Token, Ready)>) -> Option<AfterTurn> {
        let orders = self.channel.poll();
        if orders != Ready::EMPTY {
            events.insert(0, (Token(0), orders));
        }
        if events.is_empty() && !self.wait(TURN).is_zero() {
            return None;
        }
        let after = self.worker.turn(events);
        self.advance(TURN);
        self.begin_to_wait();
        Some(after)
    }
}

impl<R: Runtime<Channel = Socket>> Drop for Running<R> {
    /// The system takes back all that a process held. Here a session holds its proxy, which
    /// holds the sessions: those that are open would stay for ever.
    fn drop(&mut self) {
        let mut sessions = self.worker.sessions().borrow_mut();
        let tokens: Vec<usize> = sessions.slab.iter().map(|(token, _)| token).collect();
        let open = tokens.into_iter().map(|token| sessions.slab.remove(token));
        let open: Vec<SharedSession> = open.collect();
        // The end of a session may look at the others.
        drop(sessions);
        drop(open);
    }
}

impl Its {
    fn new(network: SimNetwork, channel: Socket, limits: &Limits, seed: u64) -> Self {
        let start = Instant::now();
        let clock = GivenClock::new(start, SystemTime::UNIX_EPOCH);
        TIMER.set(timer::Builder::default().build_at(start));

        // The tokens that `Worker::turn` knows by their number.
        let mut slab: Slab<SharedSession> = Slab::with_capacity(limits.connections * 2);
        for protocol in [Protocol::Channel, Protocol::Timer, Protocol::Metrics] {
            slab.insert(Rc::new(RefCell::new(ListenSession { protocol })));
        }
        let sessions = SessionManager::new(
            slab,
            limits.connections,
            limits.connections_per_ip,
            0,
            0,
            32,
            128,
        );
        let pool = Pool::with_capacity(1, limits.buffers, limits.buffer_size);
        let pool = Rc::new(RefCell::new(pool));
        let backends = Rc::new(RefCell::new(BackendMap::with_seed(seed)));

        let watched = channel.duplicate();
        let worker = server::Worker::new(
            network,
            Channel::with_stream(channel, CHANNEL_BUFFER, CHANNEL as u64),
            FirstWorker,
            sessions,
            Rc::clone(&pool),
            Rc::clone(&backends),
            None,
            None,
            None,
            ServerConfig {
                max_connections: limits.connections as u64,
                evict_on_queue_full: Some(limits.evicts),
                ..Default::default()
            },
            None,
            false,
        );
        let worker = worker.expect("a worker without a kernel has nothing to fail on");
        Its {
            pool,
            backends,
            running: Running::new(worker, watched, clock),
        }
    }
}

impl Worker {
    /// A worker without cluster nor client. `seed` is for the choices of its
    /// load balancers.
    pub fn new(network: SimNetwork, config: HttpListenerConfig, limits: Limits, seed: u64) -> Self {
        let kernel = Kernel {
            sizes: [CHANNEL; 2],
            cuts: false,
            only_changes: false,
        };
        let (here, there) = Socket::pair(kernel, Rng::new(seed));
        let mut its = GivenThread::new(|| Its::new(network.clone(), there, &limits, seed));
        let (sessions, pool) = its.enter(|its| {
            let sessions = Rc::clone(its.running.worker().sessions());
            (sessions, Rc::clone(&its.pool))
        });
        let address = config.address;
        let worker = Worker {
            network,
            address: address.into(),
            its: RefCell::new(its),
            sessions,
            pool,
            main: RefCell::new(Channel::with_stream(here, CHANNEL_BUFFER, CHANNEL as u64)),
            orders: Cell::new(0),
            unanswered: RefCell::default(),
            is_over: Cell::new(false),
        };
        worker.order(RequestType::AddHttpListener(config));
        worker.order(RequestType::ActivateListener(ActivateListener {
            address,
            proxy: ListenerType::Http.into(),
            from_scm: false,
            interface: None,
        }));
        worker
    }

    /// Do `step` on the thread of the worker.
    fn enter<R>(&self, step: impl FnOnce(&mut Its) -> R) -> R {
        self.its.borrow_mut().enter(step)
    }

    /// Write what it logs to the standard output, as much of it as `RUST_LOG` says.
    pub fn log(&self) {
        let logger = self.enter(|_| setup_default_logging(false, "off", "worker"));
        logger.expect("the standard output is there");
    }

    /// The main process sends an order. The worker reads it in its next turn, before
    /// anything else that happened, and [`Self::turn`] checks that it obeys. Nobody gets
    /// an order once the worker is gone.
    fn order(&self, content: RequestType) {
        if self.is_over() {
            return;
        }
        let id = format!("order-{}", self.orders.get());
        self.orders.set(self.orders.get() + 1);
        let request = WorkerRequest::new(id.to_owned(), content.to_owned().into());
        let mut main = self.main.borrow_mut();
        main.write_message(&request).expect("room for an order");
        main.handle_events(Ready::WRITABLE);
        main.writable().expect("the worker is there");
        self.unanswered.borrow_mut().insert(id, content);
    }

    /// The main process reads what the worker answered.
    fn hear(&self) {
        let mut main = self.main.borrow_mut();
        main.handle_events(Ready::READABLE);
        main.readable().expect("the worker is there");
        while let Ok(answer) = main.read_message() {
            let mut unanswered = self.unanswered.borrow_mut();
            let Some(order) = unanswered.get(&answer.id) else {
                // An event, such as a backend that went down.
                continue;
            };
            match answer.status() {
                ResponseStatus::Processing => {}
                ResponseStatus::Ok => {
                    unanswered.remove(&answer.id);
                }
                ResponseStatus::Failure => panic!("{order:?} is refused: {}", answer.message),
            }
        }
    }

    /// Let `time` pass.
    pub fn advance(&self, time: Duration) {
        self.enter(|its| its.running.advance(time));
    }

    pub fn add_cluster(&self, cluster: Cluster) {
        self.order(RequestType::AddCluster(cluster));
    }

    pub fn add_frontend(&self, frontend: RequestHttpFrontend) {
        self.order(RequestType::AddHttpFrontend(frontend));
    }

    pub fn add_backend(&self, cluster: &str, id: &str, address: SocketAddr) {
        self.cap_backend(cluster, id, address, None);
    }

    /// The same for a backend that may have `cap` connections, if there is a limit. One
    /// that is there already gets this limit.
    pub fn cap_backend(&self, cluster: &str, id: &str, address: SocketAddr, cap: Option<usize>) {
        self.order(RequestType::AddBackend(AddBackend {
            cluster_id: cluster.to_owned(),
            backend_id: id.to_owned(),
            address: address.into(),
            max_connections: cap.map(|cap| cap as u32),
            ..Default::default()
        }));
    }

    pub fn remove_backend(&self, cluster: &str, id: &str, address: SocketAddr) {
        self.order(RequestType::RemoveBackend(RemoveBackend {
            cluster_id: cluster.to_owned(),
            backend_id: id.to_owned(),
            address: address.into(),
        }));
    }

    /// A client connects from `peer`. The worker accepts it in its next turn, when it has
    /// room. `None` when nobody listens any more.
    pub fn connect(&self, peer: SocketAddr) -> Option<ConnectionId> {
        self.network.connect(peer, self.address).ok()
    }

    /// One turn of its event loop, if an event or a deadline ends its wait. The answer says
    /// whether there may be something else to do now.
    pub fn turn(&self) -> bool {
        if self.is_over.get() {
            return false;
        }
        let events = self.network.epoll_wait();
        let after = self.enter(|its| its.running.turn(events));
        self.is_over.set(after == Some(AfterTurn::Stop));
        if after.is_some() {
            self.hear();
        }
        after.is_some() || !self.network.is_quiet()
    }

    /// How long it waits for an event from now on, `at_most` that long.
    pub fn wait(&self, at_most: Duration) -> Duration {
        match self.is_over() {
            true => at_most,
            false => self.enter(|its| its.running.wait(at_most)),
        }
    }

    /// Whether there is something to do without waiting for an event.
    pub fn is_due(&self) -> bool {
        self.wait(Duration::from_secs(1)).is_zero()
    }

    /// Take no other client, and stop once those that it has are done.
    pub fn stop(&self) {
        self.order(RequestType::SoftStop(SoftStop {}));
    }

    /// Whether it left its event loop.
    pub fn is_over(&self) -> bool {
        self.is_over.get()
    }

    /// Every session closed. None may have left a timer, nor an order without its answer.
    pub fn check_nothing_waits(&self) {
        let left = self.enter(|_| {
            let far = clock::now() + Duration::from_secs(3_600);
            TIMER.with_borrow_mut(|timer| timer.poll_at(far))
        });
        assert_eq!(left, None, "a timer outlived every session");
        let unanswered = self.unanswered.borrow();
        assert!(unanswered.is_empty(), "no answer to {unanswered:?}");
    }

    /// Whether it has room for one more client, or can make some. Once it had all the
    /// connections that it may have, it waits to be under nine tenths of them
    /// (`SessionManager::decr`). Until then it lets a client in for each one that it can
    /// close because it said nothing in time. Each connection to a backend takes a token
    /// too, and there is no room while they hold too many (`SessionManager::at_capacity`).
    pub fn has_room(&self) -> bool {
        self.enter(|its| {
            let sessions = its.running.worker().sessions().borrow();
            let free = its.pool.borrow().available();
            let has_tokens =
                |back: usize| sessions.session_slots() - back < sessions.accept_slab_threshold();
            if sessions.nb_connections < sessions.max_connections * 9 / 10
                && free >= BUFFERS_PER_SESSION
                && has_tokens(0)
            {
                return true;
            }
            // The buffers of those that it can close, one token each.
            let mut closable = Vec::new();
            for (_, session) in sessions.slab.iter() {
                let session = session.borrow();
                let since = session.silent_since();
                if since.is_some_and(|since| clock::now() - since > TIME_TO_SPEAK) {
                    closable.push(session.pool_buffers());
                }
            }
            !closable.is_empty()
                && free + closable.iter().sum::<usize>() >= BUFFERS_PER_SESSION
                && has_tokens(closable.len())
        })
    }

    /// Look at the sessions of the worker.
    fn look<R>(&self, at: impl FnOnce(&SessionManager) -> R) -> R {
        at(&self.sessions.borrow())
    }

    /// How many clients the worker serves, and how many tokens they hold with those
    /// of their backends. The connections at rest are of no client
    /// ([`Self::idle_connections`]).
    pub fn sessions(&self) -> (usize, usize) {
        let its_own = [
            Protocol::Channel,
            Protocol::Timer,
            Protocol::Metrics,
            Protocol::HTTPListen,
            Protocol::IdleBackends,
        ];
        self.look(|sessions| {
            let held = sessions.slab.iter();
            let held = held.filter(|(_, session)| !its_own.contains(&session.borrow().protocol()));
            (sessions.nb_connections, held.count())
        })
    }

    /// How many connections to backends the worker keeps, that no session holds.
    pub fn idle_connections(&self) -> usize {
        self.look(SessionManager::idle_slots)
    }

    /// Whether `token` is that of one of them.
    pub fn is_idle_connection(&self, token: Token) -> bool {
        self.look(|sessions| {
            let owner = sessions.slab.get(token.0);
            owner.is_some_and(|owner| owner.borrow().protocol() == Protocol::IdleBackends)
        })
    }

    /// Whether a session still counts for `client` against the limit of `cluster`
    /// ([`Limits::connections_per_ip`]).
    pub fn counts(&self, client: IpAddr, cluster: &str) -> bool {
        let nobody = Token(usize::MAX);
        self.look(|sessions| sessions.cluster_ip_at_limit(nobody, cluster, &client, Some(1)))
    }

    /// How many buffers its sessions hold.
    pub fn buffers_in_use(&self) -> usize {
        self.pool.borrow().inner.used()
    }

    /// How many the session of a client says that it holds. A worker short of buffers
    /// relies on that to choose the sessions that it closes
    /// (`Worker::make_room_to_serve`).
    pub fn buffers_of(&self, client: ConnectionId) -> usize {
        let token = self.network.connection(client).token;
        self.look(|sessions| {
            let session = token.and_then(|token| sessions.slab.get(token.0));
            session.map_or(0, |session| session.borrow().pool_buffers())
        })
    }

    /// Whether the session of `client` holds buffers for a client that said nothing yet. It
    /// is the first to go when a request lacks one.
    pub fn is_silent_holder(&self, client: ConnectionId) -> bool {
        let token = self.network.connection(client).token;
        self.look(|sessions| {
            let session = token.and_then(|token| sessions.slab.get(token.0));
            session.is_some_and(|session| {
                let session = session.borrow();
                session.silent_since().is_some() && session.pool_buffers() > 0
            })
        })
    }

    /// The backends, to look at what they count.
    pub fn backends(&self) -> Rc<RefCell<BackendMap>> {
        self.enter(|its| Rc::clone(&its.backends))
    }

    /// The value of a counter of the whole worker.
    pub fn count(&self, name: &str) -> i64 {
        let [value] = self.counts_of([name]);
        value
    }

    /// The values of these counters of the whole worker. Each call goes over all the
    /// metrics that it has.
    pub fn counts_of<const N: usize>(&self, names: [&str; N]) -> [i64; N] {
        let mut metrics = self.enter(|_| event_loop::metrics(&names));
        names.map(|name| metrics.remove(name).unwrap_or(0))
    }

    /// The gauges that are not at 0: those of the worker, of its clusters and of their
    /// backends. Those that tell which backends are there say nothing of the sessions, nor
    /// do those that tell the size of the worker (`OF_THE_WORKER`), so they are left out,
    /// and so is the one that every pool of the process shares: see
    /// [`Self::buffers_in_use`]. The last turn of a worker that stops closes its last
    /// session behind the look at those of `SAMPLED`.
    pub fn gauges(&self) -> Vec<(String, u64)> {
        let mut gauges = Vec::new();
        for (cluster, backend, name, metric) in self.metrics(Vec::new()) {
            let of_backends = name == names::backend::AVAILABLE
                || name.starts_with("cluster.") && name.ends_with("_backends");
            let shared = name == names::buffer::IN_USE;
            if let Metric::Gauge(value @ 1..) = metric
                && !of_backends
                && !shared
                && !OF_THE_WORKER.contains(&&*name)
                && !(self.is_over() && SAMPLED.contains(&&*name))
            {
                gauges.push((format!("{cluster} {backend} {name}"), value));
            }
        }
        gauges
    }

    /// How many requests the worker logged with each of `statuses`, for each cluster:
    /// `""` is for those that no cluster answered.
    pub fn logged(&self, statuses: &[u16]) -> BTreeMap<(String, u16), i64> {
        let name = |status: &u16| format!("http.status.{status}");
        let status_of = |its: &str| statuses.iter().find(|status| name(status) == its);
        let mut logged = BTreeMap::new();
        for (cluster, _, its, metric) in self.metrics(statuses.iter().map(name).collect()) {
            if let (Metric::Count(count), Some(status)) = (metric, status_of(&its)) {
                *logged.entry((cluster, *status)).or_default() += count;
            }
        }
        logged
    }

    /// The metrics called `names`, or all of them for no name: the cluster and the backend
    /// that each is about, `""` for none, its name and its value.
    fn metrics(&self, names: Vec<String>) -> Vec<(String, String, String, Metric)> {
        let options = QueryMetricsOptions {
            metric_names: names,
            ..Default::default()
        };
        let answer = self.enter(|_| METRICS.with_borrow_mut(|metrics| metrics.query(&options)));
        let Some(ContentType::WorkerMetrics(metrics)) =
            answer.expect("the metrics are on").content_type
        else {
            panic!("the metrics of a worker");
        };
        let mut owners = vec![(String::new(), String::new(), metrics.proxy)];
        for (id, cluster) in metrics.clusters {
            for backend in cluster.backends {
                owners.push((id.clone(), backend.backend_id, backend.metrics));
            }
            owners.push((id, String::new(), cluster.cluster));
        }
        let mut all = Vec::new();
        for (cluster, backend, metrics) in owners {
            for (name, metric) in metrics {
                let value = metric.inner.expect("a metric has a value");
                all.push((cluster.clone(), backend.clone(), name, value));
            }
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, net::Ipv4Addr, thread};

    use moonpool_walk::Rng;
    use sozu_command_lib::{
        config::ListenerBuilder,
        proto::command::{Cluster, PathRule, RequestHttpFrontend, RulePosition, SocketAddress},
    };
    use sozu_runtime_moonpool::net::{ConnectionView, Phase, SimNetwork};

    use super::{Duration, IpAddr, Limits, SocketAddr, Worker};
    use crate::{Text, campaign_seeds, env_usize, seed_base};

    const CLUSTER: &str = "one.test";
    const BACKEND: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 1)), 80);
    const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: one.test\r\n\r\n";
    const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    const STEPS: usize = 200;

    /// A worker, with clients and a backend that move at random.
    struct World {
        worker: Worker,
        rng: Rng,
        has_backend: bool,
    }

    impl World {
        fn new(seed: u64) -> Self {
            let mut rng = Rng::new(seed);
            let address = SocketAddress::new_v4(192, 0, 2, 1, 80);
            let mut config = ListenerBuilder::new_http(address)
                .to_http(None)
                .expect("a valid listener");
            let mut seconds = || 1 + rng.below(5) as u32;
            config.front_timeout = seconds();
            config.back_timeout = seconds();
            config.request_timeout = seconds();
            config.connect_timeout = seconds();
            let limits = Limits {
                buffers: 100,
                buffer_size: 4096,
                connections: 100,
                evicts: false,
                connections_per_ip: 0,
            };
            let worker = Worker::new(SimNetwork::new(3000, 3000), config, limits, seed);
            worker.add_cluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                ..Default::default()
            });
            worker.add_frontend(RequestHttpFrontend {
                cluster_id: Some(CLUSTER.to_owned()),
                address,
                hostname: CLUSTER.to_owned(),
                path: PathRule::prefix(String::from("/")),
                position: RulePosition::Tree.into(),
                ..Default::default()
            });
            World {
                worker,
                rng,
                has_backend: false,
            }
        }

        /// Somebody moves, then the worker does all that it has to. What they all can see of
        /// it.
        fn step(&mut self) -> Vec<String> {
            let World { worker, rng, .. } = self;
            let network = worker.network.clone();
            let connections = network.connections();
            let opened = connections.len() as u16;
            let open = connections.into_iter().filter(|(_, its)| its.held);
            let (backends, clients): (Vec<_>, Vec<_>) = open.partition(|(_, its)| its.dialed);
            let mut story = Vec::new();
            match rng.below(8) {
                0 => {
                    let client = (Ipv4Addr::new(198, 51, 100, 1), 4000 + opened);
                    worker.connect(client.into());
                }
                1..4 => {
                    // It goes on where it was, with a request behind the other.
                    if let Some((client, its)) = rng.pick(&clients) {
                        let sent = its.read + its.unread;
                        let rest = &REQUEST[sent % REQUEST.len()..];
                        let piece = 1 + rng.below(rest.len() as u64) as usize;
                        network.send(*client, &rest[..piece]);
                    }
                }
                4 => {
                    let silent = |(_, its): &&(_, ConnectionView)| its.phase == Phase::Connecting;
                    for (backend, _) in backends.iter().filter(silent) {
                        network.establish(*backend);
                    }
                }
                5 => {
                    for (backend, _) in backends {
                        let request = Text(network.receive(backend, usize::MAX));
                        if !request.is_empty() {
                            story.push(format!("{backend:?} hears {request:?}"));
                            network.send(backend, RESPONSE);
                        }
                    }
                }
                6 => {
                    self.has_backend = !self.has_backend;
                    match self.has_backend {
                        true => worker.add_backend(CLUSTER, "it", BACKEND),
                        false => worker.remove_backend(CLUSTER, "it", BACKEND),
                    }
                }
                _ => worker.advance(worker.wait(Duration::from_secs(1))),
            }
            while worker.turn() {}

            for (connection, its) in network.connections() {
                story.push(format!("{connection:?} is {its:?}"));
                if !its.dialed {
                    let answer = Text(network.receive(connection, usize::MAX));
                    story.push(format!("{connection:?} hears {answer:?}"));
                }
            }
            story.push(format!("it waits {:?}", worker.wait(Duration::MAX)));
            // It goes over histograms, which is slow.
            if rng.chance(1, 20) {
                let metrics = worker.metrics(Vec::new()).into_iter();
                story.extend(metrics.map(|metric| format!("it counts {metric:?}")));
            }
            story
        }
    }

    /// Two workers that take turns on one thread, and leave it one after the other, against
    /// each of them alone on its own. `SOZU_TWO_WORKERS_SIM_SEEDS` says how many times.
    ///
    /// TO SEE THIS RED: leave `timer`, `metrics` or `clock` out of `Variables::swap`
    /// (`crates/proto/src/thread.rs`).
    #[test]
    fn two_workers_on_a_thread_do_what_each_does_alone() {
        let count = env_usize("SOZU_TWO_WORKERS_SIM_SEEDS").unwrap_or(16);
        let mut unheard = BTreeSet::from(["200", "408", "503", "504"]);
        for seed in campaign_seeds(seed_base(), count) {
            let seeds = [2 * seed, 2 * seed + 1];
            let mut alone = seeds.map(|seed| {
                let life = move || {
                    let mut world = World::new(seed);
                    (0..STEPS).map(|_| world.step()).collect::<Vec<_>>()
                };
                thread::spawn(life).join().expect("a life").into_iter()
            });
            let mut worlds = seeds.map(World::new).map(Some);
            let mut turns = Rng::new(seed);
            while worlds.iter().any(Option::is_some) {
                let nth = turns.below(2) as usize;
                let Some(world) = &mut worlds[nth] else {
                    continue;
                };
                let Some(alone) = alone[nth].next() else {
                    worlds[nth] = None;
                    continue;
                };
                let together = world.step();
                let mut lines = together.iter().zip(&alone);
                assert!(
                    together == alone,
                    "worker {nth} of seed {seed:#x}: {:#?}",
                    lines.find(|(together, alone)| together != alone)
                );
                let alone = alone.concat();
                unheard.retain(|status| !alone.contains(&format!("HTTP/1.1 {status} ")));
            }
        }
        assert!(unheard.is_empty(), "nobody hears {unheard:?}");
    }
}
