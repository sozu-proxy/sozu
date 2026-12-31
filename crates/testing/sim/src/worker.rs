//! A whole worker held in memory, that serves one HTTP listener.
//!
//! [`Worker`] is `sozu_proto::server::Worker`, the one of production, over the sockets of a
//! [`SimNetwork`]: its event loop, its accept queue, its proxies, its limits, the timer
//! wheel and the metrics. This module is what is around it: the clock, the wait for the
//! events, and a main process that sends it orders and hears the answers.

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
    server::{self, ListenSession, QUEUE, SessionManager, TIMER},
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
    worker: RefCell<server::Worker<InMemory>>,
    /// The descriptor of its end of the channel that its poller watches.
    channel: Socket,
    /// The other end, and how many orders were sent on it.
    main: RefCell<Channel<WorkerRequest, WorkerResponse, Socket>>,
    orders: Cell<usize>,
    /// Those that were not answered yet.
    unanswered: RefCell<BTreeMap<String, RequestType>>,
    /// When its wait ends if no event does it before. `None` when only an event can.
    wakes_at: Cell<Option<Instant>>,
    /// It left its event loop.
    is_over: Cell<bool>,
    sessions: Rc<RefCell<SessionManager>>,
    pool: Rc<RefCell<Pool>>,
    backends: Rc<RefCell<BackendMap>>,
    /// The last field, since the others read it.
    clock: GivenClock,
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

impl Worker {
    /// A worker without cluster nor client. `seed` is for the choices of its
    /// load balancers. The timers, the metrics and the clock belong to the thread, so
    /// a thread holds one worker at a time.
    pub fn new(network: SimNetwork, config: HttpListenerConfig, limits: Limits, seed: u64) -> Self {
        QUEUE.take();
        let start = Instant::now();
        let clock = GivenClock::new(start, SystemTime::UNIX_EPOCH);
        TIMER.set(timer::Builder::default().build_at(start));
        METRICS.with_borrow_mut(|metrics| metrics.clear_local());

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

        let kernel = Kernel {
            sizes: [CHANNEL; 2],
            cuts: false,
            only_changes: false,
        };
        let (here, there) = Socket::pair(kernel, Rng::new(seed));
        let channel = there.duplicate();
        channel.watch();
        let worker = server::Worker::new(
            network.clone(),
            Channel::with_stream(there, CHANNEL_BUFFER, CHANNEL as u64),
            FirstWorker,
            Rc::clone(&sessions),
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
        let mut worker = worker.expect("a worker without a kernel has nothing to fail on");
        worker.start();
        let wait = worker.before_wait();

        let address = config.address;
        let its = Worker {
            network,
            address: address.into(),
            worker: RefCell::new(worker),
            channel,
            main: RefCell::new(Channel::with_stream(here, CHANNEL_BUFFER, CHANNEL as u64)),
            orders: Cell::new(0),
            unanswered: RefCell::default(),
            wakes_at: Cell::new(wait.map(|wait| clock::now() + wait)),
            is_over: Cell::new(false),
            sessions,
            pool,
            backends,
            clock,
        };
        its.order(RequestType::AddHttpListener(config));
        its.order(RequestType::ActivateListener(ActivateListener {
            address,
            proxy: ListenerType::Http.into(),
            from_scm: false,
            interface: None,
        }));
        its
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
        self.clock.advance(time);
    }

    pub fn add_cluster(&self, cluster: Cluster) {
        self.order(RequestType::AddCluster(cluster));
    }

    pub fn add_frontend(&self, frontend: RequestHttpFrontend) {
        self.order(RequestType::AddHttpFrontend(frontend));
    }

    pub fn add_backend(&self, cluster: &str, id: &str, address: SocketAddr) {
        self.order(RequestType::AddBackend(AddBackend {
            cluster_id: cluster.to_owned(),
            backend_id: id.to_owned(),
            address: address.into(),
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
        let mut events = self.network.epoll_wait();
        let orders = self.channel.poll();
        if orders != Ready::EMPTY {
            events.insert(0, (Token(0), orders));
        }
        if events.is_empty() && !self.is_due() {
            // A turn that nothing asked for would hide what the worker forgot to wake up
            // for.
            return !self.network.is_quiet();
        }
        let mut worker = self.worker.borrow_mut();
        self.is_over.set(worker.turn(events) == AfterTurn::Stop);
        self.clock.advance(TURN);
        let wait = worker.before_wait();
        self.wakes_at.set(wait.map(|wait| clock::now() + wait));
        drop(worker);
        self.hear();
        true
    }

    /// How long it waits for an event from now on, `at_most` that long.
    pub fn wait(&self, at_most: Duration) -> Duration {
        let wakes_at = self.wakes_at.get().filter(|_| !self.is_over());
        wakes_at.map_or(at_most, |at| {
            at.saturating_duration_since(clock::now()).min(at_most)
        })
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
        let far = clock::now() + Duration::from_secs(3_600);
        let left = TIMER.with_borrow_mut(|timer| timer.poll_at(far));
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
        let sessions = self.sessions.borrow();
        let free = self.pool.borrow().available();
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
    }

    /// How many clients the worker serves, and how many tokens they hold with those
    /// of their backends.
    pub fn sessions(&self) -> (usize, usize) {
        let sessions = self.sessions.borrow();
        let its_own = [
            Protocol::Channel,
            Protocol::Timer,
            Protocol::Metrics,
            Protocol::HTTPListen,
        ];
        let held = sessions.slab.iter();
        let held = held.filter(|(_, session)| !its_own.contains(&session.borrow().protocol()));
        (sessions.nb_connections, held.count())
    }

    /// Whether a session still counts for `client` against the limit of `cluster`
    /// ([`Limits::connections_per_ip`]).
    pub fn counts(&self, client: IpAddr, cluster: &str) -> bool {
        let sessions = self.sessions.borrow();
        sessions.cluster_ip_at_limit(Token(usize::MAX), cluster, &client, Some(1))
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
        let sessions = self.sessions.borrow();
        let session = token.and_then(|token| sessions.slab.get(token.0));
        session.map_or(0, |session| session.borrow().pool_buffers())
    }

    /// Whether the session of `client` holds buffers for a client that said nothing yet. It
    /// is the first to go when a request lacks one.
    pub fn is_silent_holder(&self, client: ConnectionId) -> bool {
        let token = self.network.connection(client).token;
        let sessions = self.sessions.borrow();
        let session = token.and_then(|token| sessions.slab.get(token.0));
        session.is_some_and(|session| {
            let session = session.borrow();
            session.silent_since().is_some() && session.pool_buffers() > 0
        })
    }

    /// The backends, to look at what they count.
    pub fn backends(&self) -> Rc<RefCell<BackendMap>> {
        Rc::clone(&self.backends)
    }

    /// The value of a counter of the whole worker.
    pub fn count(&self, name: &str) -> i64 {
        let [value] = self.counts_of([name]);
        value
    }

    /// The values of these counters of the whole worker. Each call goes over all the
    /// metrics that it has.
    pub fn counts_of<const N: usize>(&self, names: [&str; N]) -> [i64; N] {
        let mut metrics = event_loop::metrics(&names);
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
        for (cluster, backend, name, metric) in Self::metrics(Vec::new()) {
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
        for (cluster, _, its, metric) in Self::metrics(statuses.iter().map(name).collect()) {
            if let (Metric::Count(count), Some(status)) = (metric, status_of(&its)) {
                *logged.entry((cluster, *status)).or_default() += count;
            }
        }
        logged
    }

    /// The metrics called `names`, or all of them for no name: the cluster and the backend
    /// that each is about, `""` for none, its name and its value.
    fn metrics(names: Vec<String>) -> Vec<(String, String, String, Metric)> {
        let options = QueryMetricsOptions {
            metric_names: names,
            ..Default::default()
        };
        let answer = METRICS.with_borrow_mut(|metrics| metrics.query(&options));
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
