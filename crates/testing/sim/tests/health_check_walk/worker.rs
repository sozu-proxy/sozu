//! A worker, reduced to its health checks: the two checkers, the backends they
//! judge and the orders that reach them, all from `sozu-lib`. Only the glue is
//! written here, after `Server` (`crates/lib/src/server.rs`), which cannot be
//! built without real sockets.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    net::SocketAddr,
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

use sozu_command_lib::{
    config::MetricDetailLevel,
    logging::LOGGER,
    proto::command::{
        Cluster, Event, EventKind, QueryMetricsOptions, ResponseStatus, filtered_metrics::Inner,
        request::RequestType, response_content::ContentType,
    },
    state::ConfigState,
};
use sozu_lib::{
    Token,
    backends::{Backend, BackendMap, PassiveDetection, PassiveTransition},
    health_check::HealthChecker,
    metrics::METRICS,
    protected_health_check::ProtectedWorker,
    retry::{RetryAction, RetryPolicy},
    server::QUEUE,
    udp::{UdpHealthChecker, udp_health_settings},
};

use crate::network::Network;

/// What a worker holds of a backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub id: String,
    pub address: SocketAddr,
    pub up: bool,
    pub marked: bool,
    /// Its retry policy says not to try it for now.
    pub waits: bool,
    /// Its retry policy counted as many failures as its cluster allows.
    pub gave_up: bool,
}

pub struct Worker {
    network: Network,
    start: Instant,
    state: ConfigState,
    protected: ProtectedWorker,
    backends: Rc<RefCell<BackendMap>>,
    http: HealthChecker<Network>,
    udp: UdpHealthChecker<Network>,
}

impl Worker {
    pub fn new(network: Network, seed: u64) -> Self {
        // Globals of the thread, which runs one seed after another.
        LOGGER.with(|logger| logger.borrow_mut().set_directives(Vec::new()));
        QUEUE.with(|queue| queue.borrow_mut().clear());
        METRICS.with(|metrics| {
            let metrics = &mut *metrics.borrow_mut();
            metrics.clear_local();
            metrics.set_up_detail(MetricDetailLevel::Backend);
        });
        Worker {
            network,
            start: Instant::now(),
            state: ConfigState::new(),
            protected: ProtectedWorker::default(),
            backends: Rc::new(RefCell::new(BackendMap::with_seed(seed))),
            http: HealthChecker::new(),
            udp: UdpHealthChecker::new(),
        }
    }

    /// Apply an order of the main process, as `Server::notify_proxys` does.
    /// `Err` when the worker refuses it.
    pub fn order(&mut self, mut order: RequestType, now: Duration) -> Result<(), String> {
        let backends = &mut *self.backends.borrow_mut();
        let (state, protected) = (&mut self.state, &mut self.protected);
        if let Some(answer) = self
            .http
            .handle_protected_order("order", &mut order, protected, state, backends)
        {
            return match answer.status() {
                ResponseStatus::Ok => Ok(()),
                _ => Err(answer.message),
            };
        }
        if let Some(reason) = state.health_check_port_unix_conflict(&order) {
            return Err(reason.to_owned());
        }
        let dispatched = state.dispatch(&order.to_owned().into());
        dispatched.map_err(|error| error.to_string())?;
        match order {
            RequestType::AddCluster(cluster) => {
                protected.forget_cluster(&cluster.cluster_id);
                add_cluster(backends, &cluster);
                if cluster.health_check.is_none() {
                    self.http.remove_cluster(&cluster.cluster_id);
                }
                METRICS.with(|metrics| metrics.borrow_mut().add_cluster(&cluster.cluster_id));
                let settings = udp_health_settings(&cluster);
                self.udp
                    .set_cluster(&cluster.cluster_id, settings, &self.network);
            }
            RequestType::RemoveCluster(id) => {
                protected.forget_cluster(&id);
                let identity = |backend: &Rc<RefCell<Backend>>| {
                    let backend = backend.borrow();
                    (backend.backend_id.to_owned(), backend.address)
                };
                let list = backends.backends.get(id.as_str());
                let held: Vec<_> = list.map_or_else(Vec::new, |list| {
                    list.backends().iter().map(identity).collect()
                });
                for (backend, address) in held {
                    remove_backend(backends, &id, &backend, &address);
                }
                backends.remove_cluster(&id);
                self.http.stop_checking(&id, protected, backends);
                METRICS.with(|metrics| metrics.borrow_mut().remove_cluster(&id));
                self.udp.remove_cluster(&id, &self.network);
            }
            RequestType::SetHealthCheck(set) => {
                protected.forget_cluster(&set.cluster_id);
                backends.set_health_check_config(&set.cluster_id, Some(set.config));
            }
            RequestType::RemoveHealthCheck(id) => self.http.stop_checking(&id, protected, backends),
            RequestType::AddBackend(add) | RequestType::AddUnixBackend(add) => {
                let (address, start) = (add.address.into(), self.start + now);
                let backend =
                    Backend::new_at(&add.backend_id, address, None, None, add.backup, start)
                        .with_unix_path(add.unix_path);
                backends.add_backend(&add.cluster_id, backend);
            }
            RequestType::RemoveBackend(remove) => {
                let address = remove.address.into();
                remove_backend(backends, &remove.cluster_id, &remove.backend_id, &address);
            }
            other => unreachable!("no simulation sends {other:?}"),
        }
        Ok(())
    }

    /// Hand to the checkers what happened to their connections, as the event
    /// loop does with what `epoll` reports.
    pub fn listen(&mut self) {
        for token in self.network.news() {
            self.wake(token);
        }
    }

    /// Tell the checker that owns it that a connection can move.
    pub fn wake(&mut self, token: Token) {
        match (self.http.owns_token(token), self.udp.owns_token(token)) {
            (true, false) => self.http.ready(token),
            (false, true) => self.udp.ready(token),
            owners => panic!("the checkers that own {token:?}: {owners:?}"),
        }
    }

    /// End a turn of the event loop. Returns the connections that each of the
    /// two checkers opened, the one of HTTP and TCP clusters first.
    pub fn poll(&mut self, now: Duration) -> [Range<usize>; 2] {
        let count = || self.network.look(|connections| connections.len());
        let (now, before) = (self.start + now, count());
        if !self.http.is_idle(&self.backends) {
            self.http.poll(&self.backends, &self.network, now);
        }
        let between = count();
        if !self.udp.is_idle() {
            self.udp.poll(&self.backends, &self.network, now);
        }
        [before..between, between..count()]
    }

    /// Whether the event loop polls neither checker.
    pub fn is_idle(&self) -> bool {
        self.http.is_idle(&self.backends) && self.udp.is_idle()
    }

    /// Choose a backend of `cluster` for a new flow or for a new connection.
    /// The caller tells how that connection went ([`Self::connected`]).
    pub fn select(&mut self, cluster: &str, flow: bool, now: Duration) -> Option<Choice> {
        let (backends, now) = (&mut *self.backends.borrow_mut(), self.start + now);
        if flow {
            let selected = backends.backend_from_cluster_id_with_key(cluster, None, now);
            let (id, address) = selected.ok()?;
            return Some(Choice { id, address });
        }
        let selected = backends.reserve_backend(cluster, None, now).ok()?;
        let backend = selected.borrow();
        Some(Choice {
            id: backend.backend_id.to_owned(),
            address: backend.address,
        })
    }

    /// Whether the connection to a selected backend was accepted. Returns
    /// whether the failure marks the backend down.
    pub fn connected(&mut self, cluster: &str, to: &Choice, accepted: bool, now: Duration) -> bool {
        let (backends, now) = (&mut *self.backends.borrow_mut(), self.start + now);
        let list = &backends.backends[cluster];
        let backend = list.find_backend_by_identity(&to.id, &to.address);
        let backend = backend.cloned().expect("a selected backend");
        let mut backend = backend.borrow_mut();
        let transition = if accepted {
            backend.dec_connections();
            backend.record_connect_success(now)
        } else {
            backend.release_failed_dial(now, backends.rng()).transition
        };
        matches!(transition, PassiveTransition::MarkedDown { .. })
    }

    /// The backends of `cluster`, in order.
    pub fn held(&self, cluster: &str, now: Duration) -> Vec<Held> {
        let (backends, now) = (self.backends.borrow(), self.start + now);
        let list = backends.backends.get(cluster);
        let held = |backend: &Rc<RefCell<Backend>>| {
            let backend = backend.borrow();
            Held {
                id: backend.backend_id.to_owned(),
                address: backend.address,
                up: backend.health.is_healthy(),
                marked: backend.is_marked_down(),
                waits: backend.retry_policy.can_try(now) != Some(RetryAction::OKAY),
                gave_up: backend.retry_policy.is_down(),
            }
        };
        list.map_or_else(Vec::new, |list| list.backends().iter().map(held).collect())
    }
}

/// The backend that a worker chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub id: String,
    pub address: SocketAddr,
}

/// `Server::add_cluster`, for what a health check depends on.
fn add_cluster(backends: &mut BackendMap, cluster: &Cluster) {
    let id = &cluster.cluster_id;
    backends.set_fail_open_for_cluster(id, cluster.effective_fail_open());
    backends.set_udp_health_prober(id, udp_health_settings(cluster).is_some());
    let detection =
        PassiveDetection::from_cluster(cluster.error_limit, cluster.on_error, cluster.observe);
    backends.set_passive_detection_for_cluster(id, detection);
    backends.set_health_check_config(id, cluster.health_check.to_owned());
    backends.set_cluster_http2(id, cluster.http2.unwrap_or(false));
}

/// `Server::remove_backend`.
fn remove_backend(backends: &mut BackendMap, cluster: &str, id: &str, address: &SocketAddr) {
    backends.remove_backend(cluster, id, address);
    if !backends.has_backend_id(cluster, id) {
        METRICS.with(|metrics| metrics.borrow_mut().remove_backend(cluster, id));
    }
}

/// The events that the worker published since the last call, but for the end of
/// a removed backend: it depends on the traffic, not on the health.
pub fn events() -> Vec<Event> {
    let answers: Vec<_> = QUEUE.with(|queue| queue.borrow_mut().drain(..).collect());
    let event = |content| match content {
        ContentType::Event(event) => event,
        _ => panic!("a worker only queues events here"),
    };
    let contents = answers
        .into_iter()
        .filter_map(|answer| answer.content?.content_type);
    let events = contents.map(event);
    events
        .filter(|event| event.kind() != EventKind::RemovedBackendHasNoConnections)
        .collect()
}

/// The metrics of `names`, each under the cluster and the backend it is about:
/// `name`, `cluster/name` or `cluster/backend/name`.
pub fn metrics(names: &[&str]) -> BTreeMap<String, i64> {
    let query = QueryMetricsOptions {
        metric_names: names.iter().map(ToString::to_string).collect(),
        ..Default::default()
    };
    let answer = METRICS.with(|metrics| metrics.borrow_mut().query(&query));
    let answer = answer.expect("a worker answers with its metrics");
    let Some(ContentType::WorkerMetrics(worker)) = answer.content_type else {
        panic!("a worker answers with its metrics");
    };
    let mut found = BTreeMap::new();
    let mut take = |prefix: String, metrics: BTreeMap<_, _>| {
        for (name, metric) in metrics {
            found.insert(format!("{prefix}{name}"), value(&metric));
        }
    };
    take(String::new(), worker.proxy);
    for (id, cluster) in worker.clusters {
        take(format!("{id}/"), cluster.cluster);
        for backend in cluster.backends {
            take(format!("{id}/{}/", backend.backend_id), backend.metrics);
        }
    }
    found
}

fn value(metric: &sozu_command_lib::proto::command::FilteredMetrics) -> i64 {
    match metric.inner {
        Some(Inner::Count(count)) => count,
        Some(Inner::Gauge(gauge)) => i64::try_from(gauge).expect("a small gauge"),
        ref other => panic!("neither a counter nor a gauge: {other:?}"),
    }
}
