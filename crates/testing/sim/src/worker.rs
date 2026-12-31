//! A worker held in memory, that serves one HTTP listener.
//!
//! [`Worker`] runs whole HTTP sessions, `HttpSession`, on the sockets of a
//! [`SimNetwork`], from an [`EventLoop`]. The proxy that opens them ([`HttpProxy`]), its
//! listener and its routes, the backends and the policies that choose among them, the
//! session manager and its limits, the buffer pool, the timer wheel and the metrics are
//! the ones of a real worker too.
//!
//! Nothing between them is written again here, but for what `Server`
//! (`crates/lib/src/server.rs`) does of the orders it receives, and one step is left out.
//! A worker short of buffers first closes sessions whose clients say nothing
//! (`Server::make_room_to_serve`). This one serves a session with the buffers that are
//! left, as `Server` does when it has nobody to close.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    rc::Rc,
    time::Duration,
};

use slab::Slab;
use sozu_command_lib::proto::command::{
    Cluster, HttpListenerConfig, QueryMetricsOptions, RequestHttpFrontend,
    filtered_metrics::Inner as Metric, response_content::ContentType,
};
use sozu_lib::{
    Protocol, ProxyConfiguration, Token,
    backends::{Backend, BackendMap},
    http::HttpProxy,
    metrics::{METRICS, names},
    pool::Pool,
    server::{ListenToken, QUEUE, SessionManager},
};

use crate::{
    event_loop::{self, Cause, EventLoop},
    net::{ConnectionId, SimNetwork},
};

/// The size of a worker.
#[derive(Debug, Clone)]
pub struct Limits {
    /// How many buffers its sessions share, and how large each is.
    pub buffers: usize,
    pub buffer_size: usize,
    pub connections: usize,
    /// How many connections one client address can hold to one cluster. 0 is no
    /// limit.
    pub connections_per_ip: u64,
}

pub struct Worker {
    network: SimNetwork,
    proxy: Rc<RefCell<HttpProxy<SimNetwork>>>,
    listener: Token,
    address: SocketAddr,
    pool: Rc<RefCell<Pool>>,
    backends: Rc<RefCell<BackendMap>>,
    stopping: bool,
    /// The last field, since it holds the clock that the others read.
    event_loop: Rc<EventLoop>,
}

impl Worker {
    /// A worker without cluster nor client. `seed` is for the choices of its
    /// load balancers. The timers, the metrics and the clock belong to the thread, so
    /// a thread holds one worker at a time.
    pub fn new(network: SimNetwork, config: HttpListenerConfig, limits: Limits, seed: u64) -> Self {
        QUEUE.take();
        let sessions = SessionManager::new(
            Slab::with_capacity(limits.connections * 2),
            limits.connections,
            limits.connections_per_ip,
            0,
            0,
            32,
            128,
        );
        let event_loop = EventLoop::with_sessions(&network, Rc::clone(&sessions));
        let listener = sessions
            .borrow_mut()
            .insert_listener_slot(Protocol::HTTPListen);
        let pool = Pool::with_capacity(1, limits.buffers, limits.buffer_size);
        let pool = Rc::new(RefCell::new(pool));
        let backends = Rc::new(RefCell::new(BackendMap::with_seed(seed)));
        let address = config.address.into();
        let mut proxy = HttpProxy::new(
            network.clone(),
            sessions,
            Rc::clone(&pool),
            Rc::clone(&backends),
        );
        proxy
            .add_listener(config, listener)
            .expect("a valid listener");
        Worker {
            network,
            proxy: Rc::new(RefCell::new(proxy)),
            listener,
            address,
            pool,
            backends,
            stopping: false,
            event_loop,
        }
    }

    /// Runs the sessions, and tells the time.
    pub fn event_loop(&self) -> &Rc<EventLoop> {
        &self.event_loop
    }

    /// `Server::add_cluster`, for what a session looks at.
    pub fn add_cluster(&mut self, cluster: Cluster) {
        let mut backends = self.backends.borrow_mut();
        backends.set_load_balancing_policy_for_cluster(
            &cluster.cluster_id,
            cluster.load_balancing(),
            cluster
                .load_metric
                .and_then(|metric| metric.try_into().ok()),
        );
        backends.set_cluster_http2(&cluster.cluster_id, cluster.http2.unwrap_or(false));
        let mut proxy = self.proxy.borrow_mut();
        proxy.add_cluster(cluster).expect("a valid cluster");
    }

    pub fn add_frontend(&mut self, frontend: RequestHttpFrontend) {
        let mut proxy = self.proxy.borrow_mut();
        proxy.add_http_frontend(frontend).expect("a valid frontend");
    }

    pub fn add_backend(&mut self, cluster: &str, id: &str, address: SocketAddr) {
        let backend = Backend::new(id, address, None, None, None);
        self.backends.borrow_mut().add_backend(cluster, backend);
    }

    pub fn remove_backend(&mut self, cluster: &str, id: &str, address: SocketAddr) {
        let mut backends = self.backends.borrow_mut();
        backends.remove_backend(cluster, id, &address);
    }

    /// A client connects from `peer` (`Server::create_sessions`). `None` when the worker
    /// has no room for it.
    pub fn accept(&mut self, peer: SocketAddr) -> Option<ConnectionId> {
        let sessions = &self.event_loop.sessions;
        if self.stopping || !sessions.borrow_mut().check_limits() {
            return None;
        }
        let (id, stream) = self.network.accept(peer, self.address);
        let listener = ListenToken(self.listener.0);
        let proxy = Rc::clone(&self.proxy);
        let mut its = self.proxy.borrow_mut();
        its.create_session(stream, peer, listener, Duration::ZERO, proxy)
            .ok()?;
        self.event_loop.opened();
        Some(id)
    }

    /// One turn of its event loop. The answer says whether there was more to do than to
    /// look at the deadlines.
    pub fn turn(&self) -> bool {
        self.event_loop.turn(|cause, session| {
            self.event_loop.call(cause, session);
        })
    }

    /// Whether there is something to do without waiting for an event.
    pub fn is_due(&self) -> bool {
        self.event_loop.wait(Duration::from_secs(1)).is_zero()
    }

    /// Take no other client, and stop once those that it has are done.
    pub fn stop(&mut self) {
        self.stopping = true;
        self.event_loop.stop();
    }

    /// Close the session that has been without an event for the longest, as a worker
    /// that is full does for the next client (`Server::evict_sessions`).
    pub fn evict(&self) {
        let sessions = self.event_loop.sessions.borrow();
        let clients = sessions.slab.iter().filter(|(token, session)| {
            let session = session.borrow();
            session.protocol() == Protocol::HTTP && session.frontend_token() == Token(*token)
        });
        let oldest = clients.min_by_key(|(_, session)| session.borrow().last_event());
        let oldest = oldest.map(|(_, session)| Rc::clone(session));
        drop(sessions);
        if let Some(session) = oldest {
            self.event_loop.call(Cause::Kill, &session);
        }
    }

    /// How many clients the worker serves, and how many tokens they hold with those
    /// of their backends.
    pub fn sessions(&self) -> (usize, usize) {
        let sessions = self.event_loop.sessions.borrow();
        // The listener has one of its own.
        (sessions.nb_connections, sessions.slab.len() - 1)
    }

    /// Whether a session still counts for `client` against the limit of `cluster`
    /// ([`Limits::connections_per_ip`]).
    pub fn counts(&self, client: IpAddr, cluster: &str) -> bool {
        let sessions = self.event_loop.sessions.borrow();
        sessions.cluster_ip_at_limit(Token(usize::MAX), cluster, &client, Some(1))
    }

    /// How many buffers its sessions hold.
    pub fn buffers_in_use(&self) -> usize {
        self.pool.borrow().inner.used()
    }

    /// How many the session of a client says that it holds. A worker short of buffers
    /// relies on that to choose the sessions that it closes
    /// (`Server::make_room_to_serve`).
    pub fn buffers_of(&self, client: ConnectionId) -> usize {
        let token = self.network.connection(client).token;
        let sessions = self.event_loop.sessions.borrow();
        let session = token.and_then(|token| sessions.slab.get(token.0));
        session.map_or(0, |session| session.borrow().pool_buffers())
    }

    /// The backends, to look at what they count.
    pub fn backends(&self) -> Rc<RefCell<BackendMap>> {
        Rc::clone(&self.backends)
    }

    /// The value of a counter of the whole worker.
    pub fn count(&self, name: &str) -> i64 {
        event_loop::metrics(&[name]).remove(name).unwrap_or(0)
    }

    /// The gauges that are not at 0: those of the worker, of its clusters and of their
    /// backends. Those that tell which backends are there say nothing of the sessions, so
    /// they are left out, and so is the one that every pool of the process shares: see
    /// [`Self::buffers_in_use`].
    pub fn gauges(&self) -> Vec<(String, u64)> {
        let mut gauges = Vec::new();
        for (cluster, backend, name, metric) in Self::metrics(Vec::new()) {
            let of_backends = name == names::backend::AVAILABLE
                || name.starts_with("cluster.") && name.ends_with("_backends");
            let shared = name == names::buffer::IN_USE;
            if let Metric::Gauge(value @ 1..) = metric
                && !of_backends
                && !shared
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
