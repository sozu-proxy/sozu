use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap},
    io,
    net::SocketAddr,
    num::NonZeroU64,
    ops::Deref,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use rand::{Rng, RngExt, SeedableRng, rngs::StdRng};
use sozu_command::{
    proto::command::{
        Event, EventKind, HealthCheckConfig, LoadBalancingAlgorithms, LoadBalancingParams,
        LoadMetric, ObserveMode, OnError, ShardMode,
    },
    secret::ProtectedHeaderSet,
    state::ClusterId,
};

use crate::{
    PeakEWMA, clock,
    load_balancing::{
        Candidates, LeastLoaded, LoadBalancingAlgorithm, Maglev, PowerOfTwo, Random, Rendezvous,
        RequestUnit, RoundRobin, ShuffleSharding, count_sibling_step, hrw_score,
        outranks_at_address,
    },
    metrics::names,
    request_latency::RequestLatency,
    retry::{self, RetryPolicy},
    server::{self, push_event},
    transport::Network,
};

#[derive(thiserror::Error, Debug)]
pub enum BackendError {
    #[error("No backend found for cluster {0}")]
    NoBackendForCluster(String),
    #[error("Failed to connect to socket with MIO: {0}")]
    MioConnection(std::io::Error),
    #[error("This backend is not in a normal status: status={0:?}")]
    Status(BackendStatus),
    #[error("could not connect {cluster_id} to {backend_address:?} ({failures} failures): {error}")]
    ConnectionFailures {
        cluster_id: String,
        backend_address: SocketAddr,
        failures: usize,
        error: String,
    },
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum BackendStatus {
    Normal,
    Closing,
    Closed,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum HealthStatus {
    Healthy,
    Unhealthy,
}

/// Per-cluster availability state, owned by `BackendList`. Flips between
/// `Available` (≥1 backend can serve traffic) and `AllDown` (every backend
/// fails the `health.is_healthy() && !retry_policy.is_down()` predicate)
/// every time `BackendMap::record_cluster_availability` is invoked.
/// Empty clusters never report `AllDown` to avoid log spam during cluster
/// bootstrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ClusterAvailability {
    #[default]
    Available,
    AllDown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HealthState {
    pub status: HealthStatus,
    pub consecutive_successes: u32,
    pub consecutive_failures: u32,
}

impl Default for HealthState {
    fn default() -> Self {
        HealthState {
            status: HealthStatus::Healthy,
            consecutive_successes: 0,
            consecutive_failures: 0,
        }
    }
}

impl HealthState {
    /// Record a successful health check. Returns true if the backend transitioned to healthy.
    pub fn record_success(&mut self, healthy_threshold: u32) -> bool {
        let was_unhealthy = self.status == HealthStatus::Unhealthy;
        let successes_before = self.consecutive_successes;
        self.consecutive_failures = 0;
        self.consecutive_successes += 1;

        // A success resets the failure streak and advances the success streak by
        // exactly one — the two counters are never both non-zero afterwards.
        debug_assert_eq!(
            self.consecutive_failures, 0,
            "a success must clear the consecutive-failure streak"
        );
        debug_assert_eq!(
            self.consecutive_successes,
            successes_before + 1,
            "a success must advance the success streak by exactly one"
        );

        if was_unhealthy && self.consecutive_successes >= healthy_threshold {
            self.status = HealthStatus::Healthy;
            // The transition is only reported when crossing the threshold from
            // Unhealthy; a backend that was already Healthy never "transitions".
            debug_assert!(
                self.status == HealthStatus::Healthy,
                "a reported recovery must leave the status Healthy"
            );
            return true;
        }
        false
    }

    /// Record a failed health check. Returns true if the backend transitioned to unhealthy.
    pub fn record_failure(&mut self, unhealthy_threshold: u32) -> bool {
        let was_healthy = self.status == HealthStatus::Healthy;
        let failures_before = self.consecutive_failures;
        self.consecutive_successes = 0;
        self.consecutive_failures += 1;

        // A failure resets the success streak and advances the failure streak by
        // exactly one — symmetric with `record_success`.
        debug_assert_eq!(
            self.consecutive_successes, 0,
            "a failure must clear the consecutive-success streak"
        );
        debug_assert_eq!(
            self.consecutive_failures,
            failures_before + 1,
            "a failure must advance the failure streak by exactly one"
        );

        if was_healthy && self.consecutive_failures >= unhealthy_threshold {
            self.status = HealthStatus::Unhealthy;
            debug_assert!(
                self.status == HealthStatus::Unhealthy,
                "a reported drop must leave the status Unhealthy"
            );
            return true;
        }
        false
    }

    pub fn is_healthy(&self) -> bool {
        self.status == HealthStatus::Healthy
    }
}

/// A cluster's passive failure detection (sozu-proxy/sozu#1985), copied onto
/// each of its backends: [`BackendList::add_backend`] gives a new backend the
/// list's, and [`BackendMap::set_passive_detection_for_cluster`] rewrites
/// every existing one when the cluster changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PassiveDetection {
    /// Counted failures that take a backend down: the retry policy's
    /// `max_tries`. At least 1.
    pub error_limit: u32,
    /// What a backend that reaches `error_limit` becomes.
    pub on_error: OnError,
    /// Which failures count.
    pub observe: ObserveMode,
}

impl Default for PassiveDetection {
    /// The behaviour of every release before the settings existed: six failed
    /// connections, trial traffic at the end of each backoff window.
    fn default() -> Self {
        PassiveDetection {
            error_limit: sozu_command::config::DEFAULT_ERROR_LIMIT,
            on_error: OnError::Backoff,
            observe: ObserveMode::Connect,
        }
    }
}

impl PassiveDetection {
    /// The detection a `Cluster` order asks for, defaults filled in. The
    /// values were validated upstream (`validate_passive_detection` in
    /// `crates/command/src/config.rs`); one that slipped past anyway is clamped into
    /// range or read as its default rather than trusted.
    pub fn from_cluster(
        error_limit: Option<u32>,
        on_error: Option<i32>,
        observe: Option<i32>,
    ) -> Self {
        let default = Self::default();
        let detection = PassiveDetection {
            error_limit: error_limit.map_or(default.error_limit, |limit| {
                limit.clamp(1, sozu_command::config::MAX_ERROR_LIMIT)
            }),
            on_error: on_error
                .and_then(|value| OnError::try_from(value).ok())
                .unwrap_or(default.on_error),
            observe: observe
                .and_then(|value| ObserveMode::try_from(value).ok())
                .unwrap_or(default.observe),
        };
        debug_assert!(
            (1..=sozu_command::config::MAX_ERROR_LIMIT).contains(&detection.error_limit),
            "an error limit is always in range once built"
        );
        detection
    }

    /// Whether a failure of `kind` counts under this detection. A failed
    /// connection always does; a layer-4 failure from `observe = layer4` up,
    /// a 5xx response only under `observe = layer7`.
    pub fn counts(&self, kind: PassiveError) -> bool {
        match kind {
            PassiveError::Connect => true,
            PassiveError::Layer4 => self.observe != ObserveMode::Connect,
            PassiveError::Layer7 => self.observe == ObserveMode::Layer7,
        }
    }
}

/// A failure a backend counted toward its cluster's `error_limit`, named
/// after the `backend.passive.errors.<kind>` counter it increments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassiveError {
    /// A connection that failed: refused, timed out on `connect_timeout`, or
    /// reporting a socket error.
    Connect,
    /// An established connection that was reset, errored out, or closed
    /// while it still owed a response.
    Layer4,
    /// A 5xx response the backend sent.
    Layer7,
}

impl PassiveError {
    /// The counter a failure of this kind increments.
    pub fn metric(self) -> &'static str {
        match self {
            PassiveError::Connect => names::backend::PASSIVE_ERRORS_CONNECT,
            PassiveError::Layer4 => names::backend::PASSIVE_ERRORS_LAYER4,
            PassiveError::Layer7 => names::backend::PASSIVE_ERRORS_LAYER7,
        }
    }
}

/// What one passive observation, or one configuration change, did to a
/// backend's availability. Published by `publish_passive_outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassiveTransition {
    /// Availability did not change.
    Unchanged,
    /// The backend reached its `error_limit` under `on_error = backoff`: it is
    /// reported down and gets trial traffic each time its window ends.
    Down,
    /// The backend reached its `error_limit` under `on_error = mark_down`, or
    /// was already down when its cluster switched to it: it left selection
    /// until the active health check passes. `newly_down` is false in the
    /// second case, which was reported down already.
    MarkedDown { newly_down: bool },
    /// The backend is no longer down: a success at its observed level, a
    /// raised `error_limit`, or the health check that cleared its mark.
    Up,
}

impl PassiveTransition {
    /// How a log line states this transition, `(is_failure, what)`:
    /// `backend server <id> at <address> <what>`, at `error!` when it is a
    /// failure and `info!` otherwise. `None` for [`Self::Unchanged`]. Each
    /// module logs it with its own context macro.
    pub(crate) fn describe(self) -> Option<(bool, &'static str)> {
        match self {
            PassiveTransition::Unchanged => None,
            PassiveTransition::Down => Some((true, "is down")),
            PassiveTransition::MarkedDown { .. } => {
                Some((true, "is marked down until its health check passes"))
            }
            PassiveTransition::Up => Some((false, "is up")),
        }
    }
}

/// What recording one failure did: the kind it was counted as toward the
/// `error_limit`, if it was, and the availability change it caused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PassiveOutcome {
    /// `None` when the failure did not advance the count: a failed connection
    /// inside an open backoff window, or a kind the cluster does not observe.
    pub counted: Option<PassiveError>,
    pub transition: PassiveTransition,
}

impl From<PassiveTransition> for PassiveOutcome {
    fn from(transition: PassiveTransition) -> Self {
        PassiveOutcome {
            counted: None,
            transition,
        }
    }
}

/// Publish the `backend.available` gauge of `backend`, whose health or retry
/// policy just moved. It reads `1` only when [`Backend::is_available`] holds:
/// a backend that comes back for one of the two stays at `0` as long as the
/// other keeps it out.
///
/// A backend that left its cluster publishes nothing: the row of its id went
/// with it, or belongs to the backend that took its id.
///
/// `incarnation` is the one of [`publish_passive_outcome`].
pub(crate) fn publish_availability(
    backend: &Backend,
    cluster_id: Option<&str>,
    incarnation: Option<crate::metrics::ClusterMetricsCapture>,
) {
    if backend.status != BackendStatus::Normal {
        return;
    }
    let available = backend.is_available();
    let backend_id = Some(backend.backend_id.as_str());
    match incarnation {
        Some(incarnation) => gauge!(
            names::backend::AVAILABLE,
            available,
            cluster_id,
            backend_id,
            incarnation
        ),
        None => gauge!(names::backend::AVAILABLE, available, cluster_id, backend_id),
    }
}

/// Push the event of a verdict that active health checks just changed: they marked
/// `backend` UP or DOWN. `HealthChecker` (`crates/proto/src/health_check.rs`) and
/// `UdpHealthChecker` (`crates/proto/src/udp/health.rs`) say it the same way.
pub(crate) fn push_health_event(backend: &Backend, cluster_id: &str) {
    let kind = if backend.health.is_healthy() {
        EventKind::HealthCheckHealthy
    } else {
        EventKind::HealthCheckUnhealthy
    };
    push_event(Event {
        kind: kind as i32,
        cluster_id: Some(cluster_id.to_owned()),
        backend_id: Some(backend.backend_id.to_owned()),
        address: Some(backend.address.into()),
        metric_detail: None,
        worker_id: None,
    });
}

/// Publish a [`PassiveOutcome`] of `backend` in `cluster_id`: the
/// `backend.passive.errors.<kind>` counter of a counted failure, then for its
/// transition the `backend.down` / `backend.up` counters, the
/// `backend.available` gauge, `backend.passive.marked_down`, and the
/// `BackendDown` / `BackendUp` events. The caller logs the transition, with
/// its own module's context.
///
/// `incarnation` is the cluster metrics identity a session captured; callers
/// outside a session (the health checker, a configuration change, the mux's
/// accounting drain) pass `None` and label by name only, as
/// `HealthChecker::record_check_result` (`crates/proto/src/health_check.rs`) does.
pub(crate) fn publish_passive_outcome(
    outcome: PassiveOutcome,
    cluster_id: Option<&str>,
    backend: &Backend,
    incarnation: Option<crate::metrics::ClusterMetricsCapture>,
) {
    let (backend_id, address) = (backend.backend_id.as_str(), backend.address);
    macro_rules! labelled {
        (incr, $key:expr) => {
            match incarnation {
                Some(incarnation) => incr!($key, cluster_id, Some(backend_id), incarnation),
                None => incr!($key, cluster_id, Some(backend_id)),
            }
        };
    }
    if let Some(kind) = outcome.counted {
        labelled!(incr, kind.metric());
    }
    let (newly_down, marked, up) = match outcome.transition {
        PassiveTransition::Unchanged => return,
        PassiveTransition::Down => (true, false, false),
        PassiveTransition::MarkedDown { newly_down } => (newly_down, true, false),
        PassiveTransition::Up => (false, false, true),
    };
    // A transition is exactly one of down, marked or up: never both
    // directions at once.
    debug_assert!(
        !(up && (newly_down || marked)),
        "a passive transition cannot both bring a backend up and take it down"
    );
    debug_assert!(
        up || newly_down || marked,
        "a published transition changes something"
    );
    if marked {
        labelled!(incr, names::backend::PASSIVE_MARKED_DOWN);
    }
    if newly_down {
        labelled!(incr, names::backend::DOWN);
        publish_availability(backend, cluster_id, incarnation);
        push_event(Event {
            kind: EventKind::BackendDown as i32,
            backend_id: Some(backend_id.to_owned()),
            address: Some(address.into()),
            cluster_id: cluster_id.map(ToOwned::to_owned),
            metric_detail: None,
            worker_id: None,
        });
    }
    if up {
        labelled!(incr, names::backend::UP);
        publish_availability(backend, cluster_id, incarnation);
        push_event(Event {
            kind: EventKind::BackendUp as i32,
            backend_id: Some(backend_id.to_owned()),
            address: Some(address.into()),
            cluster_id: cluster_id.map(ToOwned::to_owned),
            metric_detail: None,
            worker_id: None,
        });
    }
}

/// Log a [`PassiveTransition`] seen outside a session: a configuration
/// change, or a connection [`BackendMap::backend_from_cluster_id`] failed to
/// open. A session logs its own, with its context.
pub(crate) fn log_passive_transition(
    transition: PassiveTransition,
    cluster_id: &str,
    backend_id: &str,
    address: SocketAddr,
) {
    match transition.describe() {
        None => {}
        Some((true, what)) => error!(
            "cluster {}: backend server {} at {} {}",
            cluster_id, backend_id, address, what
        ),
        Some((false, what)) => info!(
            "cluster {}: backend server {} at {} {}",
            cluster_id, backend_id, address, what
        ),
    }
}

#[derive(Debug, PartialEq, Clone)]
pub struct Backend {
    pub sticky_id: Option<String>,
    pub backend_id: String,
    pub address: SocketAddr,
    pub status: BackendStatus,
    pub retry_policy: retry::RetryPolicyWrapper,
    /// The connections open to this backend in this worker, at rest or not:
    /// what its cap is about ([`Self::has_connection_room`]).
    pub active_connections: usize,
    /// How many of `active_connections` are at rest: no session holds them, and the
    /// next request may go on one of them. They count for the cap and are no
    /// load ([`Self::connections_in_use`]). Changed only by
    /// [`Self::rest_connection`] and [`Self::resume_connection`].
    pub(crate) idle_connections: usize,
    /// How many times an update changed the way this backend is dialed
    /// (`unix_path`), in `BackendList::add_backend`. A connection remembers
    /// the value it was dialed under, and one of an older value leads
    /// elsewhere than a new dial would.
    pub(crate) dial_generation: u64,
    pub active_requests: usize,
    /// The UDP flows open on this backend in this worker, counted by
    /// [`Self::open_flow`] and [`Self::close_flow`]. Apart from
    /// `active_connections`, so that a flow neither uses up `max_connections`
    /// nor weighs in the selection of a TCP or HTTP backend: only a UDP
    /// selection (`RequestUnit::Flow`) reads it.
    pub(crate) active_flows: usize,
    pub failures: usize,
    pub load_balancing_parameters: Option<LoadBalancingParams>,
    pub backup: bool,
    pub connection_time: PeakEWMA,
    /// What this backend showed of the time that it takes to answer a request, in this
    /// worker. The mux keeps it up to date whatever the metric of the cluster, so that a
    /// change of metric finds it ready.
    pub request_latency: RequestLatency,
    pub health: HealthState,
    /// UNIX domain socket dialed instead of `address`, already checked by
    /// `sozu_command::config::parse_backend_unix_path`. `address` still
    /// identifies the backend.
    pub unix_path: Option<String>,
    /// The backend's own connection cap in this worker (sozu-proxy/sozu#1984),
    /// as `AddBackend::max_connections` carries it: `None` inherits the
    /// cluster's `max_connections_per_backend`, `Some(0)` is explicitly
    /// unlimited. Read through [`Self::connection_limit`], which resolves it
    /// against the cluster default.
    pub max_connections: Option<u32>,
    /// The cluster's passive failure detection. Changed only through
    /// [`Self::set_passive_detection`], which keeps `retry_policy`'s
    /// `max_tries` equal to its `error_limit`.
    pub(crate) passive: PassiveDetection,
    /// The backend reached its `error_limit` under `on_error = mark_down`:
    /// [`Self::can_open`] refuses it until the active health check clears the
    /// mark ([`Self::clear_mark_on_health_check`]). Holds exactly when
    /// `passive.on_error` is `MarkDown` and `retry_policy` is down
    /// ([`Self::check_passive_invariants`]).
    pub(crate) marked_down: bool,
}

impl Backend {
    /// A backend created now, on the wall clock.
    ///
    /// The production default: the one place backend construction reads the
    /// clock, because the connection-time average decays from the instant the
    /// backend was created. A simulator that must not read the wall clock
    /// uses [`Self::new_at`].
    pub fn new(
        backend_id: &str,
        address: SocketAddr,
        sticky_id: Option<String>,
        load_balancing_parameters: Option<LoadBalancingParams>,
        backup: Option<bool>,
    ) -> Backend {
        Self::new_at(
            backend_id,
            address,
            sticky_id,
            load_balancing_parameters,
            backup,
            clock::now(),
        )
    }

    /// A backend created at `now` (#1684).
    pub fn new_at(
        backend_id: &str,
        address: SocketAddr,
        sticky_id: Option<String>,
        load_balancing_parameters: Option<LoadBalancingParams>,
        backup: Option<bool>,
        now: Instant,
    ) -> Backend {
        let desired_policy = retry::ExponentialBackoffPolicy::new(6);
        Backend {
            sticky_id,
            backend_id: backend_id.to_owned(),
            address,
            status: BackendStatus::Normal,
            retry_policy: desired_policy.into(),
            active_connections: 0,
            idle_connections: 0,
            dial_generation: 0,
            active_requests: 0,
            active_flows: 0,
            failures: 0,
            load_balancing_parameters,
            backup: backup.unwrap_or(false),
            connection_time: PeakEWMA::new(now),
            request_latency: RequestLatency::default(),
            health: HealthState::default(),
            unix_path: None,
            max_connections: None,
            passive: PassiveDetection::default(),
            marked_down: false,
        }
    }

    /// The value of the sticky-session cookie that names this backend: its
    /// `sticky_id`, or its `backend_id` when it has none. The cookie of a
    /// response is written from it and the cookie of a request compared with
    /// it, so that a client comes back to the backend that answered it.
    pub fn sticky_cookie(&self) -> &str {
        self.sticky_id.as_deref().unwrap_or(&self.backend_id)
    }

    /// This backend, with its own connection cap `max_connections` (see the
    /// field).
    pub fn with_max_connections(mut self, max_connections: Option<u32>) -> Backend {
        self.max_connections = max_connections;
        self
    }

    /// The most connections this worker may hold open to this backend, or
    /// `None` when it is unlimited, given its cluster's
    /// `max_connections_per_backend` (sozu-proxy/sozu#1984).
    ///
    /// The backend's own value wins, then the cluster default; `0` at
    /// whichever level decides is unlimited, so a backend with an explicit
    /// `0` stays unlimited under a capped cluster.
    pub fn connection_limit(&self, cluster_default: Option<u32>) -> Option<usize> {
        let limit = match self.max_connections.or(cluster_default) {
            None | Some(0) => None,
            Some(cap) => Some(cap as usize),
        };
        debug_assert!(
            limit.is_none_or(|limit| limit > 0),
            "a connection limit is never zero: zero means unlimited"
        );
        debug_assert!(
            self.max_connections != Some(0) || limit.is_none(),
            "a backend's explicit 0 is unlimited whatever its cluster default"
        );
        limit
    }

    /// Whether this backend is below its connection cap
    /// ([`Self::connection_limit`]), and so may take one more connection.
    ///
    /// Independent of health: a backend at its cap is busy, not down, and
    /// leaves selection only until one of its connections closes. Its
    /// `active_connections` counts every connection it carries in this
    /// worker: a TCP session's, an HTTP dial reserved by
    /// `BackendMap::reserve_backend` and the connection it becomes, at rest
    /// or not. An HTTP request may do with less: [`Self::has_request_room`].
    pub fn has_connection_room(&self, cluster_default: Option<u32>) -> bool {
        let room = self
            .connection_limit(cluster_default)
            .is_none_or(|limit| self.active_connections < limit);
        debug_assert!(
            room || self.connection_limit(cluster_default).is_some(),
            "only a capped backend can run out of room"
        );
        room
    }

    /// Whether one more HTTP request can go to this backend without passing
    /// its connection cap: it may take a new connection
    /// ([`Self::has_connection_room`]), or one of those it has is at rest.
    /// Without the second case, a backend at its cap would refuse requests
    /// while its connections wait for one.
    pub fn has_request_room(&self, cluster_default: Option<u32>) -> bool {
        let room = self.idle_connections > 0 || self.has_connection_room(cluster_default);
        debug_assert!(
            room || self.connection_limit(cluster_default).is_some(),
            "only a capped backend can run out of room"
        );
        debug_assert!(
            room || self.connections_in_use() == self.active_connections,
            "a backend without room has no connection at rest"
        );
        room
    }

    /// The connections that a session holds: what a policy weighs as the load
    /// of this backend. Those at rest do nothing, and a backend that
    /// answered many clients a moment ago is no busier for it.
    pub fn connections_in_use(&self) -> usize {
        self.check_connections();
        self.active_connections
            .saturating_sub(self.idle_connections)
    }

    /// The connections at rest are among those that are open.
    fn check_connections(&self) {
        debug_assert!(
            self.idle_connections <= self.active_connections,
            "{} connections at rest among {} open ones",
            self.idle_connections,
            self.active_connections
        );
        debug_assert!(
            self.status != BackendStatus::Closed || self.active_connections == 0,
            "a closed backend has no connection left"
        );
    }

    /// One of the connections in use comes to rest: its session gives it
    /// back, still open. `active_connections` does not move.
    pub fn rest_connection(&mut self) {
        debug_assert!(
            self.connections_in_use() > 0,
            "only a connection in use comes to rest"
        );
        debug_assert_eq!(
            self.status,
            BackendStatus::Normal,
            "a connection of a removed backend is closed, never kept for a request"
        );
        self.idle_connections += 1;
        self.check_connections();
    }

    /// A connection at rest is taken: by a session that has a request for it,
    /// or to be closed, which [`Self::dec_connections`] then counts.
    /// `active_connections` does not move.
    pub fn resume_connection(&mut self) {
        debug_assert!(
            self.idle_connections > 0,
            "no connection of this backend is at rest"
        );
        let in_use = self.connections_in_use();
        self.idle_connections = self.idle_connections.saturating_sub(1);
        debug_assert_eq!(
            self.connections_in_use(),
            in_use + 1,
            "a connection taken from rest is in use"
        );
    }

    /// This backend, dialed over the UNIX domain socket `unix_path` instead
    /// of `address` when it is set.
    pub fn with_unix_path(mut self, unix_path: Option<String>) -> Backend {
        self.unix_path = unix_path;
        self
    }

    pub fn set_closing(&mut self) {
        self.status = BackendStatus::Closing;
    }

    pub fn retry_policy(&mut self) -> &mut retry::RetryPolicyWrapper {
        &mut self.retry_policy
    }

    /// Whether this backend can take a new connection at `now`.
    ///
    /// A backend marked down by passive detection cannot, whatever its retry
    /// policy says: only the fail-open regime of
    /// `BackendList::select_tiers`, which ignores health, still reaches it.
    pub fn can_open(&self, now: Instant) -> bool {
        if !self.health.is_healthy() || self.marked_down {
            return false;
        }
        if let Some(action) = self.retry_policy.can_try(now) {
            self.status == BackendStatus::Normal && action == retry::RetryAction::OKAY
        } else {
            false
        }
    }

    /// Canonical "available" check used by per-backend metrics and cluster
    /// availability accounting. Slightly more permissive than `can_open()`:
    /// a backend currently in an exponential-backoff *wait window* still
    /// counts as available because the next call after the window ends
    /// will route to it without operator intervention. The dashboard
    /// reading must reflect "operationally up, not exhausted" rather than
    /// "ready to receive *this* request" — flicking the gauge to 0 on
    /// every transient backoff would drown out genuine `is_down()`
    /// transitions. Pairs with `BackendList::evaluate_availability`,
    /// which applies the same predicate cluster-wide.
    pub fn is_available(&self) -> bool {
        // `marked_down` implies `retry_policy.is_down()`; it is read anyway so
        // the predicate states every reason a backend is out.
        self.health.is_healthy()
            && self.status == BackendStatus::Normal
            && !self.retry_policy.is_down()
            && !self.marked_down
    }

    /// The cluster's passive failure detection, as this backend applies it.
    pub fn passive_detection(&self) -> PassiveDetection {
        self.passive
    }

    /// Whether passive detection took this backend out of selection
    /// (`on_error = mark_down`).
    pub fn is_marked_down(&self) -> bool {
        self.marked_down
    }

    /// Apply the cluster's passive failure detection to this backend, keeping
    /// the failures it already counted (at most the new `error_limit`).
    ///
    /// The change can move the backend: a lowered limit can take it down, a
    /// raised one bring it back, a switch to `mark_down` mark a backend that
    /// is already down, and a switch away from it release the mark (the
    /// backend stays down, now under trial traffic). A backend still marked
    /// stays down whatever the new limit: only the health check clears a mark.
    pub fn set_passive_detection(&mut self, passive: PassiveDetection) -> PassiveTransition {
        if self.passive == passive {
            return PassiveTransition::Unchanged;
        }
        let was_down = self.retry_policy.is_down();
        self.passive = passive;
        self.retry_policy
            .set_max_tries(passive.error_limit as usize);
        if passive.on_error != OnError::MarkDown {
            self.marked_down = false;
        }
        if self.marked_down {
            self.retry_policy.hold_at_limit();
        }
        let is_down = self.retry_policy.is_down();
        let transition = if is_down && passive.on_error == OnError::MarkDown && !self.marked_down {
            self.mark_down();
            PassiveTransition::MarkedDown {
                newly_down: !was_down,
            }
        } else if is_down && !was_down {
            PassiveTransition::Down
        } else if !is_down && was_down {
            PassiveTransition::Up
        } else {
            PassiveTransition::Unchanged
        };
        debug_assert_eq!(
            self.retry_policy.max_tries(),
            passive.error_limit as usize,
            "the retry policy must count up to the new error limit"
        );
        self.check_passive_invariants();
        transition
    }

    /// A connection to this backend failed at `now`: `failures += 1` and the
    /// retry policy's backoff, whose jitter is drawn from `rng`. Every
    /// `observe` mode counts it.
    ///
    /// A failure inside an open backoff window is not counted, as the retry
    /// policy ignores it: `counted` is `None` then.
    pub fn record_connect_failure<R: Rng + ?Sized>(
        &mut self,
        now: Instant,
        rng: &mut R,
    ) -> PassiveOutcome {
        let was_down = self.retry_policy.is_down();
        let failures_before = self.failures;
        // `fail` acts exactly when no window is open at `now`.
        let counted = matches!(
            self.retry_policy.can_try(now),
            Some(retry::RetryAction::OKAY)
        );
        self.failures += 1;
        self.retry_policy.fail(now, rng);
        debug_assert_eq!(
            self.failures,
            failures_before + 1,
            "a failed connection advances the failure counter by exactly one"
        );
        debug_assert!(
            !counted
                || !matches!(
                    self.retry_policy.can_try(now),
                    Some(retry::RetryAction::OKAY)
                ),
            "a counted connection failure opens a backoff window"
        );
        PassiveOutcome {
            counted: counted.then_some(PassiveError::Connect),
            transition: self.settle_errors(was_down),
        }
    }

    /// A failure of `kind` (not [`PassiveError::Connect`]) observed at `now`
    /// on an established connection to this backend. Counted when the
    /// cluster's `observe` covers it, without a backoff window until the count
    /// reaches the limit; `None` when it does not count.
    pub fn record_observed_error<R: Rng + ?Sized>(
        &mut self,
        kind: PassiveError,
        now: Instant,
        rng: &mut R,
    ) -> PassiveOutcome {
        debug_assert_ne!(
            kind,
            PassiveError::Connect,
            "a failed connection goes through record_connect_failure"
        );
        if !self.passive.counts(kind) {
            return PassiveTransition::Unchanged.into();
        }
        let was_down = self.retry_policy.is_down();
        let count_before = self.retry_policy.current_tries();
        self.retry_policy.record_error(now, rng);
        debug_assert!(
            self.retry_policy.current_tries() > count_before || was_down,
            "an observed error below the limit must be counted"
        );
        PassiveOutcome {
            counted: Some(kind),
            transition: self.settle_errors(was_down),
        }
    }

    /// A connection to this backend was established at `now`. `failures`
    /// starts again; under `observe = connect` the retry policy does too,
    /// which brings a down backend back. Under `layer4` and `layer7` a
    /// connection proves nothing about the requests it carries, so the count
    /// waits for [`Self::record_observed_success`].
    pub fn record_connect_success(&mut self, now: Instant) -> PassiveTransition {
        self.failures = 0;
        if self.passive.observe != ObserveMode::Connect {
            return PassiveTransition::Unchanged;
        }
        self.reset_failures(now)
    }

    /// A success at `level` observed at `now`: a complete response for
    /// [`ObserveMode::Layer4`], a response below 500 for
    /// [`ObserveMode::Layer7`]. Starts the count again when it is the level
    /// the cluster observes.
    pub fn record_observed_success(
        &mut self,
        level: ObserveMode,
        now: Instant,
    ) -> PassiveTransition {
        debug_assert_ne!(
            level,
            ObserveMode::Connect,
            "a connection success goes through record_connect_success"
        );
        if self.passive.observe != level {
            return PassiveTransition::Unchanged;
        }
        self.reset_failures(now)
    }

    /// The active health check of this backend's cluster passed at `now`:
    /// clear a passive mark once the probes have passed `healthy_threshold`
    /// times in a row since it was set, and start the failure count again.
    /// Returns whether a mark was cleared.
    pub fn clear_mark_on_health_check(&mut self, healthy_threshold: u32, now: Instant) -> bool {
        if !self.marked_down
            || !self.health.is_healthy()
            || self.health.consecutive_successes < healthy_threshold
        {
            return false;
        }
        self.unmark(now);
        debug_assert!(
            self.is_available() || self.status != BackendStatus::Normal,
            "a backend whose mark the health check cleared is available again"
        );
        true
    }

    /// Release a passive mark nothing would ever clear any more — the
    /// cluster's health check went away — and start the failure count
    /// again. Returns whether there was a mark.
    pub(crate) fn release_mark(&mut self, now: Instant) -> bool {
        if !self.marked_down {
            return false;
        }
        self.unmark(now);
        true
    }

    fn unmark(&mut self, now: Instant) {
        debug_assert!(self.marked_down, "only a marked backend is unmarked");
        self.marked_down = false;
        self.failures = 0;
        self.retry_policy.succeed(now);
        debug_assert!(
            !self.retry_policy.is_down() && !self.marked_down,
            "an unmarked backend is neither marked nor down"
        );
        self.check_passive_invariants();
    }

    /// Start the failure count again, unless the backend is marked: a mark
    /// waits for the health check, so a success that fail-open let through
    /// does not lift it.
    fn reset_failures(&mut self, now: Instant) -> PassiveTransition {
        if self.marked_down {
            return PassiveTransition::Unchanged;
        }
        let was_down = self.retry_policy.is_down();
        self.retry_policy.succeed(now);
        debug_assert_eq!(
            self.retry_policy.current_tries(),
            0,
            "a success starts the count again"
        );
        self.check_passive_invariants();
        if was_down {
            PassiveTransition::Up
        } else {
            PassiveTransition::Unchanged
        }
    }

    /// The transition a counted failure caused: down (or marked down) when
    /// it is the one that reached the limit, nothing otherwise.
    fn settle_errors(&mut self, was_down: bool) -> PassiveTransition {
        let transition = if was_down || !self.retry_policy.is_down() {
            PassiveTransition::Unchanged
        } else if self.passive.on_error == OnError::MarkDown {
            self.mark_down();
            PassiveTransition::MarkedDown { newly_down: true }
        } else {
            PassiveTransition::Down
        };
        // Pair: a backend that was already down reports nothing new, and one
        // that reports a transition is down now.
        debug_assert!(
            !was_down || transition == PassiveTransition::Unchanged,
            "a failure on a backend already down is not a new transition"
        );
        debug_assert!(
            transition == PassiveTransition::Unchanged || self.retry_policy.is_down(),
            "a down transition leaves the retry policy down"
        );
        self.check_passive_invariants();
        transition
    }

    /// Take the backend out of selection. The active check vouches for it
    /// again only with a full streak of passing probes after the mark, as
    /// HAProxy's `on-error mark-down` forces its check to fail: probes that
    /// passed while the backend was failing requests prove nothing.
    fn mark_down(&mut self) {
        debug_assert_eq!(
            self.passive.on_error,
            OnError::MarkDown,
            "only a mark_down cluster marks its backends"
        );
        debug_assert!(self.retry_policy.is_down(), "only a down backend is marked");
        self.marked_down = true;
        self.health.consecutive_successes = 0;
    }

    /// The passive state agrees with itself: the retry policy counts up to
    /// the cluster's `error_limit`, and a backend is marked exactly when its
    /// cluster marks down and it is down.
    fn check_passive_invariants(&self) {
        debug_assert_eq!(
            self.retry_policy.max_tries(),
            self.passive.error_limit as usize,
            "the retry policy counts up to the cluster's error limit"
        );
        debug_assert_eq!(
            self.marked_down,
            self.passive.on_error == OnError::MarkDown && self.retry_policy.is_down(),
            "a backend is marked exactly when its cluster marks down and it is down"
        );
    }

    pub fn inc_connections(&mut self) -> Option<usize> {
        let before = self.active_connections;
        if self.status == BackendStatus::Normal {
            self.active_connections += 1;
            // A `Normal` backend always increments by exactly one and reports the
            // post-increment count back to the caller.
            debug_assert_eq!(
                self.active_connections,
                before + 1,
                "inc_connections must add exactly one active connection"
            );
            Some(self.active_connections)
        } else {
            // Non-`Normal` backends refuse new connections and leave the gauge
            // untouched (no silent increment on a Closing/Closed backend).
            debug_assert_eq!(
                self.active_connections, before,
                "inc_connections must not touch the count for a non-Normal backend"
            );
            None
        }
    }

    /// A connection in use closes. One at rest is taken first
    /// ([`Self::resume_connection`]).
    ///
    /// TODO: normalize with saturating_sub()
    pub fn dec_connections(&mut self) -> Option<usize> {
        let before = self.active_connections;
        debug_assert!(
            before == 0 || self.connections_in_use() > 0,
            "a connection at rest must be taken before it closes"
        );
        match self.status {
            BackendStatus::Normal => {
                if self.active_connections > 0 {
                    self.active_connections -= 1;
                }
                // The count drops by one when positive, otherwise saturates at
                // zero — it must never wrap below zero (usize underflow).
                debug_assert!(
                    self.active_connections <= before,
                    "dec_connections must never increase the active-connection count"
                );
                debug_assert_eq!(
                    self.active_connections,
                    before.saturating_sub(1),
                    "dec_connections must drop by exactly one (saturating at zero)"
                );
                Some(self.active_connections)
            }
            BackendStatus::Closed => {
                // A Closed backend has already been retired: nothing to decrement.
                debug_assert_eq!(
                    self.active_connections, before,
                    "dec_connections on a Closed backend must not mutate the count"
                );
                None
            }
            BackendStatus::Closing => {
                if self.active_connections > 0 {
                    self.active_connections -= 1;
                }
                debug_assert_eq!(
                    self.active_connections,
                    before.saturating_sub(1),
                    "dec_connections must drop by exactly one (saturating at zero)"
                );
                if self.active_connections == 0 {
                    self.status = BackendStatus::Closed;
                    // Draining a Closing backend to zero retires it: the
                    // lifecycle advances to Closed and we stop reporting a count.
                    debug_assert_eq!(
                        self.status,
                        BackendStatus::Closed,
                        "a fully drained Closing backend must become Closed"
                    );
                    None
                } else {
                    Some(self.active_connections)
                }
            }
        }
    }

    /// Count one more UDP flow on this backend.
    ///
    /// Whatever its status: a flow stays with the backend it was given after
    /// that backend is removed, and is counted there until it ends.
    pub(crate) fn open_flow(&mut self) {
        debug_assert!(
            self.active_flows < usize::MAX,
            "a worker cannot hold that many flows"
        );
        self.active_flows = self.active_flows.saturating_add(1);
        debug_assert!(self.active_flows > 0, "an open flow must be counted");
    }

    /// Count one UDP flow less on this backend: the flow that
    /// [`Self::open_flow`] counted has ended.
    pub(crate) fn close_flow(&mut self) {
        debug_assert!(
            self.active_flows > 0,
            "a backend cannot close a flow that it never counted"
        );
        self.active_flows = self.active_flows.saturating_sub(1);
    }

    /// Reserve a connection on this backend for a dial about to start.
    ///
    /// `active_connections += 1`, exactly the count a successful
    /// [`Self::try_connect`] takes, but before the connect: selection takes it
    /// under the same borrow as the choice (`BackendMap::reserve_backend`).
    /// Only a `Normal` backend can be chosen, and only a `Normal` backend
    /// accepts the reservation.
    pub fn reserve_connection(&mut self) -> Result<(), BackendError> {
        match self.inc_connections() {
            Some(_) => Ok(()),
            None => Err(BackendError::Status(self.status.to_owned())),
        }
    }

    /// Release the reservation of a dial whose connect failed at `now`, and
    /// record the failure: `failures += 1` and the retry policy's backoff,
    /// whose jitter is drawn from `rng`.
    ///
    /// Leaves the backend where a failed [`Self::try_connect`] leaves it: the
    /// reservation it releases is the count that call never took.
    ///
    /// Returns what the failure did to the backend's availability, for the
    /// caller to publish (`publish_passive_outcome`).
    pub fn release_failed_dial<R: Rng + ?Sized>(
        &mut self,
        now: Instant,
        rng: &mut R,
    ) -> PassiveOutcome {
        let (connections_before, failures_before) = (self.active_connections, self.failures);
        self.dec_connections();
        let outcome = self.record_connect_failure(now, rng);
        debug_assert_eq!(
            self.active_connections,
            connections_before.saturating_sub(1),
            "a failed dial must release exactly its one reservation (saturating at 0)"
        );
        debug_assert_eq!(
            self.failures,
            failures_before + 1,
            "a failed dial must advance the failure counter by exactly one"
        );
        outcome
    }

    /// Record that a connection took `dur` to establish, observed at `now`.
    pub fn set_connection_time(&mut self, dur: Duration, now: Instant) {
        self.connection_time.observe(dur.as_nanos() as f64, now);
    }

    /// The connection-time cost of this backend, as seen at `now`, for the
    /// connections in use.
    pub fn peak_ewma_connection(&mut self, now: Instant) -> f64 {
        self.connection_time.get(self.connections_in_use(), now)
    }

    /// The requests that this backend was given and that have not ended: those in flight, and
    /// those that wait for a connection to it to open, which [`Self::active_requests`] leaves
    /// out. `LoadMetric::RequestLatency` compares them with the share that the weight of the
    /// backend gives it. A backend that is being dialled for the first time has nothing in
    /// flight, and would read as idle until it opens.
    ///
    /// [`Self::connections_in_use`] is no substitute: one dial of an HTTP/2 connection can carry
    /// all the requests of a client, and a connection that is tied to its client is in use
    /// while it carries none.
    pub fn requests_given(&self) -> usize {
        self.active_requests
            .saturating_add(self.request_latency.held())
    }

    /// How long this backend should take to answer at `now`, in nanoseconds, when the fastest
    /// of those that it is compared with takes `fastest` ([`RequestLatency::expected`]).
    pub fn expected_latency(&self, fastest: f64, now: Instant) -> f64 {
        self.request_latency.expected(fastest, now)
    }

    /// The average time that this backend takes to answer, in nanoseconds
    /// ([`RequestLatency::average`]).
    pub fn average_latency(&self) -> Option<f64> {
        self.request_latency.average()
    }

    /// Open a connection to this backend on `network`. A failure at `now` arms
    /// the retry policy, whose backoff jitter is drawn from `rng`.
    pub fn try_connect<N: Network, R: Rng + ?Sized>(
        &mut self,
        network: &N,
        now: Instant,
        rng: &mut R,
    ) -> Result<N::Stream, BackendError> {
        let (address, unix_path) = self.dial_target()?;
        let dialed = network.dial(address, unix_path.as_deref());
        self.count_dial(dialed, now, rng).0
    }

    /// Where a connection to this backend leads: its address, and its Unix socket when it
    /// has one. It is a copy, because nobody holds a backend while it dials
    /// ([`Network::make_room_with`]).
    fn dial_target(&self) -> Result<(SocketAddr, Option<String>), BackendError> {
        if self.status != BackendStatus::Normal {
            return Err(BackendError::Status(self.status.to_owned()));
        }
        Ok((self.address, self.unix_path.clone()))
    }

    /// Count what became of a dial to [`Self::dial_target`]: one more connection, or one
    /// more failure. Also returns what a failure did to passive detection, for
    /// [`BackendMap::backend_from_cluster_id`] to publish under the cluster's id.
    fn count_dial<S, R: Rng + ?Sized>(
        &mut self,
        dialed: io::Result<S>,
        now: Instant,
        rng: &mut R,
    ) -> (Result<S, BackendError>, PassiveOutcome) {
        debug_assert_eq!(
            self.status,
            BackendStatus::Normal,
            "only a Normal backend is dialed"
        );
        let failures_before = self.failures;
        let connections_before = self.active_connections;

        match dialed {
            Ok(tcp_stream) => {
                //self.retry_policy.succeed();
                self.inc_connections();
                // Success registers exactly one new active connection and never
                // touches the failure counter.
                debug_assert_eq!(
                    self.active_connections,
                    connections_before + 1,
                    "a successful connect must register exactly one active connection"
                );
                debug_assert_eq!(
                    self.failures, failures_before,
                    "a successful connect must not bump the failure counter"
                );
                (Ok(tcp_stream), PassiveTransition::Unchanged.into())
            }
            Err(io_error) => {
                let outcome = self.record_connect_failure(now, rng);
                // A failed connect arms the retry policy and advances the
                // failure counter by exactly one, leaving the connection gauge
                // untouched (no connection was established).
                debug_assert_eq!(
                    self.failures,
                    failures_before + 1,
                    "a failed connect must advance the failure counter by exactly one"
                );
                debug_assert_eq!(
                    self.active_connections, connections_before,
                    "a failed connect must not register an active connection"
                );
                // TODO: handle EINPROGRESS. It is difficult. It is discussed here:
                // https://docs.rs/mio/latest/mio/net/struct.TcpStream.html#method.connect
                // with an example code here:
                // https://github.com/Thomasdezeeuw/heph/blob/0c4f1ab3eaf08bea1d65776528bfd6114c9f8374/src/net/tcp/stream.rs#L560-L622
                (Err(BackendError::MioConnection(io_error)), outcome)
            }
        }
    }
}

// when a backend has been removed from configuration and the last connection to
// it has stopped, it will be dropped, so we can notify that the backend server
// can be safely stopped
//
// Only a backend that was removed announces it: `BackendList::remove_backend`
// and `BackendMap::remove_cluster` retire the backend (`set_closing`) before
// they release it, and nothing sets a status back to `Normal`. A `Normal`
// backend that drops was never removed: the temporary `Backend` an `AddBackend`
// upsert is given, once its fields are copied onto the configured one, is
// dropped as `Normal`, and announcing it would tell a subscriber that a backend
// still configured and serving can be stopped.
impl std::ops::Drop for Backend {
    fn drop(&mut self) {
        if self.status == BackendStatus::Normal {
            return;
        }
        server::push_event(Event {
            kind: EventKind::RemovedBackendHasNoConnections as i32,
            backend_id: Some(self.backend_id.to_owned()),
            address: Some(self.address.into()),
            cluster_id: None,
            metric_detail: None,
            worker_id: None,
        });
    }
}

/// The clusters that a health checker probes, each with its check. It reads as a
/// `HashMap`.
///
/// It remembers which of them the checker must look at again: those whose check was
/// set, and those that gained a backend.
#[derive(Debug)]
pub struct ProbedClusters<T> {
    clusters: HashMap<ClusterId, T>,
    changed: BTreeSet<ClusterId>,
}

impl<T> Default for ProbedClusters<T> {
    fn default() -> Self {
        ProbedClusters {
            clusters: HashMap::new(),
            changed: BTreeSet::new(),
        }
    }
}

impl<T> Deref for ProbedClusters<T> {
    type Target = HashMap<ClusterId, T>;

    fn deref(&self) -> &Self::Target {
        &self.clusters
    }
}

impl<T> ProbedClusters<T> {
    /// Set the check of a cluster, and return the one that it replaces.
    pub fn insert(&mut self, cluster_id: ClusterId, check: T) -> Option<T> {
        self.changed.insert(cluster_id.to_owned());
        self.clusters.insert(cluster_id, check)
    }

    /// Remove the check of a cluster, and return it.
    pub fn remove(&mut self, cluster_id: &str) -> Option<T> {
        self.changed.remove(cluster_id);
        self.clusters.remove(cluster_id)
    }

    /// A cluster, probed or not, gained a backend.
    pub(crate) fn gained_backend(&mut self, cluster_id: &str) {
        if let Some((cluster_id, _)) = self.clusters.get_key_value(cluster_id) {
            self.changed.insert(cluster_id.to_owned());
        }
    }

    /// The clusters to look at again since the last call. All of them have a check.
    pub(crate) fn take_changed(&mut self) -> BTreeSet<ClusterId> {
        let changed = std::mem::take(&mut self.changed);
        debug_assert!(
            changed.iter().all(|id| self.clusters.contains_key(id)),
            "a cluster that lost its check has nothing to look at"
        );
        changed
    }
}

#[derive(Debug)]
pub struct BackendMap {
    pub backends: HashMap<ClusterId, BackendList>,
    pub health_check_configs: ProbedClusters<HealthCheckConfig>,
    /// The values behind the headers of a health check, in memory only. An
    /// entry is replaced together with its configuration and dropped with it:
    /// a configuration that names headers without a set satisfying them sends
    /// no probe.
    pub protected_health_check_headers: HashMap<ClusterId, ProtectedHeaderSet>,
    /// Whether the cluster's backends speak HTTP/2 (cluster.http2 = true).
    /// Mirrors the same backend-capability hint the mux router reads at
    /// `protocol/mux/router.rs::Router::plan_connect`. The health checker uses
    /// it to switch the probe wire format from HTTP/1.1 to h2c so an
    /// h2c-only backend is not probed with an HTTP/1.1 preface that
    /// would always fail.
    pub cluster_http2: HashMap<ClusterId, bool>,
    /// The clusters whose backends a UDP prober keeps marking (an active
    /// `udp.health`, see `udp_health_settings` in `crates/proto/src/udp.rs`). That
    /// prober writes the same `Backend.health` as the HTTP/TCP one and runs
    /// whether or not the cluster has a `health_check`, so losing the latter
    /// leaves a prober that can still mark a backend UP:
    /// [`Self::reset_cluster_health`] keeps the state of these clusters.
    pub(crate) udp_probed_clusters: ProbedClusters<()>,
    /// The one source of randomness selection and backoff draw from: it seeds
    /// every cluster's load-balancing policy and supplies the jitter of every
    /// backoff window a failed connection arms.
    ///
    /// [`Self::new`] seeds it once from `clock::entropy`: from the OS, so each
    /// worker draws an independent keystream, as the thread-local RNG it
    /// replaces did, or from the order of the draws under a `GivenClock`.
    /// [`Self::with_seed`] makes the whole map reproducible for a simulator
    /// (#1684). Taken at construction, never on the datapath.
    rng: StdRng,
}

impl Default for BackendMap {
    fn default() -> Self {
        Self::new()
    }
}

impl BackendMap {
    /// A backend map whose randomness is seeded from the OS, or by the clock that a
    /// simulation gave to this thread.
    pub fn new() -> BackendMap {
        Self::with_rng(clock::entropy())
    }

    /// A backend map whose every policy seed and backoff jitter derives from
    /// `seed`, for a deterministic simulator (#1684).
    pub fn with_seed(seed: u64) -> BackendMap {
        Self::with_rng(StdRng::seed_from_u64(seed))
    }

    fn with_rng(rng: StdRng) -> BackendMap {
        BackendMap {
            backends: HashMap::new(),
            health_check_configs: ProbedClusters::default(),
            protected_health_check_headers: HashMap::new(),
            cluster_http2: HashMap::new(),
            udp_probed_clusters: ProbedClusters::default(),
            rng,
        }
    }

    /// The map's generator, for a caller that arms a backend's retry policy
    /// outside [`Self::backend_from_cluster_id`] and needs its jitter.
    pub fn rng(&mut self) -> &mut StdRng {
        &mut self.rng
    }

    /// A number under `total`, each as likely as the others, for a request that
    /// several clusters share (`WeightedClusters::draw` in
    /// `crates/proto/src/router/weighted.rs`).
    pub fn draw_below(&mut self, total: NonZeroU64) -> u64 {
        self.rng.random_range(0..total.get())
    }

    /// Re-evaluate the availability of `cluster_id`, publish the
    /// `cluster.available_backends` / `cluster.total_backends` gauges,
    /// and emit the transition log + counter + `Event` exactly when the
    /// per-cluster state flips between `Available` and `AllDown`.
    ///
    /// Empty clusters (`total == 0`) never report `AllDown` — avoids log
    /// spam during cluster bootstrap when backends are still being
    /// registered. The (0, 0) gauges are still published so dashboards
    /// see "cluster exists, zero backends configured" as a distinct
    /// state from "cluster doesn't exist".
    ///
    /// Takes `&self` so callers that already hold `&mut BackendMap`
    /// can drop their `&mut BackendList` borrow before invoking it
    /// without re-borrowing.
    pub(crate) fn record_cluster_availability(&self, cluster_id: &str) {
        let Some(list) = self.backends.get(cluster_id) else {
            return;
        };

        let (available, total) = list.evaluate_availability();
        // A subset count can never exceed the whole, and it must match the
        // live backend vector length the helper just walked.
        debug_assert!(
            available <= total,
            "available backends ({available}) cannot exceed total ({total})"
        );
        debug_assert_eq!(
            total,
            list.backends.len(),
            "total must equal the number of registered backends"
        );
        gauge!(
            names::cluster::AVAILABLE_BACKENDS,
            available,
            Some(cluster_id),
            None
        );
        gauge!(
            names::cluster::TOTAL_BACKENDS,
            total,
            Some(cluster_id),
            None
        );

        let new_state = if total > 0 && available == 0 {
            ClusterAvailability::AllDown
        } else {
            ClusterAvailability::Available
        };
        // Empty clusters never report AllDown (avoids bootstrap log spam); a
        // cluster with at least one available backend is always Available.
        debug_assert!(
            !(total == 0 && new_state == ClusterAvailability::AllDown),
            "an empty cluster must never be reported AllDown"
        );
        debug_assert!(
            !(available > 0 && new_state == ClusterAvailability::AllDown),
            "a cluster with an available backend must not be AllDown"
        );

        let prev = list.availability.replace(new_state);
        // The cell now holds exactly the freshly computed state.
        debug_assert_eq!(
            list.availability.get(),
            new_state,
            "the availability cell must latch the newly computed state"
        );
        if prev == new_state {
            return;
        }
        match (prev, new_state) {
            (ClusterAvailability::Available, ClusterAvailability::AllDown) => {
                error!("cluster {}: all {} backends are down", cluster_id, total);
                incr!(
                    names::cluster::NO_AVAILABLE_BACKENDS,
                    Some(cluster_id),
                    None
                );
                push_event(Event {
                    kind: EventKind::NoAvailableBackends as i32,
                    cluster_id: Some(cluster_id.to_owned()),
                    backend_id: None,
                    address: None,
                    metric_detail: None,
                    worker_id: None,
                });
            }
            (ClusterAvailability::AllDown, ClusterAvailability::Available) => {
                info!(
                    "cluster {}: backends recovered ({}/{} available)",
                    cluster_id, available, total
                );
                incr!(names::cluster::AVAILABLE_RECOVERED, Some(cluster_id), None);
                push_event(Event {
                    kind: EventKind::ClusterRecovered as i32,
                    cluster_id: Some(cluster_id.to_owned()),
                    backend_id: None,
                    address: None,
                    metric_detail: None,
                    worker_id: None,
                });
            }
            _ => {}
        }
    }

    /// Forget everything the map holds for `cluster_id`: its backend list,
    /// with the load-balancing policy and shuffle sharding it carries, its
    /// health-check configuration and its `http2` hint. A session that already
    /// holds one of its backends keeps it until the session closes;
    /// [`Self::close_backend_connection`] ignores a cluster that is gone.
    /// Every backend it drops is marked `Closing`, as `BackendList::remove_backend`
    /// marks the ones it drops, so a connection pooled on it drains the
    /// requests it carries and takes no new one, even once a cluster of the
    /// same id is added again.
    pub fn remove_cluster(&mut self, cluster_id: &str) {
        if let Some(list) = self.backends.remove(cluster_id) {
            for backend in &list.backends {
                backend.borrow_mut().set_closing();
            }
        }
        self.health_check_configs.remove(cluster_id);
        self.protected_health_check_headers.remove(cluster_id);
        self.cluster_http2.remove(cluster_id);
        self.udp_probed_clusters.remove(cluster_id);
        debug_assert!(
            !self.backends.contains_key(cluster_id)
                && !self.health_check_configs.contains_key(cluster_id)
                && !self.cluster_http2.contains_key(cluster_id)
                && !self.udp_probed_clusters.contains_key(cluster_id),
            "remove_cluster must leave nothing keyed by the cluster"
        );
    }

    /// Record (or clear) the `cluster.http2` backend-capability hint for
    /// `cluster_id`. The health checker reads the resulting map at probe
    /// time so the wire format follows what the mux router will use to
    /// connect to the same backends.
    pub fn set_cluster_http2(&mut self, cluster_id: &str, http2: bool) {
        if http2 {
            self.cluster_http2.insert(cluster_id.into(), true);
        } else {
            self.cluster_http2.remove(cluster_id);
        }
    }

    /// Record whether a UDP prober is armed for `cluster_id` (its `udp.health`
    /// block is present and its mode is not `HEALTH_OFF`, see
    /// `udp_health_settings` in `crates/proto/src/udp.rs`). While one is, it hears of the
    /// backends that join the cluster, and dropping the cluster's HTTP/TCP health check
    /// does not reset the health of its backends: the UDP prober keeps running and owns
    /// their rise/fall hysteresis. Call it before the health check is set or cleared, so
    /// that the reset sees the cluster as it is after the upsert.
    pub fn set_udp_health_prober(&mut self, cluster_id: &str, armed: bool) {
        if armed {
            self.udp_probed_clusters.insert(cluster_id.into(), ());
        } else {
            self.udp_probed_clusters.remove(cluster_id);
        }
    }

    /// Replace the configuration and the values behind its headers as one
    /// step: both change or neither does. A probe already in flight composed
    /// its request from the previous set and is not affected.
    pub fn set_protected_health_check(
        &mut self,
        cluster_id: &str,
        config: HealthCheckConfig,
        headers: ProtectedHeaderSet,
    ) {
        self.health_check_configs.insert(cluster_id.into(), config);
        self.protected_health_check_headers
            .insert(cluster_id.into(), headers);
    }

    /// Put back exactly what a protected health check replaced: the
    /// configuration and the values behind its headers, each present or absent
    /// as it was.
    ///
    /// Restoring *no* configuration is a removal of the health check, so it
    /// resets the backends the aborted configuration's probes marked DOWN just
    /// as [`set_health_check_config`](Self::set_health_check_config) does for a
    /// `RemoveHealthCheck`: the cluster is back to having no prober, and none
    /// would ever mark them UP again. The caller drops the probes still in
    /// flight (`HealthChecker::handle_protected_order` in
    /// `crates/proto/src/health_check.rs`), which only it can.
    pub fn restore_health_check(
        &mut self,
        cluster_id: &str,
        config: Option<HealthCheckConfig>,
        headers: Option<ProtectedHeaderSet>,
    ) {
        match config {
            Some(config) => {
                self.health_check_configs.insert(cluster_id.into(), config);
            }
            None => self.drop_health_check(cluster_id),
        }
        match headers {
            Some(headers) => {
                self.protected_health_check_headers
                    .insert(cluster_id.into(), headers);
            }
            None => {
                self.protected_health_check_headers.remove(cluster_id);
            }
        }
    }

    pub fn set_health_check_config(&mut self, cluster_id: &str, config: Option<HealthCheckConfig>) {
        // The values kept for the previous configuration survive only when the
        // new one names exactly the same headers, reaches the backends the same
        // way and still fits them (`ProtectedHeaderSet::authorizes`). A threshold
        // or load-balancing update therefore keeps its probes; a cleared,
        // reordered, foreign-epoch, malformed or merely same-named list, or
        // another TLS client, drops the values, so a credential is never sent
        // under new metadata nor to a backend it was not given for.
        let keeps_values = config.as_ref().is_some_and(|new| {
            !new.headers.is_empty()
                && self
                    .protected_health_check_headers
                    .get(cluster_id)
                    .is_some_and(|held| held.authorizes(new))
        });
        if !keeps_values {
            self.protected_health_check_headers.remove(cluster_id);
        }
        match config {
            Some(c) => {
                self.health_check_configs.insert(cluster_id.into(), c);
            }
            None => self.drop_health_check(cluster_id),
        }
    }

    /// Forget the health check of a cluster, if it has one, and what its probes
    /// said of the backends.
    fn drop_health_check(&mut self, cluster_id: &str) {
        let had_check = self.health_check_configs.remove(cluster_id).is_some();
        self.reset_cluster_health(cluster_id);
        // The gauge follows the results of the probes, and none will come any
        // more: without this it would hold the last count for good, `0` when
        // the check was removed because it marked every backend DOWN.
        if had_check && let Some(backend_list) = self.backends.get(cluster_id) {
            backend_list.publish_healthy_backends(cluster_id);
        }
    }

    /// A cluster that has no health check has no prober, so nothing will ever
    /// mark a backend UP again. When the health check goes away — dropped by
    /// the operator, or restored to none by an aborted protected change — any
    /// previously-recorded `HealthState::Unhealthy` would otherwise stick:
    /// `next_available_backend` keeps skipping the backend even though we have
    /// stopped probing it. Reset every backend in the cluster to a pristine
    /// healthy state so the load balancer can route again.
    ///
    /// Unless a UDP prober is armed for the cluster
    /// ([`Self::set_udp_health_prober`]): that prober outlives the health
    /// check, keeps writing the same `Backend.health` and marks a backend UP
    /// again after its `rise` successes, so the premise above is false and the
    /// reset would only erase its rise/fall hysteresis, putting back in
    /// rotation a backend it marked DOWN.
    fn reset_cluster_health(&mut self, cluster_id: &str) {
        if self.udp_probed_clusters.contains_key(cluster_id) {
            return;
        }
        if let Some(backend_list) = self.backends.get(cluster_id) {
            let now = clock::now();
            for backend in &backend_list.backends {
                let mut backend = backend.borrow_mut();
                let was_healthy = backend.health.is_healthy();
                backend.health = HealthState::default();
                // A passive mark waits for the probes that just went away:
                // release it with the health state, or the backend would stay
                // out of selection for good. `on_error = mark_down` refuses a
                // cluster without a health check, so this is the defensive
                // path of an aborted protected health check.
                if backend.release_mark(now) {
                    log_passive_transition(
                        PassiveTransition::Up,
                        cluster_id,
                        &backend.backend_id,
                        backend.address,
                    );
                    publish_passive_outcome(
                        PassiveTransition::Up.into(),
                        Some(cluster_id),
                        &backend,
                        None,
                    );
                    continue;
                }
                // The DOWN transition in `health_check.rs` latched
                // `backend.available = 0` and no probe will ever flip
                // it back: a backend the reset made routable again
                // must say so. One that is still unavailable (retry
                // policy down) keeps its 0, and one that was never
                // marked DOWN holds no stale value.
                if !was_healthy {
                    publish_availability(&backend, Some(cluster_id), None);
                }
            }
        }
        // Re-emit the rollup gauges so dashboards reflect the
        // post-reset availability instead of holding the last
        // health-check value indefinitely.
        self.record_cluster_availability(cluster_id);
    }

    pub fn import_configuration_state(
        &mut self,
        backends: &HashMap<ClusterId, Vec<sozu_command::response::Backend>>,
    ) {
        // Seed the clusters in id order, not in the `HashMap`'s: its
        // `RandomState` iterates differently in every process, so drawing in
        // that order would hand a seeded map's seeds to different clusters on
        // every run (#1684). Sorting the ids allocates once, on this
        // control-plane replay path only.
        let mut cluster_ids: Vec<&ClusterId> = backends.keys().collect();
        cluster_ids.sort_unstable();
        for cluster_id in cluster_ids {
            let list =
                BackendList::import_configuration_state(&backends[cluster_id], self.rng.next_u64());
            self.backends.insert(cluster_id.clone(), list);
            self.health_check_configs.gained_backend(cluster_id);
            self.udp_probed_clusters.gained_backend(cluster_id);
        }
        // Replay path inserts every cluster's backend list without
        // touching the gauge emission sites used by add/remove/health.
        // Latch `cluster.available_backends` and `.total_backends` here
        // so a freshly-loaded worker reports correct values on the very
        // first `QueryMetrics` instead of zero until something else
        // mutates each cluster.
        for cluster_id in backends.keys() {
            self.record_cluster_availability(cluster_id);
        }
    }

    pub fn add_backend(&mut self, cluster_id: &str, backend: Backend) {
        let address = backend.address;
        self.get_or_create_backend_list_for_cluster(cluster_id)
            .add_backend(backend);
        self.health_check_configs.gained_backend(cluster_id);
        self.udp_probed_clusters.gained_backend(cluster_id);
        // Adding a backend must leave the cluster present and containing the
        // just-added address (whether it created the entry or updated in place).
        debug_assert!(
            self.backends
                .get(cluster_id)
                .is_some_and(|list| list.has_backend(&address)),
            "add_backend must leave the backend present in its cluster"
        );
        // Publish initial gauges and surface the corner case where a fresh
        // cluster's first backend is already down (e.g. registered with a
        // pre-existing failed retry policy). For an `Available` initial
        // backend this is just a (1, 1) gauge emission with no transition.
        self.record_cluster_availability(cluster_id);
    }

    // TODO: return <Result, BackendError>, log the error downstream
    /// Remove the backend identified by `(backend_id, backend_address)` from
    /// `cluster_id` and return whether it was present. A backend of another
    /// id at the same address stays (#1821).
    pub fn remove_backend(
        &mut self,
        cluster_id: &str,
        backend_id: &str,
        backend_address: &SocketAddr,
    ) -> bool {
        let removed = if let Some(backends) = self.backends.get_mut(cluster_id) {
            let removed = backends.remove_backend(backend_id, backend_address);
            if !removed {
                warn!(
                    "No backend matches id {} at address {:?} in cluster {}: nothing removed",
                    backend_id, backend_address, cluster_id
                );
            }
            removed
        } else {
            error!(
                "Backend was already removed: cluster id {}, backend id {}, address {:?}",
                cluster_id, backend_id, backend_address
            );
            return false;
        };
        debug_assert!(
            self.backends.get(cluster_id).is_none_or(|list| list
                .find_backend_by_identity(backend_id, backend_address)
                .is_none()),
            "remove_backend must evict the backend it names"
        );
        // Re-evaluate so removing the last backend logs an explicit
        // `AllDown` transition (or, with `total == 0`, drops back to
        // silent gauges).
        self.record_cluster_availability(cluster_id);
        removed
    }

    // TODO: return <Result, BackendError>, log the error downstream
    pub fn close_backend_connection(&mut self, cluster_id: &str, addr: &SocketAddr) {
        if let Some(cluster_backends) = self.backends.get_mut(cluster_id)
            && let Some(ref mut backend) = cluster_backends.find_backend(addr)
        {
            backend.borrow_mut().dec_connections();
        }
    }

    /// The backend of `cluster_id` that `backend_id` and `address` identify.
    pub fn find_backend(
        &self,
        cluster_id: &str,
        backend_id: &str,
        address: &SocketAddr,
    ) -> Option<Rc<RefCell<Backend>>> {
        let backends = self.backends.get(cluster_id)?;
        let found = backends.find_backend_by_identity(backend_id, address)?;
        debug_assert_eq!(
            found.borrow().status,
            BackendStatus::Normal,
            "a backend leaves its cluster when it is removed"
        );
        Some(Rc::clone(found))
    }

    /// Whether `cluster_id` still holds a backend carrying `backend_id`, at
    /// any address. Backend metrics are labelled by id alone, so every entry
    /// sharing an id feeds one metrics row.
    pub fn has_backend_id(&self, cluster_id: &str, backend_id: &str) -> bool {
        self.backends.get(cluster_id).is_some_and(|backends| {
            backends
                .backends
                .iter()
                .any(|backend| backend.borrow().backend_id == backend_id)
        })
    }

    pub fn has_backend(&self, cluster_id: &str, backend: &Backend) -> bool {
        self.backends
            .get(cluster_id)
            .map(|backends| backends.has_backend(&backend.address))
            .unwrap_or(false)
    }

    /// Select a backend of `cluster_id` at `now` and connect to it on `network`.
    ///
    /// The TCP proxy's entry point: it selects and connects in one call, and
    /// `Backend::try_connect` counts the connection once it is established.
    /// The HTTP mux reserves with [`Self::reserve_backend`] instead and
    /// connects on its own side.
    ///
    /// `key` is the client's affinity key, which `HRW` and `MAGLEV` pin the
    /// client on and every other policy ignores: the HTTP, HTTPS and TCP
    /// datapaths pass the one they derived for a cluster using either
    /// policy, and `None` otherwise (see
    /// [`BackendList::next_available_backend_with_key`]).
    ///
    /// The selection is counted in [`RequestUnit::Session`]: a TCP session
    /// counts no request, so a cluster whose `LEAST_LOADED` or
    /// `POWER_OF_TWO` policy reads `load_metric = "REQUESTS"` is compared on
    /// its backends' active connections, one session being one request,
    /// instead of on a request count that stays `0` everywhere (#1983).
    pub fn backend_from_cluster_id<N: Network>(
        &mut self,
        network: &N,
        cluster_id: &str,
        key: Option<u64>,
        now: Instant,
    ) -> Result<(Rc<RefCell<Backend>>, N::Stream), BackendError> {
        let demand = Demand::Connection(RequestUnit::Session);
        let next_backend = self.select_backend(cluster_id, key, now, &[], demand, false)?;

        let target = {
            let backend = next_backend.borrow();
            debug!(
                "Connecting {} -> {:?}",
                cluster_id,
                (
                    backend.address,
                    backend.active_connections,
                    backend.failures
                )
            );
            backend.dial_target()
        };
        let dialed = target.map(|(address, unix_path)| network.dial(address, unix_path.as_deref()));
        let tcp_stream = {
            let mut borrowed_backend = next_backend.borrow_mut();
            let (connected, outcome) = match dialed {
                Ok(dialed) => borrowed_backend.count_dial(dialed, now, &mut self.rng),
                Err(refused) => (Err(refused), PassiveTransition::Unchanged.into()),
            };
            if outcome != PassiveTransition::Unchanged.into() {
                log_passive_transition(
                    outcome.transition,
                    cluster_id,
                    &borrowed_backend.backend_id,
                    borrowed_backend.address,
                );
                publish_passive_outcome(outcome, Some(cluster_id), &borrowed_backend, None);
            }
            if matches!(connected, Err(BackendError::MioConnection(_))) {
                incr!(
                    names::backend::CONNECTIONS_ERROR,
                    Some(cluster_id),
                    Some(&borrowed_backend.backend_id)
                );
            }
            connected.map_err(|backend_error| BackendError::ConnectionFailures {
                cluster_id: cluster_id.to_owned(),
                backend_address: borrowed_backend.address,
                failures: borrowed_backend.failures,
                error: backend_error.to_string(),
            })?
        };

        // Connection succeeded: re-evaluate so we capture an
        // AllDown -> Available recovery transition the moment a request
        // first hits a healthy backend after an outage. `next_backend` is
        // not borrowed here (the inner block dropped `borrowed_backend`),
        // so the helper's `BackendList::evaluate_availability` walk is
        // free to call `borrow()` on every backend.
        self.record_cluster_availability(cluster_id);

        // The selected backend is a live member of the cluster it was drawn
        // from — selection never fabricates or returns a stale backend.
        debug_assert!(
            self.backends.get(cluster_id).is_some_and(|list| {
                let picked = next_backend.borrow().address;
                list.has_backend(&picked)
            }),
            "the selected backend must belong to the cluster's live set"
        );

        Ok((next_backend.clone(), tcp_stream))
    }

    /// Select a backend of `cluster_id` at `now` and reserve a connection on
    /// it, without connecting (#1684).
    ///
    /// The reservation is `active_connections += 1`, taken under the same
    /// borrow as the choice, so the next selection weighs it exactly as it
    /// weighed the connection `Backend::try_connect` used to count at the
    /// dial. The caller connects. A `connect(2)` that fails releases the
    /// reservation through [`Backend::release_failed_dial`], which also
    /// records the failure. A dial that connects but is abandoned before its
    /// connection is registered releases it with a plain
    /// `Backend::dec_connections`, recording no failure (the mux's
    /// `BackendChange::ConnectionClosed`, #1713). A connection that starts
    /// keeps it, and its close releases it like any other.
    ///
    /// `key` is the client's affinity key, as for
    /// [`Self::backend_from_cluster_id`].
    pub fn reserve_backend(
        &mut self,
        cluster_id: &str,
        key: Option<u64>,
        now: Instant,
    ) -> Result<Rc<RefCell<Backend>>, BackendError> {
        self.reserve_backend_excluding(cluster_id, key, now, &[])
    }

    /// [`Self::reserve_backend`], preferring a backend whose address is not in
    /// `exclude`: the backends a request already failed to connect to
    /// (sozu-proxy/sozu#1800). See `BackendList::select_with_key_excluding`
    /// for what happens when every selectable backend is excluded.
    pub fn reserve_backend_excluding(
        &mut self,
        cluster_id: &str,
        key: Option<u64>,
        now: Instant,
        exclude: &[SocketAddr],
    ) -> Result<Rc<RefCell<Backend>>, BackendError> {
        let demand = Demand::Connection(RequestUnit::Request);
        let backend = self.choose(cluster_id, None, key, now, exclude, demand)?;
        self.reserve_chosen(cluster_id, &backend)?;
        Ok(backend)
    }

    /// Choose the backend of one HTTP request of `cluster_id` at `now`, and
    /// reserve nothing: the request may go on a connection that is already
    /// open. When it needs a new one, [`Self::reserve_chosen`] comes next, with
    /// nothing in between that yields.
    ///
    /// `sticky_session` is the cookie of the client on a frontend that sticks,
    /// `key` its affinity key and `exclude` the backends that this request
    /// already failed to connect to, as for
    /// [`Self::reserve_sticky_backend_excluding`]. A backend at its connection
    /// cap stays a candidate while it has a connection at rest, or while
    /// `has_stream_room` says that the session of the request holds an HTTP/2
    /// connection to it with room for a stream.
    pub fn select_for_request(
        &mut self,
        cluster_id: &str,
        sticky_session: Option<&str>,
        key: Option<u64>,
        now: Instant,
        exclude: &[SocketAddr],
        has_stream_room: HasStreamRoom<'_>,
    ) -> Result<Rc<RefCell<Backend>>, BackendError> {
        let demand = Demand::Request(has_stream_room);
        self.choose(cluster_id, sticky_session, key, now, exclude, demand)
    }

    /// How many connections `backend`, of `cluster_id`, may have
    /// ([`Backend::connection_limit`]); `None` for as many as it needs.
    pub fn connection_limit(&self, cluster_id: &str, backend: &Backend) -> Option<usize> {
        let default =
            (self.backends.get(cluster_id)).and_then(BackendList::max_connections_per_backend);
        backend.connection_limit(default)
    }

    /// Whether `backend`, of `cluster_id`, may have one more connection
    /// ([`Backend::has_connection_room`]).
    pub fn has_connection_room(&self, cluster_id: &str, backend: &Backend) -> bool {
        let default =
            (self.backends.get(cluster_id)).and_then(BackendList::max_connections_per_backend);
        backend.has_connection_room(default)
    }

    /// Reserve, on the `backend` of `cluster_id` that a selection has just
    /// chosen, the connection that its caller is about to dial: see
    /// [`Self::reserve_backend`] for what releases it.
    ///
    /// The backend must be below its cap. One that [`Self::select_for_request`]
    /// chose at its cap for its connections at rest has to lose one of them
    /// first.
    pub fn reserve_chosen(
        &self,
        cluster_id: &str,
        backend: &Rc<RefCell<Backend>>,
    ) -> Result<(), BackendError> {
        // Re-evaluate on a successful selection, as the connecting path does
        // on a successful connect, so an AllDown -> Available recovery is
        // reported the moment a request reaches a backend again.
        self.record_cluster_availability(cluster_id);
        // No other selection runs between the choice and this reservation:
        // the worker is single-threaded and nothing in between yields. The
        // backend was below its cap when chosen, so the reservation keeps
        // `active_connections` within it.
        debug_assert!(
            self.has_connection_room(cluster_id, &backend.borrow()),
            "a backend reserved by selection must be below its connection cap"
        );
        debug_assert!(
            self.backends.get(cluster_id).is_some_and(|list| {
                let mut backends = list.backends.iter();
                backends.any(|known| Rc::ptr_eq(known, backend))
            }),
            "a connection is reserved on a backend of its cluster"
        );
        backend.borrow_mut().reserve_connection()
    }

    /// Choose a backend of `cluster_id` for `demand`: the one that
    /// `sticky_session` names if it can take it, else the pick of the policy.
    fn choose(
        &mut self,
        cluster_id: &str,
        sticky_session: Option<&str>,
        key: Option<u64>,
        now: Instant,
        exclude: &[SocketAddr],
        demand: Demand<'_>,
    ) -> Result<Rc<RefCell<Backend>>, BackendError> {
        let mut sticky_at_cap = false;
        if let Some(sticky_session) = sticky_session {
            let sticky = self
                .backends
                .get_mut(cluster_id)
                .and_then(|list| list.find_sticky_for(sticky_session, now, demand))
                .filter(|backend| !exclude.contains(&backend.borrow().address));
            if let Some(backend) = sticky {
                return Ok(Rc::clone(backend));
            }
            // A sticky backend at its connection cap is skipped like any
            // other full backend: the client is served by an ordinary
            // selection, and answered a cookie for the backend it lands
            // on (sozu-proxy/sozu#1984).
            sticky_at_cap = self
                .backends
                .get(cluster_id)
                .is_some_and(|list| list.sticky_at_cap(sticky_session, now, exclude));
            debug!(
                "Couldn't find a backend corresponding to sticky_session {} for cluster {}{}",
                sticky_session,
                cluster_id,
                if sticky_at_cap {
                    ": it is at its max_connections"
                } else {
                    ""
                }
            );
        }
        let backend = self.select_backend(cluster_id, key, now, exclude, demand, sticky_at_cap)?;
        debug_assert_eq!(
            backend.borrow().status,
            BackendStatus::Normal,
            "only a backend of the configuration can be chosen"
        );
        Ok(backend)
    }

    /// Reserve a connection on the backend of `cluster_id` that
    /// `sticky_session` names, if it can take one at `now`, falling back to
    /// [`Self::reserve_backend`] under the client's affinity `key`.
    ///
    /// A cookie naming a live backend wins over the key: the key only decides
    /// where a client without a usable cookie lands.
    pub fn reserve_sticky_backend(
        &mut self,
        cluster_id: &str,
        sticky_session: &str,
        key: Option<u64>,
        now: Instant,
    ) -> Result<Rc<RefCell<Backend>>, BackendError> {
        self.reserve_sticky_backend_excluding(cluster_id, sticky_session, key, now, &[])
    }

    /// [`Self::reserve_sticky_backend`], except that a cookie naming a backend
    /// in `exclude` is not followed: the request already failed to connect to
    /// it, so it goes to [`Self::reserve_backend_excluding`] instead
    /// (sozu-proxy/sozu#1800).
    pub fn reserve_sticky_backend_excluding(
        &mut self,
        cluster_id: &str,
        sticky_session: &str,
        key: Option<u64>,
        now: Instant,
        exclude: &[SocketAddr],
    ) -> Result<Rc<RefCell<Backend>>, BackendError> {
        let demand = Demand::Connection(RequestUnit::Request);
        let backend = self.choose(cluster_id, Some(sticky_session), key, now, exclude, demand)?;
        self.reserve_chosen(cluster_id, &backend)?;
        Ok(backend)
    }

    /// Choose by its policy a backend of `cluster_id` for `demand` at `now`, and
    /// publish the cluster's availability when nothing can be chosen.
    ///
    /// `sticky_at_cap` says the client's sticky backend was already skipped
    /// for being at its connection cap, so a pick here counts as a selection
    /// that skipped a full backend. A refusal because every usable backend is
    /// at its cap is answered as any empty selection is (HTTP `503`, TCP
    /// close) but is no health event: the backends stay available, so
    /// `record_cluster_availability` reports no outage.
    fn select_backend(
        &mut self,
        cluster_id: &str,
        key: Option<u64>,
        now: Instant,
        exclude: &[SocketAddr],
        demand: Demand<'_>,
        sticky_at_cap: bool,
    ) -> Result<Rc<RefCell<Backend>>, BackendError> {
        let cluster_backends = self
            .backends
            .get_mut(cluster_id)
            .ok_or(BackendError::NoBackendForCluster(cluster_id.to_owned()))?;

        if cluster_backends.backends.is_empty() {
            // Drop the &mut BackendList borrow before the &self helper call.
            // `total == 0` falls into the "never report AllDown" branch in
            // record_cluster_availability, so this just publishes the (0, 0)
            // gauges.
            let _ = cluster_backends;
            self.record_cluster_availability(cluster_id);
            return Err(BackendError::NoBackendForCluster(cluster_id.to_owned()));
        }
        // Past the empty guard there is at least one backend to pick from.
        debug_assert!(
            !cluster_backends.backends.is_empty(),
            "selection runs only on a non-empty backend list"
        );

        let (picked, outcome, capacity) = cluster_backends.select_for(key, now, exclude, demand);
        let capacity = match capacity {
            CapacityOutcome::Unconstrained if sticky_at_cap => CapacityOutcome::SkippedFull,
            capacity => capacity,
        };
        record_shard_outcome(cluster_id, outcome, picked.is_some());
        record_capacity_outcome(cluster_id, capacity, picked.is_some());
        cluster_backends.latch_all_full_warning(cluster_id, capacity, picked.is_some());
        // A request that finds an open connection reserves none, and is the first to
        // tell that an outage is over. Otherwise it has nothing new to tell.
        let ends_outage = matches!(demand, Demand::Request(_))
            && cluster_backends.availability.get() == ClusterAvailability::AllDown;
        match picked {
            Some(backend) => {
                if ends_outage {
                    self.record_cluster_availability(cluster_id);
                }
                Ok(backend)
            }
            None => {
                // Drop the &mut BackendList before the &self helper call.
                // The helper observes (available=0, total>0) and emits the
                // Available -> AllDown transition (log + counter + Event)
                // exactly once per regime entry. Subsequent calls in the
                // same AllDown regime are no-ops.
                let _ = cluster_backends;
                self.record_cluster_availability(cluster_id);
                Err(BackendError::NoBackendForCluster(cluster_id.to_owned()))
            }
        }
    }

    /// Select a backend for `cluster_id`, optionally pinned by an affinity
    /// `key`, and return its `(backend_id, address)` **without** opening any
    /// connection.
    ///
    /// This is the UDP datapath's selection entry point. Unlike
    /// [`backend_from_cluster_id`](Self::backend_from_cluster_id) — which is
    /// TCP-specific because it calls `Backend::try_connect` and hands back a
    /// `TcpStream` — UDP owns its own per-flow connected `UdpSocket` (created in
    /// the shell via `socket::udp_connect`), so all the map needs to surface is
    /// the chosen endpoint identity. `key` is `Some(flow_hash)` so HRW/Maglev
    /// keep a client flow pinned to one backend; `None` behaves like the legacy
    /// round-robin selection. A policy that reads a load metric counts in
    /// [`RequestUnit::Flow`]: the flows open on each backend, which the caller
    /// keeps up to date (`Backend::open_flow`, `Backend::close_flow`).
    /// Fail-open (all-unhealthy ⇒ LB over the full set)
    /// is inherited from [`BackendList::next_available_backend_with_key`], and
    /// so is its absence on a cluster whose `fail_open` resolves to `false`
    /// (`Cluster::effective_fail_open`, `crates/command/src/proto/mod.rs`): the flow
    /// is then not admitted.
    pub fn backend_from_cluster_id_with_key(
        &mut self,
        cluster_id: &str,
        key: Option<u64>,
        now: Instant,
    ) -> Result<(String, SocketAddr), BackendError> {
        let cluster_backends = self
            .backends
            .get_mut(cluster_id)
            .ok_or(BackendError::NoBackendForCluster(cluster_id.to_owned()))?;

        if cluster_backends.backends.is_empty() {
            let _ = cluster_backends;
            self.record_cluster_availability(cluster_id);
            return Err(BackendError::NoBackendForCluster(cluster_id.to_owned()));
        }
        debug_assert!(
            !cluster_backends.backends.is_empty(),
            "keyed selection runs only on a non-empty backend list"
        );

        let (picked, outcome, _capacity) =
            cluster_backends.select_with_key_excluding(key, now, &[], RequestUnit::Flow);
        record_shard_outcome(cluster_id, outcome, picked.is_some());
        let next_backend = match picked {
            Some(nb) => nb,
            None => {
                let _ = cluster_backends;
                self.record_cluster_availability(cluster_id);
                return Err(BackendError::NoBackendForCluster(cluster_id.to_owned()));
            }
        };

        let (backend_id, address) = {
            let borrowed = next_backend.borrow();
            (borrowed.backend_id.to_owned(), borrowed.address)
        };
        // The keyed selection returns a live member of the cluster — the
        // surfaced identity (id, address) belongs to a registered backend.
        debug_assert!(
            cluster_backends.has_backend(&address),
            "keyed selection must return a backend in the cluster's live set"
        );
        Ok((backend_id, address))
    }

    pub fn set_load_balancing_policy_for_cluster(
        &mut self,
        cluster_id: &str,
        lb_algo: LoadBalancingAlgorithms,
        metric: Option<LoadMetric>,
    ) {
        // The cluster can be created before the backends were registered because of the async config messages.
        // So when we set the load balancing policy, we have to create the backend list if if it doesn't exist yet.
        let seed = self.rng.next_u64();
        let cluster_backends = self.get_or_create_backend_list_for_cluster(cluster_id);
        cluster_backends.set_load_balancing_policy(lb_algo, metric, seed);
    }

    /// Set the default per-backend connection cap of `cluster_id`
    /// (sozu-proxy/sozu#1984), creating its backend list if the cluster's
    /// backends have not arrived yet, as
    /// [`Self::set_load_balancing_policy_for_cluster`] does.
    pub fn set_max_connections_per_backend_for_cluster(
        &mut self,
        cluster_id: &str,
        max_connections_per_backend: Option<u32>,
    ) {
        self.get_or_create_backend_list_for_cluster(cluster_id)
            .set_max_connections_per_backend(max_connections_per_backend);
    }

    /// Set or clear the shuffle sharding of `cluster_id`, creating its
    /// backend list if the cluster's backends have not arrived yet, as
    /// [`Self::set_load_balancing_policy_for_cluster`] does.
    pub fn set_shuffle_sharding_for_cluster(
        &mut self,
        cluster_id: &str,
        shuffle_sharding: Option<ShuffleSharding>,
    ) {
        self.get_or_create_backend_list_for_cluster(cluster_id)
            .set_shuffle_sharding(shuffle_sharding);
    }

    /// Set whether `cluster_id` fails open when no backend can take a
    /// connection (sozu-proxy/sozu#1986), creating its backend list if the
    /// cluster's backends have not arrived yet, as
    /// [`Self::set_shuffle_sharding_for_cluster`] does. See
    /// [`BackendList::set_fail_open`].
    pub fn set_fail_open_for_cluster(&mut self, cluster_id: &str, fail_open: bool) {
        self.get_or_create_backend_list_for_cluster(cluster_id)
            .set_fail_open(fail_open);
    }

    /// Apply `passive` to `cluster_id` and to every backend it holds,
    /// creating its backend list if the cluster's backends have not arrived
    /// yet, as [`Self::set_load_balancing_policy_for_cluster`] does. A backend
    /// the change takes down or brings back is logged and published, and the
    /// cluster's availability is re-evaluated.
    pub fn set_passive_detection_for_cluster(
        &mut self,
        cluster_id: &str,
        passive: PassiveDetection,
    ) {
        let list = self.get_or_create_backend_list_for_cluster(cluster_id);
        if list.passive == passive {
            debug_assert!(
                list.backends
                    .iter()
                    .all(|backend| backend.borrow().passive == passive),
                "every backend follows its list's passive detection"
            );
            return;
        }
        list.passive = passive;
        let mut moved = false;
        for backend in &list.backends {
            let mut backend = backend.borrow_mut();
            let transition = backend.set_passive_detection(passive);
            if transition != PassiveTransition::Unchanged {
                moved = true;
                log_passive_transition(
                    transition,
                    cluster_id,
                    &backend.backend_id,
                    backend.address,
                );
                publish_passive_outcome(transition.into(), Some(cluster_id), &backend, None);
            }
        }
        debug_assert!(
            self.backends.get(cluster_id).is_some_and(|list| list
                .backends
                .iter()
                .all(|backend| backend.borrow().passive == passive)),
            "set_passive_detection_for_cluster must reach every backend"
        );
        if moved {
            self.record_cluster_availability(cluster_id);
        }
    }

    pub fn get_or_create_backend_list_for_cluster(&mut self, cluster_id: &str) -> &mut BackendList {
        let rng = &mut self.rng;
        self.backends
            .entry(cluster_id.into())
            .or_insert_with(|| BackendList::with_seed(rng.next_u64()))
    }
}

/// The worker's backend registry, seen by the UDP core as a selection view.
///
/// `UdpManager` selects inside the core now (#1340, Question 6) and reaches
/// the registry only through this, for the duration of one admission. It
/// delegates to [`BackendMap::backend_from_cluster_id_with_key`], the
/// connection-free selection entry point — the UDP datapath owns its own
/// per-flow `UdpSocket`, so all the map has to surface is the chosen
/// endpoint's identity.
impl crate::protocol::udp::BackendSource for BackendMap {
    fn select(
        &mut self,
        cluster: &str,
        key: Option<u64>,
        now: Instant,
    ) -> Option<(crate::protocol::udp::BackendId, SocketAddr)> {
        self.backend_from_cluster_id_with_key(cluster, key, now)
            .ok()
    }
}

#[derive(Debug)]
pub struct BackendList {
    /// The cluster's backends, in registration order. Crate-private: the
    /// sibling state (`sibling_ring`, `shard_representative`,
    /// `shares_address`) and the policy table are derived from it and
    /// refreshed only by [`Self::add_backend`] and [`Self::remove_backend`],
    /// so a direct push or removal would leave them stale. Read it through
    /// [`Self::backends`].
    pub(crate) backends: Vec<Rc<RefCell<Backend>>>,
    pub next_id: u32,
    /// The cluster's selection policy. Crate-private: a Maglev policy keeps
    /// a lookup table built from `backends`, and only
    /// [`Self::set_load_balancing_policy`] seeds it when the policy is
    /// installed, so a direct assignment would leave the table empty or
    /// stale.
    pub(crate) load_balancing: Box<dyn LoadBalancingAlgorithm>,
    /// Latches the fail-open `warn!`. Set to `true` when fail-open routing
    /// emits its entry warning so subsequent routing decisions in the same
    /// regime stay quiet; reset to `false` when a healthy backend is
    /// available again, so the regime-exit transition is logged exactly once.
    /// Without this latch the warning fired per request, which under a
    /// universal outage (the exact scenario fail-open targets) is also the
    /// highest request-rate scenario — log volume would become catastrophic.
    fail_open_warned: bool,
    /// Whether the cluster fails open (sozu-proxy/sozu#1986): when no backend
    /// can take a connection, `true` routes to the `Normal` backends whose
    /// retry policy allows a try, health ignored, and `false` selects
    /// nothing. `true` until [`Self::set_fail_open`] says otherwise, which
    /// `Worker::add_cluster` (`crates/proto/src/server.rs`) does on every `AddCluster`
    /// from `Cluster::effective_fail_open` (`crates/command/src/proto/mod.rs`).
    fail_open: bool,
    /// Latches the fail-closed `warn!` as `fail_open_warned` latches the
    /// fail-open one: set on the first refusal of an episode, cleared by the
    /// first selection that finds a backend able to take a connection.
    fail_closed_warned: bool,
    /// Per-cluster availability latched by `BackendMap::record_cluster_availability`.
    /// `Cell` (not `RefCell`) because the receiver is `&self` and the
    /// state is `Copy`. Worker runtime is single-threaded, so a `Cell` is
    /// sound — no synchronisation needed.
    pub(crate) availability: Cell<ClusterAvailability>,
    /// Positions in `backends` of the current selection's candidates, refilled
    /// by `collect_candidates` on every selection and lent to the policy as a
    /// [`Candidates`] view. Reused rather than rebuilt: `add_backend` reserves
    /// room for every backend, so a selection never allocates and clones no
    /// `Rc` but the one it returns.
    candidates: Vec<usize>,
    /// The cluster's shuffle sharding, `None` when it is off
    /// (sozu-proxy/sozu#524). Set by [`Self::set_shuffle_sharding`].
    shuffle_sharding: Option<ShuffleSharding>,
    /// The cluster's passive failure detection, given to every backend
    /// [`Self::add_backend`] inserts. Set by
    /// [`BackendMap::set_passive_detection_for_cluster`], which also rewrites
    /// the backends already here.
    passive: PassiveDetection,
    /// Reused scratch for a keyed selection's shard: the HRW score of each
    /// primary backend and its position. Reserved in `add_backend` like
    /// `candidates`, so computing a shard never allocates.
    shard_scores: Vec<(f64, usize)>,
    /// The positions of the current selection's shard members, sorted.
    shard: Vec<usize>,
    /// Whether two backends of the list share an address. Recomputed by
    /// `refresh_siblings`, so a list without a shared address — the common
    /// case — skips `collapse_shared_addresses` entirely.
    shares_address: bool,
    /// Sibling ring: `sibling_ring[i]` is the next position whose backend
    /// shares the address of position `i`, cyclically through each address's
    /// ids in list order, and `i` itself for an address with one id. Lets a
    /// selection reach the siblings of an id without scanning the list.
    /// Recomputed by `refresh_siblings` on every mutation of the list or of
    /// a backend's configuration (`add_backend`, `remove_backend`).
    sibling_ring: Vec<usize>,
    /// Whether position `i` ranks for shuffle sharding: a primary backend no
    /// primary sibling outranks ([`outranks_at_address`]). A function of the
    /// configuration alone (address, weight, `backup`, list position), so it
    /// is precomputed by `refresh_siblings`.
    shard_representative: Vec<bool>,
    /// How many positions are `shard_representative`: the distinct primary
    /// addresses a shard size is computed from.
    shard_addresses: usize,
    /// Reused scratch `collapse_shared_addresses` filters the candidates
    /// into, reserved in `add_backend` like `candidates`.
    collapsed: Vec<usize>,
    /// The cluster's default connection cap, for every backend that sets no
    /// `max_connections` of its own (sozu-proxy/sozu#1984); `None` or `0` is
    /// unlimited. Set by [`Self::set_max_connections_per_backend`] on every
    /// `AddCluster`.
    max_connections_per_backend: Option<u32>,
    /// Latches the `warn!` a selection refused because every backend it could
    /// use is at its connection cap ([`CapacityOutcome::AllFull`]), as
    /// `fail_open_warned` latches the fail-open one: set when the refusal is
    /// first logged, cleared, with one `info!`, by the next selection that
    /// finds a backend. The refusal is counted on every request, the log line
    /// once per episode.
    all_full_warned: bool,
}

/// Whether an HTTP/2 connection that the session of a request holds to this
/// backend has room for one more stream.
pub type HasStreamRoom<'a> = &'a dyn Fn(&Rc<RefCell<Backend>>) -> bool;

/// What a selection serves: the unit its policy counts in, and the room that a
/// backend needs to be a candidate.
#[derive(Clone, Copy)]
pub(crate) enum Demand<'a> {
    /// A connection to open, counted in this unit. The backend is below its
    /// cap ([`Backend::has_connection_room`]).
    Connection(RequestUnit),
    /// An HTTP request, which can also go on a connection already open: one
    /// at rest ([`Backend::has_request_room`]), or an HTTP/2 one of its own
    /// session, which is asked about only at the cap.
    Request(HasStreamRoom<'a>),
}

impl Demand<'_> {
    /// What the policy counts as one request.
    fn unit(self) -> RequestUnit {
        match self {
            Demand::Connection(unit) => unit,
            Demand::Request(_) => RequestUnit::Request,
        }
    }

    /// Whether `backend` has the room this demand needs, in a cluster whose
    /// default cap is `cluster_default`.
    fn has_room(self, backend: &Rc<RefCell<Backend>>, cluster_default: Option<u32>) -> bool {
        let room = match self {
            Demand::Connection(_) => backend.borrow().has_connection_room(cluster_default),
            Demand::Request(has_stream_room) => {
                // Not in the operand of `||`, which would hold the borrow
                // while the session is asked.
                let has_request_room = backend.borrow().has_request_room(cluster_default);
                has_request_room || has_stream_room(backend)
            }
        };
        debug_assert!(
            room || !backend.borrow().has_connection_room(cluster_default),
            "a backend below its cap has room for whatever is asked"
        );
        room
    }
}

/// How backend connection caps shaped one selection (sozu-proxy/sozu#1984),
/// for the caller that knows the cluster to count it under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CapacityOutcome {
    /// No backend the selection weighed was at its cap.
    Unconstrained,
    /// At least one backend the selection would have weighed was at its cap
    /// and was left out; another one was selected.
    SkippedFull,
    /// Every backend the selection could use was healthy enough to take a
    /// connection but at its cap: nothing was selected. Not a health event.
    AllFull,
}

/// How shuffle sharding shaped one selection, for the caller that knows the
/// cluster to count it under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShardOutcome {
    /// Sharding is off, inactive below `shard_min_backends`, or the request
    /// had no key: the whole cluster was eligible.
    Unsharded,
    /// The selection stayed inside the client's shard.
    InShard,
    /// No member of the shard could take a connection and `FALLBACK`
    /// selected over the rest of the cluster.
    SpilledOver,
    /// No member of the shard could take a connection and `STRICT` selected
    /// nothing.
    Exhausted,
}

impl Default for BackendList {
    fn default() -> Self {
        Self::new()
    }
}

impl BackendList {
    /// An empty list whose default `Random` policy is seeded as [`BackendMap::new`].
    pub fn new() -> BackendList {
        Self::with_seed(clock::entropy().next_u64())
    }

    /// An empty list whose default `Random` policy is seeded with `seed`.
    ///
    /// [`BackendMap`] builds every list it holds this way, from its own
    /// generator, so a seeded map seeds every cluster (#1684).
    pub fn with_seed(seed: u64) -> BackendList {
        BackendList {
            backends: Vec::new(),
            next_id: 0,
            load_balancing: Box::new(Random::with_seed(seed)),
            fail_open_warned: false,
            fail_open: true,
            fail_closed_warned: false,
            availability: Cell::new(ClusterAvailability::Available),
            candidates: Vec::new(),
            shuffle_sharding: None,
            passive: PassiveDetection::default(),
            shard_scores: Vec::new(),
            shard: Vec::new(),
            shares_address: false,
            sibling_ring: Vec::new(),
            shard_representative: Vec::new(),
            shard_addresses: 0,
            collapsed: Vec::new(),
            max_connections_per_backend: None,
            all_full_warned: false,
        }
    }

    /// The cluster's backends, in registration order.
    ///
    /// Read-only: the list is mutated only through [`Self::add_backend`] and
    /// [`Self::remove_backend`], which refresh the sibling state and the
    /// policy table derived from it. Code outside this crate cannot reach
    /// the field itself:
    ///
    /// ```
    /// use std::{cell::RefCell, rc::Rc};
    ///
    /// use sozu_proto::backends::{Backend, BackendList};
    ///
    /// let mut list = BackendList::with_seed(1);
    /// let backend = Backend::new("b1", "127.0.0.1:8080".parse().unwrap(), None, None, None);
    /// list.add_backend(backend);
    /// let backends: &[Rc<RefCell<Backend>>] = list.backends();
    /// assert_eq!(backends.len(), 1);
    /// ```
    ///
    /// ```compile_fail,E0616
    /// use std::{cell::RefCell, rc::Rc};
    ///
    /// use sozu_proto::backends::{Backend, BackendList};
    ///
    /// let mut list = BackendList::with_seed(1);
    /// let backend = Backend::new("b1", "127.0.0.1:8080".parse().unwrap(), None, None, None);
    /// list.backends.push(Rc::new(RefCell::new(backend)));
    /// ```
    pub fn backends(&self) -> &[Rc<RefCell<Backend>>] {
        &self.backends
    }

    /// Count `(available, total)` for this cluster. Delegates to
    /// `Backend::is_available` so the per-cluster aggregate and the
    /// per-backend `backend.available` gauge stay in lock-step.
    pub(crate) fn evaluate_availability(&self) -> (usize, usize) {
        let total = self.backends.len();
        let available = self
            .backends
            .iter()
            .filter(|b| b.borrow().is_available())
            .count();
        // The available count is a filtered subset of the total, so it can
        // never exceed it, and `total` mirrors the backend vector length.
        debug_assert!(
            available <= total,
            "available ({available}) cannot exceed total ({total})"
        );
        debug_assert_eq!(total, self.backends.len(), "total must equal backend count");
        (available, total)
    }

    /// Publish the `health_check.healthy_backends` gauge of this cluster, `0`
    /// included: it is the documented signal by which a dashboard sees that
    /// every backend is down. An empty cluster publishes nothing.
    ///
    /// Returns `(healthy, total)`.
    pub(crate) fn publish_healthy_backends(&self, cluster_id: &str) -> (usize, usize) {
        let total = self.backends.len();
        let healthy = self
            .backends
            .iter()
            .filter(|b| b.borrow().health.is_healthy())
            .count();
        // Gauge pairing: the healthy count is a subset of the total, so the
        // emitted gauge can never exceed the cluster size (it is a usize, but
        // a gauge above `total` would be an accounting bug, not rounding).
        debug_assert!(
            healthy <= total,
            "healthy backend count ({healthy}) must not exceed total ({total})"
        );
        if total > 0 {
            gauge!(
                names::health_check::HEALTHY_BACKENDS,
                healthy,
                Some(cluster_id),
                None
            );
        }
        (healthy, total)
    }

    /// Full invariant sweep over the backend list. Called as a `debug_assert!`
    /// postcondition by every mutating method so any cross-field corruption
    /// (duplicate addresses, a `next_id` that underflowed below the registered
    /// count) surfaces immediately under test/fuzz.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        // `next_id` is a monotonically incremented registration counter: it is
        // bumped once per *newly inserted* backend (never decremented, even on
        // removal), so it is always at least the current live count.
        debug_assert!(
            self.next_id as usize >= self.backends.len(),
            "next_id ({}) must be >= live backend count ({})",
            self.next_id,
            self.backends.len()
        );
        // The precomputed sibling state gates and drives every selection: a
        // stale value would silently hand a policy one candidate per id
        // again, or rank a wrong representative. Check it in `O(n)` plus the
        // rings' lengths, so the sweep stays affordable on large lists.
        let n = self.backends.len();
        debug_assert_eq!(self.sibling_ring.len(), n, "one ring slot per backend");
        debug_assert_eq!(self.shard_representative.len(), n);
        // A permutation whose links join ids of one address...
        let mut targeted = vec![false; n];
        for (index, &next) in self.sibling_ring.iter().enumerate() {
            debug_assert!(!targeted[next], "the sibling ring is a permutation");
            targeted[next] = true;
            debug_assert_eq!(
                self.backends[next].borrow().address,
                self.backends[index].borrow().address,
                "a sibling ring links only ids of one address"
            );
        }
        // ...with exactly one cycle per address: every id of an address
        // reaches the same cycle leader, the cycle's smallest position.
        let mut leaders: HashMap<SocketAddr, usize> = HashMap::new();
        for index in 0..n {
            let mut leader = index;
            let mut next = self.sibling_ring[index];
            while next != index {
                leader = leader.min(next);
                next = self.sibling_ring[next];
            }
            let address = self.backends[index].borrow().address;
            debug_assert_eq!(
                *leaders.entry(address).or_insert(leader),
                leader,
                "an address has one sibling ring"
            );
            let backend = self.backends[index].borrow();
            let mut represents = !backend.backup;
            let mut sibling = self.sibling_ring[index];
            while sibling != index {
                let other = self.backends[sibling].borrow();
                represents &=
                    other.backup || !outranks_at_address(&other, sibling, &backend, index);
                sibling = self.sibling_ring[sibling];
            }
            debug_assert_eq!(
                self.shard_representative[index], represents,
                "shard_representative must match the configuration"
            );
        }
        debug_assert_eq!(
            self.shares_address,
            leaders.len() < n,
            "shares_address must match the backend list"
        );
        debug_assert_eq!(
            self.shard_addresses,
            self.shard_representative.iter().filter(|r| **r).count()
        );
        // `(backend_id, address)` is the identity `remove_backend` keys on; two
        // live backends may legitimately share an address (A/B variant) but
        // must then differ by `backend_id`. The pair is therefore unique
        // across the live set.
        for (i, a) in self.backends.iter().enumerate() {
            let a = a.borrow();
            for b in self.backends.iter().skip(i + 1) {
                let b = b.borrow();
                debug_assert!(
                    a.address != b.address || a.backend_id != b.backend_id,
                    "duplicate (address, backend_id) in the live set: {:?} / {}",
                    a.address,
                    a.backend_id
                );
            }
        }
    }

    /// A list holding `backend_vec`, its default policy seeded with `seed`.
    pub fn import_configuration_state(
        backend_vec: &[sozu_command_lib::response::Backend],
        seed: u64,
    ) -> BackendList {
        let mut list = BackendList::with_seed(seed);
        for backend in backend_vec {
            let backend = Backend::new(
                &backend.backend_id,
                backend.address,
                backend.sticky_id.clone(),
                backend.load_balancing_parameters,
                backend.backup,
            )
            .with_unix_path(backend.unix_path.clone())
            .with_max_connections(backend.max_connections);
            list.add_backend(backend);
        }

        list
    }

    pub fn add_backend(&mut self, backend: Backend) {
        let address = backend.address;
        let len_before = self.backends.len();
        let next_id_before = self.next_id;
        let existed = self.backends.iter().any(|b| {
            b.borrow().address == backend.address && b.borrow().backend_id == backend.backend_id
        });
        match self.backends.iter_mut().find(|b| {
            b.borrow().address == backend.address && b.borrow().backend_id == backend.backend_id
        }) {
            None => {
                let mut backend = backend;
                // A fresh backend has counted nothing, so taking the cluster's
                // detection moves nothing; a caller that built it with a
                // policy of its own keeps that count, clamped to the limit.
                let transition = backend.set_passive_detection(self.passive);
                debug_assert!(
                    transition == PassiveTransition::Unchanged
                        || backend.retry_policy.current_tries() > 0,
                    "only a backend that already counted failures can move on insertion"
                );
                let backend = Rc::new(RefCell::new(backend));
                self.backends.push(backend);
                self.next_id += 1;
            }
            // the backend already exists, update the configuration while
            // keeping connection retry state
            Some(old_backend) => {
                let mut b = old_backend.borrow_mut();
                b.sticky_id.clone_from(&backend.sticky_id);
                b.load_balancing_parameters
                    .clone_from(&backend.load_balancing_parameters);
                b.backup = backend.backup;
                if b.unix_path != backend.unix_path {
                    b.unix_path.clone_from(&backend.unix_path);
                    b.dial_generation += 1;
                }
                // A lowered cap closes nothing: the backend takes no new
                // connection until enough of its open ones have closed.
                b.max_connections = backend.max_connections;
            }
        }
        // Insert grows the list by exactly one and bumps `next_id`; an update
        // in place leaves both untouched. The address is present either way.
        debug_assert_eq!(
            self.backends.len(),
            len_before + (!existed) as usize,
            "add_backend grows the list by one only on a genuine insert"
        );
        debug_assert_eq!(
            self.next_id,
            next_id_before + (!existed) as u32,
            "next_id advances by one only on a genuine insert"
        );
        debug_assert!(
            self.has_backend(&address),
            "add_backend must leave the backend present in the list"
        );
        // Refresh table-based policies (Maglev) and the running weights of
        // round robin off the datapath whenever the full backend set or a
        // weight changes. This is the ONLY place the table is rebuilt on
        // mutation; selection never rebuilds. The default `rebuild` is a
        // no-op for the stateless policies.
        self.load_balancing.rebuild(&self.backends);
        // Size the candidate buffer for the whole list here, on the control
        // plane, so no selection ever grows it.
        self.candidates.clear();
        self.candidates.reserve(self.backends.len());
        self.shard_scores.clear();
        self.shard_scores.reserve(self.backends.len());
        self.shard.clear();
        self.shard.reserve(self.backends.len());
        self.collapsed.clear();
        self.collapsed.reserve(self.backends.len());
        self.refresh_siblings();
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Recompute the sibling state — [`Self::shares_address`],
    /// [`Self::sibling_ring`], [`Self::shard_representative`] and
    /// [`Self::shard_addresses`] — from the backend list and its
    /// configuration. Control plane only: it allocates a map of the
    /// addresses, linear in the list length, plus, for each shared address
    /// of `g` ids, up to `g²` comparisons to rank them.
    fn refresh_siblings(&mut self) {
        let mut groups: HashMap<SocketAddr, Vec<usize>> = HashMap::new();
        for (index, backend) in self.backends.iter().enumerate() {
            groups
                .entry(backend.borrow().address)
                .or_default()
                .push(index);
        }
        self.sibling_ring.clear();
        self.sibling_ring.extend(0..self.backends.len());
        self.shares_address = false;
        for group in groups.values() {
            if group.len() > 1 {
                self.shares_address = true;
                for (rank, &index) in group.iter().enumerate() {
                    self.sibling_ring[index] = group[(rank + 1) % group.len()];
                }
            }
        }
        self.shard_representative.clear();
        for (index, backend) in self.backends.iter().enumerate() {
            let backend = backend.borrow();
            let mut represents = !backend.backup;
            let mut sibling = self.sibling_ring[index];
            while represents && sibling != index {
                let other = self.backends[sibling].borrow();
                represents = other.backup || !outranks_at_address(&other, sibling, &backend, index);
                sibling = self.sibling_ring[sibling];
            }
            self.shard_representative.push(represents);
        }
        self.shard_addresses = self.shard_representative.iter().filter(|r| **r).count();
    }

    /// Keep one candidate per address, its representative
    /// ([`outranks_at_address`]: the heaviest eligible id, the first in list
    /// order among equals), so every policy gives an address the share of
    /// one backend however many ids it carries (decided 2026-10-04). Runs on
    /// the candidates that passed the tier and shard filters, so a down or
    /// backing-off id never hides an eligible sibling. A filter: the
    /// candidates stay in list order, as `Candidates::new` requires.
    ///
    /// Free when no address is shared. Otherwise one pass over the
    /// candidates, where only an id with a sibling walks its address's ring
    /// (`sibling_ring`) and looks each sibling up among the candidates by
    /// binary search: linear in the `c` candidates plus, for each shared
    /// address of `g` ids, up to `g²` ring steps (about `g²/2` when the
    /// walks stop at the first outranking sibling), each with an
    /// `O(log c)` lookup — never a scan of the list per candidate.
    /// Allocates nothing (`collapsed` is reserved by `add_backend`).
    ///
    /// A list whose `backends` a caller grew or shrank directly, bypassing
    /// `add_backend`/`remove_backend`, has a ring of another length: the
    /// collapse is then skipped rather than indexing a stale ring.
    fn collapse_shared_addresses(&mut self) -> usize {
        if !self.shares_address || self.sibling_ring.len() != self.backends.len() {
            return self.candidates.len();
        }
        let backends = &self.backends;
        let candidates = &self.candidates;
        let ring = &self.sibling_ring;
        self.collapsed.clear();
        for &position in candidates {
            let mut outranked = false;
            let mut sibling = ring[position];
            if sibling != position {
                let backend = backends[position].borrow();
                while !outranked && sibling != position {
                    count_sibling_step();
                    outranked = candidates.binary_search(&sibling).is_ok()
                        && outranks_at_address(
                            &backends[sibling].borrow(),
                            sibling,
                            &backend,
                            position,
                        );
                    sibling = ring[sibling];
                }
            }
            if !outranked {
                self.collapsed.push(position);
            }
        }
        std::mem::swap(&mut self.candidates, &mut self.collapsed);
        // `collapsed` now holds the uncollapsed candidates: collapsing only
        // drops ids, and keeps one per address, so a non-empty set stays so.
        debug_assert!(
            self.candidates.len() <= self.collapsed.len(),
            "collapsing never adds a candidate"
        );
        debug_assert!(
            self.collapsed.is_empty() || !self.candidates.is_empty(),
            "every address keeps one candidate"
        );
        self.candidates.len()
    }

    /// Set or clear the cluster's shuffle sharding. Takes effect from the
    /// next selection.
    pub fn set_shuffle_sharding(&mut self, shuffle_sharding: Option<ShuffleSharding>) {
        self.shuffle_sharding = shuffle_sharding;
    }

    /// Set whether the cluster fails open when no backend can take a
    /// connection (sozu-proxy/sozu#1986). Takes effect from the next
    /// selection. A change clears both regime latches, so the next selection
    /// of a degraded episode logs its entry under the new setting rather than
    /// the exit of a regime it no longer runs.
    pub fn set_fail_open(&mut self, fail_open: bool) {
        if self.fail_open != fail_open {
            self.fail_open_warned = false;
            self.fail_closed_warned = false;
        }
        self.fail_open = fail_open;
        debug_assert_eq!(self.fail_open, fail_open, "the setting must be stored");
        debug_assert!(
            !(self.fail_open && self.fail_closed_warned),
            "a cluster that fails open has no fail-closed episode to log"
        );
    }

    /// Whether the cluster fails open, see [`Self::set_fail_open`].
    pub fn fail_open(&self) -> bool {
        self.fail_open
    }

    /// Set the cluster's default per-backend connection cap
    /// (sozu-proxy/sozu#1984): `None` or `Some(0)` leaves every backend
    /// without a cap of its own unlimited. Takes effect from the next
    /// selection, and closes no open connection.
    pub fn set_max_connections_per_backend(&mut self, max_connections_per_backend: Option<u32>) {
        if self.max_connections_per_backend != max_connections_per_backend {
            // A new cap starts a new episode: the next refusal logs again.
            self.all_full_warned = false;
        }
        self.max_connections_per_backend = max_connections_per_backend;
        debug_assert_eq!(
            self.max_connections_per_backend, max_connections_per_backend,
            "the cluster default must be the value just set"
        );
    }

    /// The cluster's default per-backend connection cap, see
    /// [`Self::set_max_connections_per_backend`].
    pub fn max_connections_per_backend(&self) -> Option<u32> {
        self.max_connections_per_backend
    }

    /// Log, once per episode, a refusal of `cluster_id` because every
    /// backend it could use is at its connection cap, and the first
    /// selection that finds a backend again. Counting is
    /// `record_capacity_outcome`'s; this only keeps the log volume bounded
    /// under saturation, the highest request rate a cluster sees.
    fn latch_all_full_warning(
        &mut self,
        cluster_id: &str,
        capacity: CapacityOutcome,
        picked: bool,
    ) {
        match (capacity, picked) {
            (CapacityOutcome::AllFull, _) if !self.all_full_warned => {
                warn!(
                    "cluster {}: every backend that can take a connection is at its \
                     max_connections, refusing new connections until one closes",
                    cluster_id
                );
                self.all_full_warned = true;
            }
            (_, true) if self.all_full_warned => {
                info!(
                    "cluster {}: a backend is below its max_connections again",
                    cluster_id
                );
                self.all_full_warned = false;
            }
            _ => {}
        }
        debug_assert!(
            capacity != CapacityOutcome::AllFull || self.all_full_warned,
            "an all-full refusal leaves the warning latched"
        );
        debug_assert!(
            !picked || !self.all_full_warned,
            "a selection that found a backend clears the latch"
        );
    }

    /// Drop from the candidates every backend whose connection cap leaves no
    /// room for `demand`, keeping the others in list order, and return how many
    /// remain. Sets `skipped_full` when it drops one. Allocation-free: a filter
    /// of the reused buffer.
    fn retain_candidates_with_room(
        &mut self,
        demand: Demand<'_>,
        skipped_full: &mut bool,
    ) -> usize {
        let before = self.candidates.len();
        let cluster_default = self.max_connections_per_backend;
        let backends = &self.backends;
        self.candidates
            .retain(|&index| demand.has_room(&backends[index], cluster_default));
        let after = self.candidates.len();
        *skipped_full |= after != before;
        debug_assert!(after <= before, "a filter never adds a candidate");
        debug_assert!(
            self.candidates
                .iter()
                .all(|&index| demand.has_room(&self.backends[index], cluster_default)),
            "no candidate left may be without room"
        );
        after
    }

    /// Whether the backend `sticky_session` names is one a selection would
    /// take at `now` but for its connection cap: it can open, is not in
    /// `exclude`, and is at its cap. Asked once [`Self::find_sticky_for`] did
    /// not return it, when the client falls back to an ordinary selection.
    fn sticky_at_cap(&self, sticky_session: &str, now: Instant, exclude: &[SocketAddr]) -> bool {
        let cluster_default = self.max_connections_per_backend;
        let at_cap = self.backends.iter().any(|backend| {
            let backend = backend.borrow();
            backend.sticky_cookie() == sticky_session
                && backend.can_open(now)
                && !exclude.contains(&backend.address)
                && !backend.has_connection_room(cluster_default)
        });
        debug_assert!(
            !at_cap
                || cluster_default.is_some()
                || self
                    .backends
                    .iter()
                    .any(|backend| { backend.borrow().max_connections.is_some_and(|cap| cap > 0) }),
            "a backend can only be at its cap when some cap is set"
        );
        at_cap
    }

    /// Fill `self.shard` with the positions of `key`'s shard, sorted, and
    /// say whether sharding applies to this selection at all.
    ///
    /// The shard is the top `k` of the HRW ranking of `key` over the
    /// **configured** primary addresses, healthy or not, with every primary
    /// id at those addresses (one address is one share, see
    /// `collapse_shared_addresses`): a backend going down
    /// must not pull another one into the shard, or a shard could never be
    /// exhausted and isolation would leak exactly when it matters. Ties are
    /// broken by list position so the shard is a function of the scores.
    /// Partitioning with `select_nth_unstable_by` is `O(N)`; each address's
    /// representative is precomputed (`shard_representative`), and a shared
    /// address brings its other ids in by walking its ring, so a shared
    /// address adds work only for its own ids. The buffers are reserved by
    /// `add_backend`, so this allocates nothing. If a caller grew or shrank
    /// the public `backends` directly, the precomputed state has another
    /// length and is ignored: every primary then ranks as its own address,
    /// as before shared addresses were collapsed, and nothing is indexed out
    /// of bounds.
    fn compute_shard(&mut self, key: Option<u64>) -> bool {
        let (Some(sharding), Some(key)) = (self.shuffle_sharding, key) else {
            return false;
        };
        // One address is one share: a shard counts and ranks primary
        // ADDRESSES, each scored through its representative primary id
        // (`outranks_at_address`), and takes in every primary id at the
        // addresses it selects, so the sibling of a down representative still
        // serves inside the shard. Without a shared address every primary is
        // its own representative.
        let backends = &self.backends;
        let shares_address = self.shares_address;
        let synced = self.shard_representative.len() == backends.len()
            && self.sibling_ring.len() == backends.len();
        let ring: &[usize] = if synced { &self.sibling_ring } else { &[] };
        // Size the shard before hashing anything, so a cluster below
        // `shard_min_backends` pays no walk and no hash.
        let primaries = if synced {
            self.shard_addresses
        } else {
            backends
                .iter()
                .filter(|backend| !backend.borrow().backup)
                .count()
        };
        let Some(k) = sharding.shard_size(primaries) else {
            return false;
        };
        self.shard_scores.clear();
        for (index, backend) in backends.iter().enumerate() {
            let represents = match self.shard_representative.get(index) {
                Some(&represents) if synced => represents,
                _ => !backend.borrow().backup,
            };
            if represents {
                self.shard_scores
                    .push((hrw_score(key, &backend.borrow()), index));
            }
        }
        debug_assert_eq!(
            self.shard_scores.len(),
            primaries,
            "one score per primary address"
        );
        let by_rank = |a: &(f64, usize), b: &(f64, usize)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
        if k < self.shard_scores.len() {
            self.shard_scores.select_nth_unstable_by(k - 1, by_rank);
        }
        self.shard.clear();
        for &(_, representative) in &self.shard_scores[..k] {
            self.shard.push(representative);
            let next = |position: usize| ring.get(position).copied().unwrap_or(representative);
            let mut sibling = next(representative);
            while sibling != representative {
                count_sibling_step();
                if !backends[sibling].borrow().backup {
                    self.shard.push(sibling);
                }
                sibling = next(sibling);
            }
        }
        self.shard.sort_unstable();
        debug_assert!(
            self.shard.len() >= k,
            "a shard holds every primary id of its k addresses"
        );
        debug_assert!(
            shares_address || self.shard.len() == k,
            "without a shared address a shard holds exactly k backends"
        );
        debug_assert!(
            self.shard
                .iter()
                .all(|&index| !self.backends[index].borrow().backup),
            "a shard holds primary backends only"
        );
        true
    }

    /// Keep only the candidates that belong to the current shard; the
    /// candidates stay in list order, as `Candidates::new` requires.
    fn retain_shard_candidates(&mut self) -> usize {
        let shard = &self.shard;
        self.candidates
            .retain(|index| shard.binary_search(index).is_ok());
        self.candidates.len()
    }

    /// Remove the backend identified by `(backend_id, backend_address)`, the
    /// identity `AddBackend` and `ConfigState` key backends on, and return
    /// whether it was present. Another id at the same address (A/B test,
    /// weighted variant) is a distinct backend and stays (#1821).
    pub fn remove_backend(&mut self, backend_id: &str, backend_address: &SocketAddr) -> bool {
        let len_before = self.backends.len();
        let mut removed = false;
        self.backends.retain(|backend| {
            let mut b = backend.borrow_mut();
            if b.backend_id == backend_id && &b.address == backend_address {
                removed = true;
                // A session may still hold this backend: retire it so none
                // of its pooled connections takes a new request.
                b.set_closing();
                false
            } else {
                true
            }
        });
        // The list holds each `(backend_id, address)` at most once, so it
        // shrinks by exactly one entry when the identity was present.
        debug_assert_eq!(
            self.backends.len(),
            len_before - removed as usize,
            "remove_backend must drop exactly the backend it reports"
        );
        debug_assert!(
            self.find_backend_by_identity(backend_id, backend_address)
                .is_none(),
            "remove_backend must evict the backend it names"
        );
        // Rebuild table-based policies (Maglev) and reset round robin's
        // running weights off the datapath after the set shrinks, only when
        // something was actually removed. No-op for the stateless policies.
        if removed {
            self.load_balancing.rebuild(&self.backends);
            self.refresh_siblings();
        }
        #[cfg(debug_assertions)]
        self.check_invariants();
        removed
    }

    /// The live backend identified by `(backend_id, backend_address)`.
    pub fn find_backend_by_identity(
        &self,
        backend_id: &str,
        backend_address: &SocketAddr,
    ) -> Option<&Rc<RefCell<Backend>>> {
        self.backends.iter().find(|backend| {
            let b = backend.borrow();
            b.backend_id == backend_id && b.address == *backend_address
        })
    }

    /// The live entry that is the `incarnation` a health probe captured when
    /// it launched, or `None` once that backend left the list: removed, or
    /// replaced by a backend re-added under the same id and address, which is
    /// a new incarnation. Comparing allocations is sound because the `Weak`
    /// keeps its allocation alive, so no later backend can reuse it (#1821).
    pub fn find_incarnation(
        &self,
        incarnation: &Weak<RefCell<Backend>>,
    ) -> Option<&Rc<RefCell<Backend>>> {
        self.backends
            .iter()
            .find(|backend| std::ptr::eq(Rc::as_ptr(backend), incarnation.as_ptr()))
    }

    pub fn has_backend(&self, backend_address: &SocketAddr) -> bool {
        self.backends
            .iter()
            .any(|backend| backend.borrow().address == *backend_address)
    }

    pub fn find_backend(
        &mut self,
        backend_address: &SocketAddr,
    ) -> Option<&mut Rc<RefCell<Backend>>> {
        self.backends
            .iter_mut()
            .find(|backend| backend.borrow().address == *backend_address)
    }

    /// The backend `sticky_session` names, if it can take a connection at
    /// `now`: it can open, and it is below its connection cap. A value that is
    /// the `sticky_id` of one backend and the backend id of another one names
    /// the first.
    pub fn find_sticky(
        &mut self,
        sticky_session: &str,
        now: Instant,
    ) -> Option<&mut Rc<RefCell<Backend>>> {
        let demand = Demand::Connection(RequestUnit::Request);
        self.find_sticky_for(sticky_session, now, demand)
    }

    /// [`Self::find_sticky`], for a backend that has room for `demand`.
    fn find_sticky_for(
        &mut self,
        sticky_session: &str,
        now: Instant,
        demand: Demand<'_>,
    ) -> Option<&mut Rc<RefCell<Backend>>> {
        let cluster_default = self.max_connections_per_backend;
        let position = |names: &dyn Fn(&Backend) -> bool| {
            self.backends
                .iter()
                .position(|backend| names(&backend.borrow()))
        };
        let named = position(&|backend| backend.sticky_id.as_deref() == Some(sticky_session))
            .or_else(|| position(&|backend| backend.sticky_cookie() == sticky_session))?;
        self.backends.get_mut(named).filter(|backend| {
            backend.borrow().can_open(now) && demand.has_room(backend, cluster_default)
        })
    }

    /// The backends of one tier that can take a connection now, cloned into
    /// a fresh `Vec`, whatever their connection cap. Selection does not call
    /// this: it walks the same predicate, `is_tier_candidate`, into a reused
    /// buffer instead, then drops the backends at their cap.
    pub fn available_backends(&mut self, backup: bool, now: Instant) -> Vec<Rc<RefCell<Backend>>> {
        self.backends
            .iter()
            .filter(|backend| is_tier_candidate(&backend.borrow(), backup, now))
            .map(Clone::clone)
            .collect()
    }

    /// Refill `candidates` with the position of every backend `keep` accepts,
    /// in list order, and return how many there are. Allocation-free once
    /// `add_backend` has reserved the buffer.
    fn collect_candidates(&mut self, keep: impl Fn(&Backend) -> bool) -> usize {
        self.candidates.clear();
        for (index, backend) in self.backends.iter().enumerate() {
            if keep(&backend.borrow()) {
                self.candidates.push(index);
            }
        }
        debug_assert!(
            self.candidates.len() <= self.backends.len(),
            "candidate set cannot be larger than the full backend list"
        );
        debug_assert!(
            self.candidates.windows(2).all(|pair| pair[0] < pair[1]),
            "candidate positions must follow list order"
        );
        self.candidates.len()
    }

    /// Pick the next available backend at `now`.
    pub fn next_available_backend(&mut self, now: Instant) -> Option<Rc<RefCell<Backend>>> {
        self.next_available_backend_with_key(None, now)
    }

    /// Pick the next available backend, optionally pinned by an affinity `key`.
    ///
    /// `key` is only consulted by consistent-hashing policies (HRW/Maglev);
    /// every other policy ignores it, so `next_available_backend_with_key(None)`
    /// is byte-for-byte the legacy behavior. The UDP datapath calls this with
    /// `Some(flow_hash)` to keep a client flow pinned to one backend; HTTP,
    /// HTTPS and TCP reach it through [`BackendMap::backend_from_cluster_id`]
    /// with the client affinity key of a cluster that uses HRW or Maglev.
    ///
    /// `now` is the instant the selection happens at: it decides which
    /// backends are out of their backoff window and how far each
    /// connection-time average has decayed, so the same `now` over the same
    /// state picks the same backend.
    pub fn next_available_backend_with_key(
        &mut self,
        key: Option<u64>,
        now: Instant,
    ) -> Option<Rc<RefCell<Backend>>> {
        self.select_with_key(key, now).0
    }

    /// [`Self::next_available_backend_with_key`], also saying how shuffle
    /// sharding shaped the selection, for [`BackendMap`] to count under the
    /// cluster's id.
    ///
    /// Tiers, in order: the primary backends that can open, then the backup
    /// backends, then fail-open over every backend whose retry policy allows
    /// a try. When the cluster shards and `key` is known, the primary tier is
    /// first narrowed to the client's shard. An exhausted shard then either
    /// spills over to the unsharded tiers (`FALLBACK`) or ends the selection
    /// empty (`STRICT`), except in the fail-open regime — no backend of the
    /// whole cluster can open — where `STRICT` fails open inside its shard
    /// only. A cluster set to `fail_open = false` ([`Self::set_fail_open`])
    /// has no fail-open tier at all, sharded or not: the regime ends the
    /// selection empty (sozu-proxy/sozu#1986).
    ///
    /// A backend at its connection cap (`Backend::has_connection_room`) is a
    /// candidate of no tier, shard or regime (sozu-proxy/sozu#1984). Capacity
    /// never moves a selection into the fail-open regime, which is decided by
    /// health alone: when every backend that can open is at its cap, the
    /// selection ends empty ([`CapacityOutcome::AllFull`]). The capacity
    /// outcome is dropped here; [`Self::select_with_key_excluding`] returns
    /// it.
    pub(crate) fn select_with_key(
        &mut self,
        key: Option<u64>,
        now: Instant,
    ) -> (Option<Rc<RefCell<Backend>>>, ShardOutcome) {
        let demand = Demand::Connection(RequestUnit::Request);
        let (picked, shard, _capacity) = self.select_tiers(key, now, &[], demand);
        (picked, shard)
    }

    /// [`Self::select_for`], for a connection to open, counted in `unit`.
    pub(crate) fn select_with_key_excluding(
        &mut self,
        key: Option<u64>,
        now: Instant,
        exclude: &[SocketAddr],
        unit: RequestUnit,
    ) -> (Option<Rc<RefCell<Backend>>>, ShardOutcome, CapacityOutcome) {
        self.select_for(key, now, exclude, Demand::Connection(unit))
    }

    /// [`Self::select_with_key`] for a request that already failed to connect
    /// to the backends at the addresses in `exclude` (sozu-proxy/sozu#1800),
    /// also saying how connection caps shaped the selection.
    ///
    /// Every policy picks from the candidate set this list builds, so leaving
    /// those backends out of it is what makes a retry skip them under round
    /// robin, random, least loaded, power of two, HRW and Maglev alike.
    ///
    /// The exclusion only narrows the healthy tiers, primary then backup. When
    /// it leaves both empty — every backend that can take a connection was
    /// already tried by this request — the selection runs again without it,
    /// exactly as [`Self::select_with_key`] would: the request retries a
    /// backend it already tried rather than failing, and the fail-open regime
    /// still decides when no backend can take a connection at all. A backend
    /// that failed is usually out of the healthy tiers already, its retry
    /// policy holding it in back-off; the exclusion matters when that back-off
    /// expires while the request is still retrying, which a connect timeout as
    /// long as the back-off makes routine.
    ///
    /// `demand` is what the selection serves: the room that a backend needs, and
    /// what one request is for the datapath selecting, since the policy reads
    /// `load_metric = "REQUESTS"` in that unit ([`RequestUnit`]).
    fn select_for(
        &mut self,
        key: Option<u64>,
        now: Instant,
        exclude: &[SocketAddr],
        demand: Demand<'_>,
    ) -> (Option<Rc<RefCell<Backend>>>, ShardOutcome, CapacityOutcome) {
        if !exclude.is_empty() {
            let selection = self.select_tiers(key, now, exclude, demand);
            if selection.0.is_some() {
                debug_assert!(
                    selection
                        .0
                        .as_ref()
                        .is_some_and(|backend| !exclude.contains(&backend.borrow().address)),
                    "an excluding selection must not return an excluded backend"
                );
                return selection;
            }
        }
        self.select_tiers(key, now, &[], demand)
    }

    /// The selection itself. A non-empty `exclude` removes those addresses
    /// from the healthy tiers and skips the fail-open regime, which
    /// [`Self::select_for`] reaches through a second call without exclusion.
    /// Such a call reports no capacity outcome when it selects nothing: the
    /// second call decides it. Both the healthy and the fail-open selection
    /// serve `demand`.
    fn select_tiers(
        &mut self,
        key: Option<u64>,
        now: Instant,
        exclude: &[SocketAddr],
        demand: Demand<'_>,
    ) -> (Option<Rc<RefCell<Backend>>>, ShardOutcome, CapacityOutcome) {
        let candidate = |backend: &Backend, backup: bool| {
            is_tier_candidate(backend, backup, now) && !exclude.contains(&backend.address)
        };
        let sharded = self.compute_shard(key);
        let strict = sharded
            && self
                .shuffle_sharding
                .is_some_and(|sharding| sharding.mode == ShardMode::Strict);
        let mut outcome = if sharded {
            ShardOutcome::InShard
        } else {
            ShardOutcome::Unsharded
        };
        // Whether a backend this selection would have weighed was left out
        // for being at its connection cap. Each tier is narrowed by health,
        // tier and shard first, and only then by capacity, so a full backend
        // still counts as one that can open wherever health decides: in the
        // strict shard's refusal below, and in the entry to fail-open.
        let mut skipped_full = false;

        let mut available = self.collect_candidates(|backend| candidate(backend, false));
        if sharded {
            // Primary backends able to take a connection, inside the shard
            // or not, at their cap or not: under `STRICT` they, and only
            // they, decide between refusing and failing open. Backups sit
            // outside every shard, so a healthy backup must not turn a
            // strict shard's fail-open into a refusal.
            let primaries_can_open = available != 0;
            let mut in_shard = self.retain_shard_candidates();
            if in_shard != 0 {
                in_shard = self.retain_candidates_with_room(demand, &mut skipped_full);
            }
            if in_shard != 0 {
                available = in_shard;
            } else if strict {
                if primaries_can_open {
                    // Primary backends outside the shard could serve, but
                    // strict isolation forbids them; or the shard's own
                    // healthy members are all at their cap.
                    return (
                        None,
                        ShardOutcome::Exhausted,
                        capacity_refusal(skipped_full),
                    );
                }
                // Fail-open regime of the primary tier: fall through with an
                // empty primary tier; the backup tier is skipped below for a
                // strict shard, and fail-open is narrowed to the shard.
                available = 0;
            } else {
                outcome = ShardOutcome::SpilledOver;
                available = self.collect_candidates(|backend| candidate(backend, false));
                if available != 0 {
                    available = self.retain_candidates_with_room(demand, &mut skipped_full);
                }
            }
        } else if available != 0 {
            available = self.retain_candidates_with_room(demand, &mut skipped_full);
        }

        if available == 0 && !strict {
            // Backups also take the overflow of primaries at their cap.
            available = self.collect_candidates(|backend| candidate(backend, true));
            if available != 0 {
                available = self.retain_candidates_with_room(demand, &mut skipped_full);
            }
        }

        if available != 0 {
            // Healthy regime: log the fail-open exit transition exactly once.
            if self.fail_open_warned {
                info!(
                    "fail-open: cluster recovered, {} backends now healthy",
                    available
                );
                self.fail_open_warned = false;
            }
            if self.fail_closed_warned {
                info!(
                    "fail-closed: cluster recovered, {} backends now healthy",
                    available
                );
                self.fail_closed_warned = false;
            }
            self.collapse_shared_addresses();
            let picked = self.load_balancing.next_available_backend(
                key,
                Candidates::with_siblings(
                    &self.backends,
                    &self.candidates,
                    &self.sibling_ring,
                    now,
                )
                .counted_in(demand.unit()),
            );
            debug_assert!(
                picked.as_ref().is_none_or(|b| {
                    let addr = b.borrow().address;
                    self.backends.iter().any(|x| x.borrow().address == addr)
                }),
                "selection must return a backend present in the live list"
            );
            debug_assert!(
                outcome != ShardOutcome::InShard
                    || picked.as_ref().is_none_or(|b| {
                        let addr = b.borrow().address;
                        self.shard
                            .iter()
                            .any(|&index| self.backends[index].borrow().address == addr)
                    }),
                "an in-shard selection must return a member of the shard"
            );
            debug_assert!(
                picked
                    .as_ref()
                    .is_none_or(|b| demand.has_room(b, self.max_connections_per_backend)),
                "selection must never return a backend without room"
            );
            let outcome = self.settle_spill_outcome(outcome, picked.as_ref());
            return (picked, outcome, capacity_pick(skipped_full));
        }

        // Fail-open: when no backend passes the full `can_open()` gate,
        // route to backends that are administratively `Normal` AND whose
        // retry policy reports `OKAY` (i.e., not currently in
        // exponential-backoff). This prevents a shared dependency outage
        // (e.g., database) from making the entire cluster unavailable while
        // still respecting the per-backend back-off window — hammering a
        // backend at line rate during its back-off would defeat the back-off
        // itself. Ref: Amazon "Implementing Health Checks".
        //
        // An excluding selection stops before this regime: it is decided by
        // the second, unexcluding call `select_for` makes. A
        // cluster with `fail_open = false` refuses below instead of routing.
        //
        // A backend passive detection marked down (`on_error = mark_down`,
        // sozu-proxy/sozu#1985) is a candidate here like any other: its
        // `can_open` is false, but fail-open is the last resort and ignores
        // health, unless the cluster sets `fail_open = false`.
        if !exclude.is_empty() {
            return (None, outcome, CapacityOutcome::Unconstrained);
        }
        if skipped_full {
            // Backends that can open exist, every one at its cap: the cluster
            // is busy, not down. Failing open would send the overflow to the
            // backends health checks took out, so refuse instead.
            debug_assert!(
                self.backends.iter().any(|b| {
                    b.borrow().can_open(now)
                        && !demand.has_room(b, self.max_connections_per_backend)
                }),
                "an all-full refusal needs a backend that can open but is at its cap"
            );
            return (None, outcome, CapacityOutcome::AllFull);
        }
        let mut available = self.collect_candidates(|backend| {
            backend.status == BackendStatus::Normal
                && matches!(
                    backend.retry_policy.can_try(now),
                    Some(retry::RetryAction::OKAY)
                )
        });
        if strict {
            // A strict shard fails open inside itself only.
            available = self.retain_shard_candidates();
            if available == 0 {
                return (
                    None,
                    ShardOutcome::Exhausted,
                    CapacityOutcome::Unconstrained,
                );
            }
        }
        if available != 0 {
            available = self.retain_candidates_with_room(demand, &mut skipped_full);
        }

        if available == 0 {
            let outcome = if strict {
                ShardOutcome::Exhausted
            } else {
                outcome
            };
            return (None, outcome, capacity_refusal(skipped_full));
        }

        // Fail-closed (sozu-proxy/sozu#1986): the operator declared the
        // health checks authoritative, so the backends fail-open would route
        // to are refused instead — HTTP answers 503, TCP closes, UDP admits
        // no flow. Counted only here, where fail-open would have picked one:
        // a regime with no `Normal` + `OKAY` backend refuses either way. Under
        // `STRICT` the refusal is the shard's too, so it reports `Exhausted`,
        // as an empty strict selection always does.
        if !self.fail_open {
            debug_assert!(
                exclude.is_empty(),
                "only the unexcluding selection reaches the fail-open regime"
            );
            debug_assert!(
                self.candidates
                    .iter()
                    .all(|&index| !self.backends[index].borrow().can_open(now)),
                "fail-closed refuses only backends that cannot take a connection"
            );
            if !self.fail_closed_warned {
                warn!(
                    "fail-closed: all backends unhealthy, refusing instead of routing to {} normal backends with retry-policy OKAY (fail_open = false)",
                    available
                );
                self.fail_closed_warned = true;
            }
            count!(names::backend::FAIL_CLOSED, 1);
            let refused = if strict {
                ShardOutcome::Exhausted
            } else {
                outcome
            };
            return (None, refused, CapacityOutcome::Unconstrained);
        }

        // Latched warning + per-decision counter: the warn! fires once on
        // regime entry; the counter is the operator-visible per-request
        // signal that does not drown logs under universal outage.
        if !self.fail_open_warned {
            warn!(
                "fail-open: all backends unhealthy, routing to {} normal backends with retry-policy OKAY",
                available
            );
            self.fail_open_warned = true;
        }
        count!(names::backend::FAIL_OPEN, 1);

        self.collapse_shared_addresses();
        let picked = self.load_balancing.next_available_backend(
            key,
            Candidates::with_siblings(&self.backends, &self.candidates, &self.sibling_ring, now)
                .counted_in(demand.unit()),
        );
        debug_assert!(
            picked
                .as_ref()
                .is_none_or(|b| demand.has_room(b, self.max_connections_per_backend)),
            "a fail-open selection must never return a backend without room"
        );
        let outcome = self.settle_spill_outcome(outcome, picked.as_ref());
        (picked, outcome, capacity_pick(skipped_full))
    }

    /// A `FALLBACK` selection that left its exhausted shard but whose pick is
    /// a shard member after all — fail-open over the whole cluster can land
    /// back in the shard — stayed in the shard, and is not a spill-over.
    fn settle_spill_outcome(
        &self,
        outcome: ShardOutcome,
        picked: Option<&Rc<RefCell<Backend>>>,
    ) -> ShardOutcome {
        match (outcome, picked) {
            (ShardOutcome::SpilledOver, Some(picked))
                if self
                    .shard
                    .iter()
                    .any(|&index| Rc::ptr_eq(&self.backends[index], picked)) =>
            {
                ShardOutcome::InShard
            }
            _ => outcome,
        }
    }

    /// Replace the cluster's policy. `seed` seeds the policies that draw at
    /// random, `Random` and `PowerOfTwo`; the others ignore it.
    ///
    /// This is the only way to change the policy: it builds the Maglev
    /// lookup table from the current backends when it installs `Maglev`.
    /// Code outside this crate cannot assign the field directly:
    ///
    /// ```
    /// use sozu_command_lib::proto::command::LoadBalancingAlgorithms;
    /// use sozu_proto::backends::{Backend, BackendList};
    ///
    /// let mut list = BackendList::with_seed(1);
    /// list.add_backend(Backend::new("b1", "127.0.0.1:8080".parse().unwrap(), None, None, None));
    /// list.set_load_balancing_policy(LoadBalancingAlgorithms::Maglev, None, 1);
    /// ```
    ///
    /// ```compile_fail,E0616
    /// use sozu_proto::{backends::BackendList, load_balancing::Maglev};
    ///
    /// let mut list = BackendList::with_seed(1);
    /// list.load_balancing = Box::new(Maglev::new());
    /// ```
    pub fn set_load_balancing_policy(
        &mut self,
        load_balancing_policy: LoadBalancingAlgorithms,
        metric: Option<LoadMetric>,
        seed: u64,
    ) {
        match load_balancing_policy {
            LoadBalancingAlgorithms::RoundRobin => {
                let mut round_robin = RoundRobin::new();
                // Size the running weights now, off the datapath, so no
                // selection allocates them.
                round_robin.rebuild(&self.backends);
                self.load_balancing = Box::new(round_robin)
            }
            LoadBalancingAlgorithms::Random => {
                self.load_balancing = Box::new(Random::with_seed(seed))
            }
            LoadBalancingAlgorithms::LeastLoaded => {
                let mut least_loaded = LeastLoaded::new(metric.unwrap_or(LoadMetric::Connections));
                // As above, for the running weights that share a tie.
                least_loaded.rebuild(&self.backends);
                self.load_balancing = Box::new(least_loaded)
            }
            LoadBalancingAlgorithms::PowerOfTwo => {
                self.load_balancing = Box::new(PowerOfTwo::with_seed(
                    seed,
                    metric.unwrap_or(LoadMetric::Connections),
                ))
            }
            // Affinity policies. They consult the client key every datapath
            // derives (UDP affinity key; HTTP/HTTPS/TCP source IP, header or
            // cookie); with `None` they fall back to round-robin.
            LoadBalancingAlgorithms::Hrw => {
                let mut rendezvous = Rendezvous::new();
                // Size the round-robin fallback's running weights now.
                rendezvous.rebuild(&self.backends);
                self.load_balancing = Box::new(rendezvous)
            }
            LoadBalancingAlgorithms::Maglev => {
                let mut maglev = Maglev::new();
                // Seed the lookup table from the currently-known backends so
                // selection is correct before the first control-plane rebuild,
                // and size the round-robin fallback's running weights.
                LoadBalancingAlgorithm::rebuild(&mut maglev, &self.backends);
                self.load_balancing = Box::new(maglev);
            }
        }
    }
}

/// Count what shuffle sharding did to one selection of `cluster_id`: a
/// spill-over that found a backend outside the shard, or a strict refusal.
/// A selection that stayed in its shard, or was not sharded, counts nothing.
fn record_shard_outcome(cluster_id: &str, outcome: ShardOutcome, picked: bool) {
    match outcome {
        ShardOutcome::SpilledOver if picked => {
            incr!(names::backend::SHARD_SPILLOVER, Some(cluster_id), None);
        }
        ShardOutcome::Exhausted => {
            debug_assert!(!picked, "a strict exhausted shard selects nothing");
            incr!(names::backend::SHARD_EXHAUSTED, Some(cluster_id), None);
        }
        ShardOutcome::Unsharded | ShardOutcome::InShard | ShardOutcome::SpilledOver => {}
    }
}

/// Whether `backend` is a candidate of the primary (`backup == false`) or the
/// backup tier: it belongs to that tier and can take a connection at `now`.
fn is_tier_candidate(backend: &Backend, backup: bool, now: Instant) -> bool {
    backend.backup == backup && backend.can_open(now)
}

/// The capacity outcome of a selection that picked a backend: whether a
/// backend at its cap was skipped on the way.
fn capacity_pick(skipped_full: bool) -> CapacityOutcome {
    if skipped_full {
        CapacityOutcome::SkippedFull
    } else {
        CapacityOutcome::Unconstrained
    }
}

/// The capacity outcome of a selection that picked nothing: every backend it
/// could use was at its cap when it skipped one, since a backend with room
/// would have been picked.
fn capacity_refusal(skipped_full: bool) -> CapacityOutcome {
    if skipped_full {
        CapacityOutcome::AllFull
    } else {
        CapacityOutcome::Unconstrained
    }
}

/// Count what connection caps did to one selection of `cluster_id`
/// (sozu-proxy/sozu#1984): a selection that skipped a backend at its cap and
/// found another one, or a refusal because every backend it could use was
/// at its cap. A selection no cap touched counts nothing.
fn record_capacity_outcome(cluster_id: &str, capacity: CapacityOutcome, picked: bool) {
    match capacity {
        CapacityOutcome::SkippedFull if picked => {
            incr!(
                names::backend::MAX_CONNECTIONS_SKIPPED,
                Some(cluster_id),
                None
            );
        }
        CapacityOutcome::AllFull => {
            debug_assert!(!picked, "an all-full selection selects nothing");
            incr!(
                names::backend::MAX_CONNECTIONS_EXHAUSTED,
                Some(cluster_id),
                None
            );
        }
        CapacityOutcome::Unconstrained | CapacityOutcome::SkippedFull => {}
    }
}

/// A network to dial on, for a test that waits for no event.
#[cfg(test)]
fn kernel() -> crate::network::MioNetwork {
    mio::Poll::new()
        .and_then(|poll| crate::network::MioNetwork::of(&poll))
        .expect("create a poll")
}

#[cfg(test)]
mod network_tests {
    use std::{
        io::{ErrorKind, Write},
        net::TcpListener,
        os::{fd::OwnedFd, unix::net::UnixListener},
    };

    use mio::{Events, Poll, event::Event};

    use super::*;
    use crate::{Interest, Token, network::MioNetwork, transport::Transport};

    /// The one event that comes, and nothing after it: none is repeated.
    fn one_event<T>(poll: &mut Poll, read: impl Fn(&Event) -> T) -> T {
        let mut events = Events::with_capacity(8);
        poll.poll(&mut events, Some(Duration::from_secs(5)))
            .expect("wait for an event");
        let seen: Vec<T> = events.iter().map(read).collect();
        assert!(silent(poll), "an event came twice");
        let [event] = seen
            .try_into()
            .unwrap_or_else(|seen: Vec<T>| panic!("{} events", seen.len()));
        event
    }

    fn silent(poll: &mut Poll) -> bool {
        let mut events = Events::with_capacity(8);
        poll.poll(&mut events, Some(Duration::from_millis(50)))
            .expect("wait for no event");
        events.is_empty()
    }

    /// To SEE THIS RED: in the implementation for `MioNetwork`, dial `address`
    /// whatever `unix_path` says, register for `Interest::READABLE` only, or make
    /// `deregister` do nothing.
    #[test]
    fn a_dialed_connection_tells_each_of_its_events_once() {
        let tcp = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let address = tcp.local_addr().expect("the address of the listener");
        let path = std::env::temp_dir().join(format!("sozu-network-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let unix = UnixListener::bind(&path).expect("bind a Unix listener");
        for (unix_path, listener) in [
            (None, tcp),
            (path.to_str(), TcpListener::from(OwnedFd::from(unix))),
        ] {
            let mut poll = Poll::new().expect("create a poll");
            let network = MioNetwork::of(&poll).expect("share the poll");
            let mut stream = network.dial(address, unix_path).expect("start to connect");
            let both = Interest::READABLE | Interest::WRITABLE;
            Network::register(&network, &mut stream, Token(7), both).expect("watch the connection");

            let connected = one_event(&mut poll, |event| {
                (Token(event.token().0), event.is_writable())
            });
            assert_eq!(connected, (Token(7), true), "{unix_path:?}");
            assert!(
                matches!(stream.connect_outcome(), Ok(true)),
                "{unix_path:?}"
            );

            // A Unix peer has no address for `TcpListener::accept` to return.
            let accepted = socket2::SockRef::from(&listener).accept();
            let (peer, _) = accepted.expect("the dial reached its listener");
            (&peer).write_all(b"x").expect("send a byte");
            let readable = one_event(&mut poll, |event| {
                (Token(event.token().0), event.is_readable())
            });
            assert_eq!(readable, (Token(7), true), "{unix_path:?}");

            Network::deregister(&network, &mut stream).expect("watch it no more");
            (&peer).write_all(b"y").expect("send another byte");
            assert!(
                silent(&mut poll),
                "{unix_path:?}: an event after deregister"
            );
        }
        std::fs::remove_file(&path).expect("remove the Unix listener");
    }

    #[test]
    fn a_refused_dial_tells_its_reason_after_an_event() {
        let mut poll = Poll::new().expect("create a poll");
        let network = MioNetwork::of(&poll).expect("share the poll");
        // The listener is gone at the end of this line, so its port refuses.
        let address = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("bind a loopback port");
        // `connect(2)` may also refuse on the spot: the dial itself tells it then.
        let mut stream = match network.dial(address, None) {
            Ok(stream) => stream,
            Err(error) => return assert_eq!(error.kind(), ErrorKind::ConnectionRefused),
        };
        let both = Interest::READABLE | Interest::WRITABLE;
        Network::register(&network, &mut stream, Token(3), both).expect("watch the connection");
        let ended = one_event(&mut poll, |event| {
            (Token(event.token().0), event.is_error())
        });
        assert_eq!(ended, (Token(3), true));
        assert_eq!(
            stream.connect_outcome().map_err(|error| error.kind()),
            Err(ErrorKind::ConnectionRefused)
        );
    }
}

#[cfg(test)]
mod backends_test {

    use std::{net::TcpListener, sync::mpsc::*, thread, time::SystemTime};

    use super::*;

    /// Start a TCP server that accepts connections, and return its address.
    ///
    /// The kernel picks the port (`:0`): a fixed port collides with any other
    /// process bound to it, including a concurrent `cargo test` of this crate,
    /// and fails the test with `AddrInUse` before it asserts anything.
    fn run_mock_tcp_server(stopper: Receiver<()>) -> SocketAddr {
        let mut run = true;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        thread::spawn(move || {
            while run {
                for _stream in listener.incoming() {
                    // accept connections
                    if let Ok(()) = stopper.try_recv() {
                        run = false;
                    }
                }
            }
        });
        addr
    }

    #[test]
    fn it_should_retrieve_a_backend_from_cluster_id_when_backends_have_been_recorded() {
        let mut backend_map = BackendMap::new();
        let cluster_id = "mycluster";

        let (sender, receiver) = channel();
        let backend_addr = run_mock_tcp_server(receiver);

        backend_map.add_backend(
            cluster_id,
            Backend::new(&format!("{cluster_id}-1"), backend_addr, None, None, None),
        );

        assert!(
            backend_map
                .backend_from_cluster_id(&kernel(), cluster_id, None, Instant::now())
                .is_ok()
        );
        sender.send(()).unwrap();
    }

    /// #1983, through the map's two entry points: on a `LEAST_LOADED` +
    /// `requests` cluster, the TCP proxy's `backend_from_cluster_id` compares
    /// connections, so sessions it dials rotate over every backend instead of
    /// all landing on the first, while the HTTP mux's `reserve_backend` still
    /// compares requests.
    ///
    /// Each backend is a bound listener nobody accepts on: the kernel
    /// completes the handshake into its backlog, which is all a non-blocking
    /// dial needs, and the map counts the connection at the dial.
    ///
    /// TO SEE THIS RED: pass `RequestUnit::Request` to `select_backend` in
    /// `BackendMap::backend_from_cluster_id`; every dial then lands on the
    /// first backend.
    #[test]
    fn a_tcp_dial_reads_requests_as_connections_and_an_http_reservation_does_not() {
        let listeners: Vec<TcpListener> = (0..3)
            .map(|_| TcpListener::bind("127.0.0.1:0").expect("bind a test backend"))
            .collect();
        let addresses: Vec<SocketAddr> = listeners
            .iter()
            .map(|listener| listener.local_addr().expect("a bound listener's address"))
            .collect();
        let mut backend_map = BackendMap::with_seed(1983);
        for (index, address) in addresses.iter().enumerate() {
            backend_map.add_backend(
                "tcp",
                Backend::new(&format!("tcp-{index}"), *address, None, None, None),
            );
        }
        backend_map.set_load_balancing_policy_for_cluster(
            "tcp",
            LoadBalancingAlgorithms::LeastLoaded,
            Some(LoadMetric::Requests),
        );
        let position = |backend: &Rc<RefCell<Backend>>| {
            let address = backend.borrow().address;
            addresses
                .iter()
                .position(|candidate| *candidate == address)
                .expect("the dialled backend is one of the cluster's")
        };

        let mut streams = Vec::new();
        let mut dialled = Vec::new();
        for _ in 0..6 {
            let (backend, stream) = backend_map
                .backend_from_cluster_id(&kernel(), "tcp", None, Instant::now())
                .expect("a cluster of reachable backends dials one");
            dialled.push(position(&backend));
            streams.push(stream);
        }
        assert_eq!(dialled, [0, 1, 2, 0, 1, 2]);
        let handles: Vec<Rc<RefCell<Backend>>> = backend_map.backends["tcp"].backends.clone();
        for handle in &handles {
            assert_eq!(handle.borrow().active_connections, 2);
            assert_eq!(handle.borrow().active_requests, 0);
        }

        // The first backend now carries the most connections but the fewest
        // requests: an HTTP reservation picks it, a TCP dial does not.
        handles[0].borrow_mut().active_connections += 5;
        handles[1].borrow_mut().active_requests = 1;
        handles[2].borrow_mut().active_requests = 1;
        let reserved = backend_map
            .reserve_backend("tcp", None, Instant::now())
            .expect("an HTTP reservation selects");
        assert_eq!(
            position(&reserved),
            0,
            "an HTTP selection compares requests"
        );
        let (dialled, _stream) = backend_map
            .backend_from_cluster_id(&kernel(), "tcp", None, Instant::now())
            .expect("a TCP dial selects");
        assert_eq!(position(&dialled), 1, "a TCP dial compares connections");
        drop(listeners);
    }

    /// A session keeps the `Rc` of a backend it dialled after the map drops
    /// it; the mux pool reads that handle's status to refuse reusing its
    /// connection, so removal must leave it `Closing`.
    #[test]
    fn removing_a_backend_or_its_cluster_marks_it_closing() {
        let mut backend_map = BackendMap::new();
        let first: SocketAddr = "127.0.0.1:9001".parse().unwrap();
        let second: SocketAddr = "127.0.0.1:9002".parse().unwrap();
        backend_map.add_backend("foo", Backend::new("foo-1", first, None, None, None));
        backend_map.add_backend("foo", Backend::new("foo-2", second, None, None, None));
        let held: Vec<Rc<RefCell<Backend>>> = backend_map.backends["foo"].backends.clone();

        assert!(backend_map.remove_backend("foo", "foo-1", &first));
        assert_eq!(held[0].borrow().status, BackendStatus::Closing);
        assert_eq!(held[1].borrow().status, BackendStatus::Normal);

        backend_map.remove_cluster("foo");
        assert_eq!(held[1].borrow().status, BackendStatus::Closing);

        // The same address added again is a new backend, not the retired one.
        backend_map.add_backend("foo", Backend::new("foo-2", second, None, None, None));
        let readded = &backend_map.backends["foo"].backends[0];
        assert!(!Rc::ptr_eq(readded, &held[1]));
        assert_eq!(readded.borrow().status, BackendStatus::Normal);
    }

    /// `AddBackend` admits two ids at one address; removing one of them must
    /// keep the other routable (#1821).
    #[test]
    fn removing_one_backend_id_keeps_its_same_address_sibling() {
        let mut backend_map = BackendMap::new();
        let shared: SocketAddr = "127.0.0.1:9003".parse().unwrap();
        backend_map.add_backend("foo", Backend::new("foo-a", shared, None, None, None));
        backend_map.add_backend("foo", Backend::new("foo-b", shared, None, None, None));
        let held: Vec<Rc<RefCell<Backend>>> = backend_map.backends["foo"].backends.clone();

        assert!(backend_map.remove_backend("foo", "foo-a", &shared));
        assert_eq!(held[0].borrow().status, BackendStatus::Closing);
        assert_eq!(held[1].borrow().status, BackendStatus::Normal);
        let list = &backend_map.backends["foo"];
        assert_eq!(list.backends.len(), 1);
        assert!(Rc::ptr_eq(
            list.find_backend_by_identity("foo-b", &shared).unwrap(),
            &held[1]
        ));
        assert!(list.find_backend_by_identity("foo-a", &shared).is_none());

        // Removing it again, or an id never added, removes nothing.
        assert!(!backend_map.remove_backend("foo", "foo-a", &shared));
        assert!(!backend_map.remove_backend("foo", "foo-c", &shared));
        assert_eq!(backend_map.backends["foo"].backends.len(), 1);
    }

    #[test]
    fn it_should_not_retrieve_a_backend_from_cluster_id_when_backend_has_not_been_recorded() {
        let mut backend_map = BackendMap::new();
        let cluster_not_recorded = "not";
        backend_map.add_backend(
            "foo",
            Backend::new("foo-1", "127.0.0.1:9001".parse().unwrap(), None, None, None),
        );

        assert!(
            backend_map
                .backend_from_cluster_id(&kernel(), cluster_not_recorded, None, Instant::now())
                .is_err()
        );
    }

    #[test]
    fn it_should_not_retrieve_a_backend_from_cluster_id_when_backend_list_is_empty() {
        let mut backend_map = BackendMap::new();

        assert!(
            backend_map
                .backend_from_cluster_id(&kernel(), "dumb", None, Instant::now())
                .is_err()
        );
    }

    #[test]
    fn it_should_retrieve_a_backend_from_sticky_session_when_the_backend_has_been_recorded() {
        let mut backend_map = BackendMap::new();
        let cluster_id = "mycluster";
        let sticky_session = "server-2";

        for (index, port) in [(1u16, 9001u16), (2, 9000), (3, 9002)] {
            backend_map.add_backend(
                cluster_id,
                Backend::new(
                    &format!("{cluster_id}-{index}"),
                    SocketAddr::from(([127, 0, 0, 1], port)),
                    Some(format!("server-{index}")),
                    None,
                    None,
                ),
            );
        }

        let backend = backend_map
            .reserve_sticky_backend(cluster_id, sticky_session, None, Instant::now())
            .expect("the backend the sticky session names can take a connection");
        let backend = backend.borrow();
        assert_eq!(
            backend.backend_id, "mycluster-2",
            "a sticky session must reach the backend it names"
        );
        assert_eq!(
            backend.active_connections, 1,
            "reaching it reserves a connection"
        );
    }

    #[test]
    fn it_should_not_retrieve_a_backend_from_sticky_session_when_the_backend_has_not_been_recorded()
    {
        let mut backend_map = BackendMap::new();
        let cluster_id = "mycluster";
        let sticky_session = "test";

        assert!(
            backend_map
                .reserve_sticky_backend(cluster_id, sticky_session, None, Instant::now())
                .is_err()
        );
    }

    #[test]
    fn it_should_not_retrieve_a_backend_from_sticky_session_when_the_backend_list_is_empty() {
        let mut backend_map = BackendMap::new();
        let mycluster_not_recorded = "mycluster";
        let sticky_session = "test";

        assert!(
            backend_map
                .reserve_sticky_backend(
                    mycluster_not_recorded,
                    sticky_session,
                    None,
                    Instant::now()
                )
                .is_err()
        );
    }

    #[test]
    fn it_should_add_a_backend_when_he_doesnt_already_exist() {
        let backend_id = "myback";
        let mut backends_list = BackendList::new();
        backends_list.add_backend(Backend::new(
            backend_id,
            "127.0.0.1:80".parse().unwrap(),
            None,
            None,
            None,
        ));

        assert_eq!(1, backends_list.backends.len());
    }

    #[test]
    fn it_should_not_add_a_backend_when_he_already_exist() {
        let backend_id = "myback";
        let mut backends_list = BackendList::new();
        backends_list.add_backend(Backend::new(
            backend_id,
            "127.0.0.1:80".parse().unwrap(),
            None,
            None,
            None,
        ));

        //same backend id
        backends_list.add_backend(Backend::new(
            backend_id,
            "127.0.0.1:80".parse().unwrap(),
            None,
            None,
            None,
        ));

        assert_eq!(1, backends_list.backends.len());
    }

    /// Count the `RemovedBackendHasNoConnections` events queued for
    /// `backend_id` on this thread's worker queue.
    fn removed_backend_events(backend_id: &str) -> usize {
        use sozu_command::proto::command::response_content::ContentType;
        crate::server::QUEUE.with(|queue| {
            queue
                .borrow()
                .iter()
                .filter(|response| {
                    matches!(
                        response.content.as_ref().and_then(|c| c.content_type.as_ref()),
                        Some(ContentType::Event(event))
                            if event.kind == EventKind::RemovedBackendHasNoConnections as i32
                                && event.backend_id.as_deref() == Some(backend_id)
                    )
                })
                .count()
        })
    }

    /// `AddBackend` is an upsert: re-sending a configured backend updates it
    /// in place and drops the temporary `Backend` it was given. That drop must
    /// not announce `RemovedBackendHasNoConnections` for a backend that is
    /// still configured and serving (s11-A2).
    #[test]
    fn upserting_a_live_backend_does_not_announce_it_removed() {
        let backend_id = "upserted-live-backend";
        let address: SocketAddr = "127.0.0.1:80".parse().unwrap();
        let mut backends_list = BackendList::new();
        backends_list.add_backend(Backend::new(backend_id, address, None, None, None));

        // Discard everything queued so far: only the upsert is under test.
        crate::server::QUEUE.with(|queue| queue.borrow_mut().clear());

        // The operator re-sends the same (id, address) to change `sticky_id`.
        backends_list.add_backend(Backend::new(
            backend_id,
            address,
            Some("sticky".to_owned()),
            None,
            None,
        ));

        // Sanity: the backend is still configured, and updated in place.
        assert_eq!(1, backends_list.backends.len());
        assert_eq!(
            Some("sticky"),
            backends_list.backends[0].borrow().sticky_id.as_deref(),
            "the upsert must update the live backend in place"
        );
        assert_eq!(
            0,
            removed_backend_events(backend_id),
            "an upsert of a live backend must not emit RemovedBackendHasNoConnections"
        );
    }

    /// The counterpart of the upsert test: removing a backend retires it, and
    /// the event is still announced once the last holder of it lets go, not
    /// before. A session holds one `Rc` here, as a live session does.
    #[test]
    fn removing_a_backend_announces_it_once_its_last_holder_drops_it() {
        let backend_id = "removed-backend";
        let address: SocketAddr = "127.0.0.1:81".parse().unwrap();
        let mut backends_list = BackendList::new();
        backends_list.add_backend(Backend::new(backend_id, address, None, None, None));
        let held_by_a_session = backends_list.backends[0].clone();
        crate::server::QUEUE.with(|queue| queue.borrow_mut().clear());

        assert!(backends_list.remove_backend(backend_id, &address));
        assert_eq!(
            0,
            removed_backend_events(backend_id),
            "a session still holds the removed backend"
        );

        drop(held_by_a_session);
        assert_eq!(
            1,
            removed_backend_events(backend_id),
            "the last holder of a removed backend releases it: one announcement"
        );
    }

    /// Same for a removed cluster: every backend it held is retired, and each
    /// is announced once its last holder lets go.
    #[test]
    fn removing_a_cluster_announces_its_backends_once_their_last_holder_drops_them() {
        let backend_id = "removed-cluster-backend";
        let address: SocketAddr = "127.0.0.1:82".parse().unwrap();
        let mut map = BackendMap::new();
        map.add_backend(
            "c-removed",
            Backend::new(backend_id, address, None, None, None),
        );
        let held_by_a_session = map.backends["c-removed"].backends[0].clone();
        crate::server::QUEUE.with(|queue| queue.borrow_mut().clear());

        map.remove_cluster("c-removed");
        assert_eq!(
            0,
            removed_backend_events(backend_id),
            "a session still holds a backend of the removed cluster"
        );

        drop(held_by_a_session);
        assert_eq!(
            1,
            removed_backend_events(backend_id),
            "the last holder of a removed cluster's backend releases it: one announcement"
        );
    }

    /// Build a backend addressed at 127.0.0.1:port and force it Unhealthy
    /// without going through the health-check loop.
    fn unhealthy_backend(id: &str, port: u16) -> Backend {
        let mut backend = Backend::new(
            id,
            format!("127.0.0.1:{port}").parse().unwrap(),
            None,
            None,
            None,
        );
        // Threshold = 1 transitions on the first failure.
        backend.health.record_failure(1);
        assert!(!backend.health.is_healthy());
        backend
    }

    #[test]
    fn fail_open_picks_normal_backend_in_retry_policy_okay() {
        // All backends are unhealthy but their retry policy is fresh (OKAY),
        // so fail-open must select one. A fresh ExponentialBackoffPolicy
        // returns OKAY on `can_try()` until the first `fail()` arms a wait
        // window.
        let mut list = BackendList::new();
        list.add_backend(unhealthy_backend("b1", 9001));
        list.add_backend(unhealthy_backend("b2", 9002));

        // Sanity: `available_backends` returns nothing (the regular path).
        assert!(list.available_backends(false, Instant::now()).is_empty());
        assert!(list.available_backends(true, Instant::now()).is_empty());

        let picked = list.next_available_backend(Instant::now());
        assert!(
            picked.is_some(),
            "fail-open must pick a Normal+OKAY backend"
        );
        assert!(list.fail_open_warned, "regime entry must latch the warn!");
    }

    #[test]
    fn fail_open_skips_backend_in_retry_backoff() {
        // Same shape as above, but each backend's retry policy is in the
        // WAIT window after a recorded failure. Fail-open must NOT pick any
        // of them — hammering a backend at line rate during its back-off
        // window is exactly what the back-off is protecting against — and
        // the regime-entry warn! must NOT latch (no log spam either).
        let mut list = BackendList::new();
        list.add_backend(unhealthy_backend("b1", 9011));
        list.add_backend(unhealthy_backend("b2", 9012));
        for backend_rc in &list.backends {
            backend_rc
                .borrow_mut()
                .retry_policy()
                .fail(Instant::now(), &mut rand::rng());
            assert_eq!(
                Some(retry::RetryAction::WAIT),
                backend_rc.borrow().retry_policy.can_try(Instant::now()),
                "test fixture must place retry policy in WAIT"
            );
        }

        let picked = list.next_available_backend(Instant::now());
        assert!(
            picked.is_none(),
            "fail-open must skip backends whose retry policy is in WAIT"
        );
        assert!(
            !list.fail_open_warned,
            "no candidate backends, no regime entry"
        );
    }

    #[test]
    fn fail_open_warn_latched() {
        // First call enters the regime → latch flips, warn! fires.
        // Second call stays in the regime → latch stays, no second warn!.
        // Recovering one backend → latch clears on the next routing call.
        let mut list = BackendList::new();
        list.add_backend(unhealthy_backend("b1", 9021));
        list.add_backend(unhealthy_backend("b2", 9022));

        assert!(list.next_available_backend(Instant::now()).is_some());
        assert!(list.fail_open_warned, "first fail-open must latch");

        assert!(list.next_available_backend(Instant::now()).is_some());
        assert!(
            list.fail_open_warned,
            "subsequent fail-open routing keeps the latch"
        );

        // Heal one backend — the next routing call takes the healthy path
        // and must clear the latch (regime exit logged once).
        list.backends[0].borrow_mut().health.status = HealthStatus::Healthy;
        let picked = list.next_available_backend(Instant::now());
        assert!(
            picked.is_some(),
            "regular path must select the healed backend"
        );
        assert!(
            !list.fail_open_warned,
            "regime exit must clear the latch so the next entry is logged again"
        );
    }

    // ── #892: per-cluster availability tracker ──────────────────────────

    /// Build a backend that passes the `evaluate_availability` predicate
    /// (`status == Normal && health.is_healthy() && !retry_policy.is_down()`).
    /// A `Backend::new` returns Normal/Healthy with a fresh
    /// ExponentialBackoffPolicy that reports `is_down() == false` until the
    /// first `fail()`, so this is just `Backend::new` with a stable address.
    fn healthy_backend(id: &str, port: u16) -> Backend {
        Backend::new(
            id,
            format!("127.0.0.1:{port}").parse().unwrap(),
            None,
            None,
            None,
        )
    }

    #[test]
    fn is_available_requires_health_status_and_retry_policy() {
        // Fresh backend: Healthy + Normal + retry_policy fresh (OKAY).
        let mut backend = Backend::new("b", "127.0.0.1:9050".parse().unwrap(), None, None, None);
        assert!(backend.is_available(), "fresh backend must be available");

        // Unhealthy fails the predicate even with everything else OK.
        backend.health.record_failure(1);
        assert!(!backend.is_available(), "unhealthy must not be available");

        // Restore health, then drive retry policy into the exhausted-budget
        // state via the test-only helper. Calling `fail()` in a tight loop
        // would early-return on the second invocation because the
        // exponential-backoff window has not elapsed yet, so the natural
        // path needs real-time sleeps the unit test cannot afford.
        backend.health.status = HealthStatus::Healthy;
        assert!(backend.is_available());
        backend.retry_policy.force_down();
        assert!(
            backend.retry_policy.is_down(),
            "test setup: retry policy budget must be exhausted",
        );
        assert!(
            !backend.is_available(),
            "retry-policy backoff must fail the predicate"
        );

        // Reset retry, switch lifecycle to Closing.
        backend.retry_policy.succeed(Instant::now());
        backend.set_closing();
        assert!(
            !backend.is_available(),
            "Closing lifecycle status must fail the predicate"
        );
    }

    #[test]
    fn evaluate_availability_empty_list_returns_zero_zero() {
        let list = BackendList::new();
        assert_eq!((0, 0), list.evaluate_availability());
    }

    #[test]
    fn evaluate_availability_counts_only_healthy_normal_not_in_backoff() {
        let mut list = BackendList::new();
        list.add_backend(healthy_backend("b-ok-1", 9101));
        list.add_backend(healthy_backend("b-ok-2", 9102));
        list.add_backend(unhealthy_backend("b-bad", 9103));
        let (available, total) = list.evaluate_availability();
        assert_eq!(3, total, "every configured backend counts toward total");
        assert_eq!(
            2, available,
            "only the two healthy backends pass the predicate"
        );
    }

    #[test]
    fn evaluate_availability_excludes_retry_policy_down() {
        let mut list = BackendList::new();
        list.add_backend(healthy_backend("b-fresh", 9111));
        list.add_backend(healthy_backend("b-fail", 9112));
        // Drive the second backend's retry policy into is_down() via the
        // test-only force_down() helper. A natural exhaustion would
        // require waiting through the exponential-backoff windows
        // (`fail()` early-returns when called inside one).
        list.backends[1].borrow_mut().retry_policy.force_down();
        let (available, total) = list.evaluate_availability();
        assert_eq!(2, total);
        assert_eq!(
            1, available,
            "retry-policy is_down() backend must be excluded even when health.is_healthy()"
        );
    }

    #[test]
    fn record_cluster_availability_flips_to_alldown_then_idempotent() {
        let mut map = BackendMap::new();
        let cluster_id = "c-flap";
        map.add_backend(cluster_id, unhealthy_backend("b1", 9201));
        // After add_backend the helper has run; total=1, available=0,
        // so the cell must already be AllDown.
        let list = map.backends.get(cluster_id).expect("cluster present");
        assert_eq!(
            ClusterAvailability::AllDown,
            list.availability.get(),
            "single unhealthy backend must drive the cell to AllDown"
        );
        // Calling again in the same regime is a no-op (Cell already AllDown).
        map.record_cluster_availability(cluster_id);
        let list = map.backends.get(cluster_id).expect("cluster present");
        assert_eq!(
            ClusterAvailability::AllDown,
            list.availability.get(),
            "repeat call must keep the cell at AllDown without flipping"
        );
    }

    #[test]
    fn record_cluster_availability_recovers_to_available() {
        let mut map = BackendMap::new();
        let cluster_id = "c-recover";
        map.add_backend(cluster_id, unhealthy_backend("b1", 9301));
        assert_eq!(
            ClusterAvailability::AllDown,
            map.backends.get(cluster_id).unwrap().availability.get()
        );
        // Heal the backend in place and re-evaluate. Without going through
        // a routing call the helper still fires from add_backend / HC, so
        // here we drive it manually.
        map.backends.get_mut(cluster_id).unwrap().backends[0]
            .borrow_mut()
            .health
            .status = HealthStatus::Healthy;
        map.record_cluster_availability(cluster_id);
        assert_eq!(
            ClusterAvailability::Available,
            map.backends.get(cluster_id).unwrap().availability.get(),
            "healed backend must flip the cell back to Available"
        );
    }

    /// The first request behind an outage may go on a connection that is open already. It
    /// dials nothing, and tells that the cluster is back all the same.
    ///
    /// TO SEE THIS RED: leave out `ends_outage` in `BackendMap::select_backend`.
    #[test]
    fn a_request_on_an_open_connection_ends_an_outage() {
        let mut map = BackendMap::new();
        let cluster_id = "c-recover-open";
        map.add_backend(cluster_id, unhealthy_backend("b1", 9302));
        let latched = |map: &BackendMap| map.backends[cluster_id].availability.get();
        assert_eq!(ClusterAvailability::AllDown, latched(&map));
        (map.backends[cluster_id].backends[0].borrow_mut())
            .health
            .status = HealthStatus::Healthy;
        let now = Instant::now();
        let chosen = map.select_for_request(cluster_id, None, None, now, &[], &|_| true);
        assert!(chosen.is_ok(), "the backend is back: {:?}", chosen.err());
        assert_eq!(ClusterAvailability::Available, latched(&map));
    }

    #[test]
    fn record_cluster_availability_empty_cluster_stays_available() {
        let mut map = BackendMap::new();
        let cluster_id = "c-empty";
        map.backends.insert(cluster_id.into(), BackendList::new());
        // total == 0 path: never report AllDown — avoids log spam during
        // cluster bootstrap when backends are still being registered.
        map.record_cluster_availability(cluster_id);
        assert_eq!(
            ClusterAvailability::Available,
            map.backends.get(cluster_id).unwrap().availability.get(),
            "empty cluster must keep the cell at the default Available"
        );
    }

    #[test]
    fn record_cluster_availability_missing_cluster_is_noop() {
        let map = BackendMap::new();
        // No panic, no insert — just an early return.
        map.record_cluster_availability("c-absent");
        assert!(
            !map.backends.contains_key("c-absent"),
            "helper must not insert a BackendList for an unknown cluster_id"
        );
    }

    #[test]
    fn import_configuration_state_latches_cluster_rollup_gauges() {
        use crate::metrics::METRICS;
        use sozu_command_lib::proto::command::QueryMetricsOptions;
        // Unique cluster id so the assertion is not perturbed by gauges
        // left in the thread-local METRICS aggregator by sibling tests.
        let cluster_id = "c-import-rollup-9701";
        let mut map = BackendMap::new();
        let mut input = HashMap::new();
        input.insert(
            cluster_id.into(),
            vec![sozu_command_lib::response::Backend {
                cluster_id: cluster_id.into(),
                backend_id: "b1".to_owned(),
                address: "127.0.0.1:9701".parse().unwrap(),
                sticky_id: None,
                load_balancing_parameters: None,
                backup: None,
                unix_path: None,
                max_connections: None,
            }],
        );
        map.import_configuration_state(&input);
        let response = METRICS
            .with(|m| {
                m.borrow_mut().query(&QueryMetricsOptions {
                    metric_names: vec![
                        names::cluster::AVAILABLE_BACKENDS.to_owned(),
                        names::cluster::TOTAL_BACKENDS.to_owned(),
                    ],
                    cluster_ids: vec![cluster_id.to_owned()],
                    backend_ids: vec![],
                    list: false,
                    no_clusters: false,
                    workers: false,
                })
            })
            .expect("metrics query succeeds");
        let cluster_metrics = match response.content_type {
            Some(
                sozu_command_lib::proto::command::response_content::ContentType::WorkerMetrics(wm),
            ) => wm,
            Some(_) => panic!("expected WorkerMetrics, got another response variant"),
            None => panic!("expected WorkerMetrics, got no response content"),
        };
        let cm = cluster_metrics
            .clusters
            .get(cluster_id)
            .expect("imported cluster must have a ClusterMetrics entry");
        // Without the import-time `record_cluster_availability` call the
        // two rollup gauges would be absent here. The fix guarantees the
        // pair lands without waiting for any follow-up backend mutation.
        assert!(
            cm.cluster.contains_key(names::cluster::AVAILABLE_BACKENDS),
            "cluster.available_backends gauge must be latched at import time"
        );
        assert!(
            cm.cluster.contains_key(names::cluster::TOTAL_BACKENDS),
            "cluster.total_backends gauge must be latched at import time"
        );
    }

    #[test]
    fn set_health_check_config_none_re_emits_rollup_after_reset() {
        let mut map = BackendMap::new();
        let cluster_id = "c-hc-reset";
        // Seed the cluster with an unhealthy backend so `add_backend`
        // drives the `availability` cell to AllDown.
        map.add_backend(cluster_id, unhealthy_backend("b1", 9801));
        assert_eq!(
            ClusterAvailability::AllDown,
            map.backends.get(cluster_id).unwrap().availability.get(),
            "test setup: unhealthy backend must register the cell at AllDown"
        );
        // Disabling the health check resets backend health to the default
        // pristine state AND must re-emit the rollup so the cell reflects
        // the post-reset availability instead of the stale AllDown.
        map.set_health_check_config(cluster_id, None);
        assert_eq!(
            ClusterAvailability::Available,
            map.backends.get(cluster_id).unwrap().availability.get(),
            "set_health_check_config(None) must re-emit the rollup after \
             resetting backend health, otherwise dashboards stay stuck at AllDown"
        );
    }

    /// The `backend.available` gauge currently held for `(cluster_id,
    /// backend_id)` in this thread's metrics aggregator, if any.
    fn backend_available_gauge(cluster_id: &str, backend_id: &str) -> Option<u64> {
        use crate::metrics::METRICS;
        use sozu_command_lib::proto::command::{
            QueryMetricsOptions, filtered_metrics::Inner, response_content::ContentType,
        };
        let response = METRICS
            .with(|m| {
                m.borrow_mut().query(&QueryMetricsOptions {
                    metric_names: vec![names::backend::AVAILABLE.to_owned()],
                    cluster_ids: vec![cluster_id.to_owned()],
                    backend_ids: vec![],
                    list: false,
                    no_clusters: false,
                    workers: false,
                })
            })
            .expect("metrics query succeeds");
        let Some(ContentType::WorkerMetrics(worker_metrics)) = response.content_type else {
            panic!("expected WorkerMetrics in the query response");
        };
        let cluster_metrics = worker_metrics.clusters.get(cluster_id)?;
        let backend_metrics = cluster_metrics
            .backends
            .iter()
            .find(|b| b.backend_id == backend_id)?;
        match backend_metrics
            .metrics
            .get(names::backend::AVAILABLE)
            .and_then(|m| m.inner.as_ref())
        {
            Some(Inner::Gauge(value)) => Some(*value),
            other => panic!("backend.available must be a gauge, got {other:?}"),
        }
    }

    /// A backend a probe marked DOWN holds the per-backend gauge
    /// `backend.available = 0`. Removing the health check resets it to
    /// healthy and routable again, so the gauge must follow: `doc/configure.md`
    /// defines it as `1` when the backend passes `is_available()` (s12-A3).
    #[test]
    fn set_health_check_config_none_re_emits_backend_available_after_reset() {
        // The default detail level (`Cluster`) drops the `backend_id` label, so
        // a per-backend gauge only exists at `Backend` detail. METRICS is a
        // thread-local: this does not leak into sibling tests.
        crate::metrics::METRICS.with(|m| {
            m.borrow_mut()
                .set_up_detail(sozu_command::config::MetricDetailLevel::Backend);
        });
        let mut map = BackendMap::new();
        let cluster_id = "c-hc-reset-backend-gauge";
        let backend_id = "b1";
        map.add_backend(cluster_id, unhealthy_backend(backend_id, 9802));
        // What `health_check.rs` emits on the UP -> DOWN transition.
        gauge!(
            names::backend::AVAILABLE,
            0,
            Some(cluster_id),
            Some(backend_id)
        );
        assert_eq!(
            Some(0),
            backend_available_gauge(cluster_id, backend_id),
            "test setup: the DOWN transition must have latched backend.available = 0"
        );

        map.set_health_check_config(cluster_id, None);

        // Sanity: the reset made the backend routable again, and the cluster
        // rollup already follows it.
        let list = map.backends.get(cluster_id).unwrap();
        assert!(
            list.backends[0].borrow().is_available(),
            "test setup: the reset backend must be available again"
        );
        assert_eq!(
            ClusterAvailability::Available,
            list.availability.get(),
            "test setup: the cluster rollup follows the reset"
        );
        assert_eq!(
            Some(1),
            backend_available_gauge(cluster_id, backend_id),
            "a reset that makes the backend routable again must re-emit \
             backend.available = 1, not leave the last probe value 0"
        );
    }

    /// The reset re-emits `backend.available = 1` only where the backend is
    /// routable again. One a probe marked DOWN whose retry policy is also down
    /// stays unavailable and keeps its `0`, and one that was never marked DOWN
    /// is not given a gauge it did not hold.
    #[test]
    fn set_health_check_config_none_leaves_other_backend_gauges_alone() {
        crate::metrics::METRICS.with(|m| {
            m.borrow_mut()
                .set_up_detail(sozu_command::config::MetricDetailLevel::Backend);
        });
        let mut map = BackendMap::new();
        let cluster_id = "c-hc-reset-other-gauges";
        map.add_backend(cluster_id, unhealthy_backend("still-down", 9803));
        map.add_backend(
            cluster_id,
            Backend::new(
                "never-down",
                "127.0.0.1:9804".parse().unwrap(),
                None,
                None,
                None,
            ),
        );
        let list = map.backends.get(cluster_id).unwrap();
        list.backends[0].borrow_mut().retry_policy.force_down();
        gauge!(
            names::backend::AVAILABLE,
            0,
            Some(cluster_id),
            Some("still-down")
        );

        map.set_health_check_config(cluster_id, None);

        let list = map.backends.get(cluster_id).unwrap();
        assert!(
            list.backends[0].borrow().health.is_healthy()
                && !list.backends[0].borrow().is_available(),
            "test setup: the reset backend is healthy again but its retry policy is still down"
        );
        assert_eq!(
            Some(0),
            backend_available_gauge(cluster_id, "still-down"),
            "a backend the reset leaves unavailable keeps backend.available = 0"
        );
        assert_eq!(
            None,
            backend_available_gauge(cluster_id, "never-down"),
            "a backend never marked DOWN holds no gauge for the reset to refresh"
        );
    }

    /// The `health_check.healthy_backends` gauge currently held for `cluster_id`
    /// in this thread's metrics aggregator, if any.
    fn healthy_backends_gauge(cluster_id: &str) -> Option<u64> {
        use sozu_command_lib::proto::command::{
            QueryMetricsOptions, filtered_metrics::Inner, response_content::ContentType,
        };
        let name = names::health_check::HEALTHY_BACKENDS;
        let options = QueryMetricsOptions {
            metric_names: vec![name.to_owned()],
            cluster_ids: vec![cluster_id.to_owned()],
            ..Default::default()
        };
        let response = crate::metrics::METRICS
            .with(|m| m.borrow_mut().query(&options))
            .expect("metrics query succeeds");
        let Some(ContentType::WorkerMetrics(metrics)) = response.content_type else {
            panic!("expected WorkerMetrics in the query response");
        };
        let metric = metrics.clusters.get(cluster_id)?.cluster.get(name)?;
        match &metric.inner {
            Some(Inner::Gauge(value)) => Some(*value),
            other => panic!("{name} must be a gauge, got {other:?}"),
        }
    }

    /// Only the results of a health check update
    /// `health_check.healthy_backends`, so its removal must leave a count that
    /// holds without them: every backend is healthy again. A check that marks
    /// every backend DOWN by mistake is a likely one to remove, and the gauge
    /// kept its `0` for good. A cluster that never had a check gets no gauge.
    ///
    /// To SEE THIS RED: publish nothing in `drop_health_check`, or publish
    /// without looking at `had_check`.
    #[test]
    fn removing_a_health_check_counts_its_backends_as_healthy_again() {
        let mut map = BackendMap::new();
        let cluster_id = "c-hc-reset-healthy-backends";
        map.add_backend(cluster_id, unhealthy_backend("b1", 9808));
        map.add_backend(cluster_id, unhealthy_backend("b2", 9809));
        map.set_health_check_config(cluster_id, None);
        assert_eq!(None, healthy_backends_gauge(cluster_id));

        let removed: fn(&mut BackendMap, &str) =
            |map, cluster_id| map.set_health_check_config(cluster_id, None);
        let aborted: fn(&mut BackendMap, &str) =
            |map, cluster_id| map.restore_health_check(cluster_id, None, None);
        for goes_away in [removed, aborted] {
            map.set_health_check_config(cluster_id, Some(HealthCheckConfig::default()));
            let backends = &map.backends[cluster_id];
            for backend in backends.backends() {
                assert!(backend.borrow_mut().health.record_failure(1));
            }
            backends.publish_healthy_backends(cluster_id);
            assert_eq!(Some(0), healthy_backends_gauge(cluster_id));

            goes_away(&mut map, cluster_id);
            assert_eq!(Some(2), healthy_backends_gauge(cluster_id));
        }
    }

    /// `backend.available` reads `1` only for a backend that takes requests:
    /// one that its health check and its failed connections both keep out stays
    /// at `0` until both let it back, whichever does so first.
    ///
    /// To SEE THIS RED: publish the health alone, or the retry policy alone, in
    /// `publish_availability`.
    #[test]
    fn backend_available_waits_for_all_that_keeps_a_backend_out() {
        crate::metrics::METRICS.with(|m| {
            m.borrow_mut()
                .set_up_detail(sozu_command::config::MetricDetailLevel::Backend);
        });
        let cluster_id = "c-two-reasons";
        let now = Instant::now();
        for check_first in [true, false] {
            let mut backend = unhealthy_backend("b1", 9805);
            backend.set_passive_detection(PassiveDetection {
                error_limit: 1,
                ..Default::default()
            });
            let outcome = backend.record_connect_failure(now, &mut StdRng::seed_from_u64(0));
            assert_eq!(PassiveTransition::Down, outcome.transition);
            publish_passive_outcome(outcome, Some(cluster_id), &backend, None);
            assert_eq!(Some(0), backend_available_gauge(cluster_id, "b1"));

            // What lets the backend back, in turn, and what the gauge reads then.
            for (is_check, available) in [(check_first, 0), (!check_first, 1)] {
                if is_check {
                    assert!(backend.health.record_success(1), "one success is enough");
                    publish_availability(&backend, Some(cluster_id), None);
                } else {
                    let transition = backend.record_connect_success(now);
                    assert_eq!(PassiveTransition::Up, transition);
                    publish_passive_outcome(transition.into(), Some(cluster_id), &backend, None);
                }
                assert_eq!(
                    Some(available),
                    backend_available_gauge(cluster_id, "b1"),
                    "the check passes first: {check_first}, just now: {is_check}"
                );
            }
        }
    }

    /// A session can hold a backend that left its cluster, and report what
    /// becomes of its connection. The gauge of its id went with it, or belongs
    /// to the backend that took the id since: the removed one leaves it alone.
    ///
    /// To SEE THIS RED: drop the check of the status in `publish_availability`.
    #[test]
    fn a_removed_backend_leaves_the_gauge_of_its_id_alone() {
        crate::metrics::METRICS.with(|m| {
            m.borrow_mut()
                .set_up_detail(sozu_command::config::MetricDetailLevel::Backend);
        });
        let cluster_id = "c-removed-backend";
        let mut map = BackendMap::new();
        map.add_backend(cluster_id, unhealthy_backend("b1", 9806));
        let removed = map.backends[cluster_id].backends[0].to_owned();
        let address = removed.borrow().address;
        assert!(map.remove_backend(cluster_id, "b1", &address));

        publish_availability(&removed.borrow(), Some(cluster_id), None);
        assert_eq!(
            None,
            backend_available_gauge(cluster_id, "b1"),
            "no backend has this id any more"
        );

        let replacement = Backend::new("b1", "127.0.0.1:9807".parse().unwrap(), None, None, None);
        publish_availability(&replacement, Some(cluster_id), None);
        publish_availability(&removed.borrow(), Some(cluster_id), None);
        assert_eq!(
            Some(1),
            backend_available_gauge(cluster_id, "b1"),
            "the gauge says that the replacement is up"
        );
    }

    /// A cluster whose UDP prober is armed keeps the health that prober wrote
    /// when its HTTP/TCP health check goes away, whichever way it goes (an
    /// upsert or `RemoveHealthCheck` through `set_health_check_config`, the
    /// restore of an aborted protected change through `restore_health_check`):
    /// the prober keeps running and owns the rise/fall hysteresis. Once it is
    /// disarmed, or the cluster is removed, nothing probes the cluster and the
    /// reset applies again.
    ///
    /// To SEE THIS RED: make `reset_cluster_health` ignore
    /// `udp_probed_clusters`; the first assertion fails.
    #[test]
    fn a_udp_prober_keeps_its_verdict_when_the_health_check_goes_away() {
        let backend_is_healthy = |map: &BackendMap, cluster_id: &str| {
            map.backends[cluster_id].backends[0]
                .borrow()
                .health
                .is_healthy()
        };
        let mut map = BackendMap::new();
        let cluster_id = "c-udp-prober";
        map.add_backend(cluster_id, unhealthy_backend("b1", 9802));
        map.set_udp_health_prober(cluster_id, true);

        map.set_health_check_config(cluster_id, None);
        assert!(
            !backend_is_healthy(&map, cluster_id),
            "an upsert without a health check must not reset a backend the UDP prober marked DOWN"
        );
        map.restore_health_check(cluster_id, None, None);
        assert!(
            !backend_is_healthy(&map, cluster_id),
            "an aborted protected change must not reset a backend the UDP prober marked DOWN"
        );

        map.set_udp_health_prober(cluster_id, false);
        map.set_health_check_config(cluster_id, None);
        assert!(
            backend_is_healthy(&map, cluster_id),
            "no prober is left: the reset applies"
        );

        map.add_backend(cluster_id, unhealthy_backend("b2", 9803));
        map.set_udp_health_prober(cluster_id, true);
        map.remove_cluster(cluster_id);
        map.add_backend(cluster_id, unhealthy_backend("b3", 9804));
        map.set_health_check_config(cluster_id, None);
        assert!(
            backend_is_healthy(&map, cluster_id),
            "removing the cluster forgets its prober: the recreated cluster is reset"
        );
    }

    /// The checkers look again at a cluster whose check is set or replaced, and at one
    /// that gains a backend, by an order or with the state that a worker starts from.
    /// They hear of it once, and never of a cluster that they do not probe.
    #[test]
    fn the_checkers_hear_of_each_cluster_to_look_at_again() {
        // The clusters that the HTTP/TCP checker and the UDP prober hear of.
        let heard = |map: &mut BackendMap| {
            let clusters = |heard: BTreeSet<ClusterId>| {
                let clusters = heard.iter().map(ToString::to_string);
                clusters.collect::<Vec<_>>().join(" ")
            };
            (
                clusters(map.health_check_configs.take_changed()),
                clusters(map.udp_probed_clusters.take_changed()),
            )
        };
        let nothing = (String::new(), String::new());
        let config = || {
            Some(HealthCheckConfig {
                uri: "/".to_owned(),
                interval: 10,
                ..Default::default()
            })
        };
        let mut map = BackendMap::new();

        for cluster_id in ["neither", "http", "udp", "both"] {
            map.add_backend(cluster_id, unhealthy_backend("b1", 9805));
        }
        assert_eq!(heard(&mut map), nothing, "no cluster is probed");

        for cluster_id in ["http", "both"] {
            map.set_health_check_config(cluster_id, config());
        }
        for cluster_id in ["udp", "both"] {
            map.set_udp_health_prober(cluster_id, true);
        }
        let probed = ("both http".to_owned(), "both udp".to_owned());
        assert_eq!(heard(&mut map), probed);
        assert_eq!(heard(&mut map), nothing, "once is enough");

        for cluster_id in ["neither", "http", "udp", "both"] {
            map.add_backend(cluster_id, unhealthy_backend("b2", 9806));
        }
        assert_eq!(heard(&mut map), probed);

        let state = ["neither", "http", "udp", "both"].map(|id| (ClusterId::from(id), Vec::new()));
        map.import_configuration_state(&state.into());
        assert_eq!(heard(&mut map), probed);

        // What goes away before the checkers hear of it is not worth a look.
        for cluster_id in ["http", "udp", "both"] {
            map.add_backend(cluster_id, unhealthy_backend("b3", 9807));
        }
        map.remove_cluster("both");
        map.set_health_check_config("http", None);
        map.set_udp_health_prober("udp", false);
        assert_eq!(heard(&mut map), nothing);
    }

    // ----- protected health-check headers survive only an exact metadata match -----

    /// A configuration whose headers name `names` with the fingerprints of
    /// `held`, and the matching held set, all issued by one key.
    fn held_with_config(
        key: &sozu_command::secret::FingerprintKey,
        values: &[(&str, &[u8])],
    ) -> (HealthCheckConfig, ProtectedHeaderSet) {
        let headers: Vec<_> = values
            .iter()
            .map(|(name, value)| {
                let mut carrier = sozu_command::proto::command::HealthCheckHeaderValue {
                    name: (*name).to_owned(),
                    value: value.to_vec(),
                };
                let secret = sozu_command::secret::SecretValue::take_from_ingress(&mut carrier)
                    .expect("a valid value");
                sozu_command::secret::ProtectedHeader::new(key, (*name).to_owned(), secret)
            })
            .collect();
        let config = HealthCheckConfig {
            uri: "/".to_owned(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            headers: headers
                .iter()
                .map(|h| sozu_command::proto::command::HealthCheckHeader {
                    name: h.name().to_owned(),
                    fingerprint: h.fingerprint().to_string(),
                })
                .collect(),
            ..Default::default()
        };
        let held = ProtectedHeaderSet::issued_for(headers, &config);
        (config, held)
    }

    fn test_key(byte: u8, epoch: u8) -> sozu_command::secret::FingerprintKey {
        sozu_command::secret::FingerprintKey::from_parts(
            sozu_command::secret::Zeroizing::new([byte; 32]),
            [epoch; 16],
        )
    }

    fn map_holding(config: &HealthCheckConfig, held: &ProtectedHeaderSet) -> BackendMap {
        let mut map = BackendMap::new();
        map.set_protected_health_check("app", config.to_owned(), held.to_owned());
        map
    }

    #[test]
    fn a_config_update_with_identical_header_metadata_keeps_the_values() {
        let key = test_key(1, 2);
        let (config, held) =
            held_with_config(&key, &[("Authorization", b"s1"), ("X-Token", b"s2")]);
        let mut map = map_holding(&config, &held);

        // Threshold and interval changed, headers metadata untouched.
        let mut updated = config.to_owned();
        updated.unhealthy_threshold = 7;
        updated.interval = 20;
        map.set_health_check_config("app", Some(updated.to_owned()));

        assert_eq!(map.health_check_configs["app"], updated);
        assert!(
            map.protected_health_check_headers["app"].ptr_eq(&held),
            "the very same set stays, bytes untouched"
        );
    }

    #[test]
    fn a_config_update_that_changes_header_metadata_drops_the_values() {
        let key = test_key(1, 2);
        let (config, held) =
            held_with_config(&key, &[("Authorization", b"s1"), ("X-Token", b"s2")]);

        let mut cases: Vec<(&str, Vec<sozu_command::proto::command::HealthCheckHeader>)> =
            Vec::new();
        // The headers are cleared.
        cases.push(("clear", Vec::new()));
        // Same names, order swapped.
        let mut swapped = config.headers.to_owned();
        swapped.reverse();
        cases.push(("order", swapped));
        // Names alone match: one fingerprint belongs to a different value.
        let (other, _) = held_with_config(&key, &[("Authorization", b"other"), ("X-Token", b"s2")]);
        cases.push(("fingerprint", other.headers));
        // A fingerprint issued under a foreign key epoch.
        let (foreign, _) = held_with_config(
            &test_key(1, 9),
            &[("Authorization", b"s1"), ("X-Token", b"s2")],
        );
        cases.push(("foreign-epoch", foreign.headers));
        // A fingerprint that does not parse, an empty one, and a shorter list.
        let mut malformed = config.headers.to_owned();
        malformed[0].fingerprint = "not-a-fingerprint".to_owned();
        cases.push(("malformed", malformed));
        let mut empty = config.headers.to_owned();
        empty[1].fingerprint = String::new();
        cases.push(("empty-fingerprint", empty));
        cases.push(("count", config.headers[..1].to_vec()));

        for (label, headers) in cases {
            let mut map = map_holding(&config, &held);
            let mut updated = config.to_owned();
            updated.headers = headers;
            map.set_health_check_config("app", Some(updated.to_owned()));
            assert_eq!(map.health_check_configs["app"], updated, "{label}");
            assert!(
                !map.protected_health_check_headers.contains_key("app"),
                "{label}: the values are dropped, never kept by names alone"
            );
        }
    }

    #[test]
    fn a_config_update_without_a_held_set_stays_missing() {
        let key = test_key(1, 2);
        let (config, _) = held_with_config(&key, &[("Authorization", b"s1")]);
        let mut map = BackendMap::new();
        map.set_health_check_config("app", Some(config.to_owned()));
        assert_eq!(map.health_check_configs["app"], config);
        assert!(!map.protected_health_check_headers.contains_key("app"));
    }

    #[test]
    fn removing_the_health_check_drops_the_values() {
        let key = test_key(1, 2);
        let (config, held) = held_with_config(&key, &[("Authorization", b"s1")]);
        let mut map = map_holding(&config, &held);
        map.set_health_check_config("app", None);
        assert!(!map.health_check_configs.contains_key("app"));
        assert!(!map.protected_health_check_headers.contains_key("app"));
    }

    // ----- #1684: selection reads neither the wall clock nor an ambient RNG -----

    /// Four backends of `cluster_id` under `policy`, created at `now` in a map
    /// that seeded the policy, and the addresses of `draws` selections at `now`.
    fn draws(
        map: &mut BackendMap,
        cluster_id: &str,
        policy: LoadBalancingAlgorithms,
        now: Instant,
        draws: usize,
    ) -> Vec<SocketAddr> {
        map.set_load_balancing_policy_for_cluster(
            cluster_id,
            policy,
            Some(LoadMetric::Connections),
        );
        for index in 0..4u16 {
            map.add_backend(
                cluster_id,
                Backend::new_at(
                    &format!("{cluster_id}-{index}"),
                    SocketAddr::from(([127, 0, 0, 1], 9100 + index)),
                    None,
                    None,
                    None,
                    now,
                ),
            );
        }
        let list = map
            .backends
            .get_mut(cluster_id)
            .expect("the policy call created the list");
        (0..draws)
            .map(|_| {
                list.next_available_backend(now)
                    .expect("four fresh backends can all open")
                    .borrow()
                    .address
            })
            .collect()
    }

    /// #1684: a map built from a seed seeds every policy it creates from it,
    /// so one seed yields one sequence of picks.
    ///
    /// TO SEE THIS RED: build `BackendMap::with_seed` from `clock::entropy()` and
    /// ignore the seed; two maps of one seed then disagree.
    #[test]
    fn one_map_seed_yields_one_selection_sequence() {
        let now = Instant::now();
        for policy in [
            LoadBalancingAlgorithms::Random,
            LoadBalancingAlgorithms::PowerOfTwo,
        ] {
            let first = draws(&mut BackendMap::with_seed(7), "c", policy, now, 48);
            assert_eq!(
                first,
                draws(&mut BackendMap::with_seed(7), "c", policy, now, 48),
                "{policy:?}: one seed must yield one sequence of picks"
            );
            assert_ne!(
                first,
                draws(&mut BackendMap::with_seed(8), "c", policy, now, 48),
                "{policy:?}: the picks must come from the map's seed, so another seed differs"
            );
        }
    }

    /// A worker makes its map itself, so a simulation that gives it the time has no seed
    /// to give. Two workers of one simulation do not pick alike.
    ///
    /// TO SEE THIS RED: answer `StdRng::from_rng(&mut rand::rng())` from
    /// `clock::entropy`, whatever the clock, or seed `BackendMap::new` from it.
    #[test]
    fn a_given_clock_seeds_the_map_the_same_way_again() {
        let now = Instant::now();
        let picks = || {
            let _clock = clock::GivenClock::new(now, SystemTime::UNIX_EPOCH);
            let policy = LoadBalancingAlgorithms::Random;
            [(); 2].map(|()| draws(&mut BackendMap::new(), "c", policy, now, 48))
        };
        let first = picks();
        assert_eq!(picks(), first);
        assert_ne!(first[0], first[1]);
    }

    /// The addresses of `draws` selections at `now` from `cluster_id`.
    fn picks_of(
        map: &mut BackendMap,
        cluster_id: &str,
        now: Instant,
        draws: usize,
    ) -> Vec<SocketAddr> {
        let list = map
            .backends
            .get_mut(cluster_id)
            .expect("the cluster was created");
        (0..draws)
            .map(|_| {
                list.next_available_backend(now)
                    .expect("fresh backends can all open")
                    .borrow()
                    .address
            })
            .collect()
    }

    /// #1684: a cluster the map creates while adding a backend, before any
    /// policy is set, is seeded from the map too, not from the OS.
    ///
    /// TO SEE THIS RED: create the list in `BackendMap::add_backend` with
    /// `or_default()`, which seeds its `Random` policy from the OS.
    #[test]
    fn a_cluster_created_by_adding_a_backend_is_seeded_by_the_map() {
        let now = Instant::now();
        let sequence = || {
            let mut map = BackendMap::with_seed(7);
            for index in 0..4u16 {
                map.add_backend(
                    "c",
                    Backend::new_at(
                        &format!("c-{index}"),
                        SocketAddr::from(([127, 0, 0, 1], 9300 + index)),
                        None,
                        None,
                        None,
                        now,
                    ),
                );
            }
            picks_of(&mut map, "c", now, 48)
        };
        assert_eq!(
            sequence(),
            sequence(),
            "a list created by add_backend must draw its seed from the map"
        );
    }

    /// #1684: importing a configuration state seeds each cluster from the
    /// map in cluster-id order, so one map seed gives every cluster the same
    /// seed whatever order the state's `HashMap` iterates in.
    ///
    /// TO SEE THIS RED: draw the seeds while iterating `backends` directly in
    /// `BackendMap::import_configuration_state`; each `HashMap` has its own
    /// `RandomState`, so two imports hand the seeds out in different orders.
    #[test]
    fn importing_a_state_seeds_its_clusters_in_a_fixed_order() {
        const CLUSTERS: u16 = 16;
        let now = Instant::now();
        let state = |ids: &mut dyn Iterator<Item = u16>| {
            let mut state: HashMap<ClusterId, Vec<sozu_command_lib::response::Backend>> =
                HashMap::new();
            for id in ids {
                let cluster_id: ClusterId = format!("import-{id:02}").into();
                let backends = (0..4u16)
                    .map(|index| sozu_command_lib::response::Backend {
                        cluster_id: cluster_id.clone(),
                        backend_id: format!("{cluster_id}-{index}"),
                        address: SocketAddr::from(([127, 0, 0, 1], 9400 + 4 * id + index)),
                        sticky_id: None,
                        load_balancing_parameters: None,
                        backup: None,
                        unix_path: None,
                        max_connections: None,
                    })
                    .collect();
                state.insert(cluster_id, backends);
            }
            state
        };
        let forward = state(&mut (0..CLUSTERS));
        let backward = state(&mut (0..CLUSTERS).rev());

        let mut first = BackendMap::with_seed(7);
        first.import_configuration_state(&forward);
        let mut second = BackendMap::with_seed(7);
        second.import_configuration_state(&backward);
        for id in 0..CLUSTERS {
            let cluster_id = format!("import-{id:02}");
            assert_eq!(
                picks_of(&mut first, &cluster_id, now, 32),
                picks_of(&mut second, &cluster_id, now, 32),
                "{cluster_id}: one map seed must give each imported cluster one seed"
            );
        }
    }

    /// Regression guard moved from `load_balancing.rs`, where it held
    /// `Random::new()`: the production seed must never be a shared constant.
    /// If it were, every worker, on every cold start, would draw from a
    /// bit-for-bit identical keystream and pick the same backend at every
    /// step — the correlated-load event uniform selection exists to prevent,
    /// arriving at a synchronised redeploy. The OS seed now enters through
    /// `BackendMap::new`, which seeds every cluster's policy, so two maps (two
    /// workers) and two clusters of one map must each diverge.
    ///
    /// 48 draws over four backends collide with probability ~4^-48 if the
    /// keystreams are independent, so this cannot flake.
    #[test]
    fn random_policies_seeded_by_the_os_are_not_correlated() {
        let now = Instant::now();
        let policy = LoadBalancingAlgorithms::Random;
        let mut map = BackendMap::new();
        let first = draws(&mut map, "a", policy, now, 48);
        assert_ne!(
            first,
            draws(&mut BackendMap::new(), "a", policy, now, 48),
            "two BackendMap::new() must NOT seed Random from a shared/correlated keystream"
        );
        assert_ne!(
            first,
            draws(&mut map, "b", policy, now, 48),
            "two clusters of one map must NOT draw from a shared keystream"
        );
    }

    /// The same guard for `PowerOfTwo`'s tie-break, moved from
    /// `load_balancing.rs`. Every backend starts at zero load, so a tie (and
    /// its coin flip) is the common case: a shared seed would resolve every
    /// worker's first ties identically after a synchronised redeploy,
    /// reintroducing the herding P2C exists to prevent.
    #[test]
    fn power_of_two_policies_seeded_by_the_os_are_not_correlated() {
        let now = Instant::now();
        let policy = LoadBalancingAlgorithms::PowerOfTwo;
        let mut map = BackendMap::new();
        let first = draws(&mut map, "a", policy, now, 48);
        assert_ne!(
            first,
            draws(&mut BackendMap::new(), "a", policy, now, 48),
            "two BackendMap::new() must NOT seed PowerOfTwo from a shared/correlated keystream"
        );
        assert_ne!(
            first,
            draws(&mut map, "b", policy, now, 48),
            "two clusters of one map must NOT draw from a shared keystream"
        );
    }

    /// #1684: the connection-time average decays on the instants it is
    /// given. A backend created at `t0` and read at `t0 + 1s` has aged by
    /// exactly one decay constant, `e^-1`, whatever the wall clock did.
    ///
    /// TO SEE THIS RED: take `now` from `Instant::now()` inside
    /// `PeakEWMA::observe`; almost no real time passes, so the average does
    /// not decay and the cost stays at its 50 ms default.
    #[test]
    fn the_connection_time_average_decays_on_the_injected_clock() {
        let t0 = Instant::now();
        let mut backend = Backend::new_at(
            "ewma",
            SocketAddr::from(([127, 0, 0, 1], 9200)),
            None,
            None,
            None,
            t0,
        );
        let default_rtt = backend.connection_time.rtt;
        let cost = backend.peak_ewma_connection(t0 + Duration::from_secs(1));
        assert_eq!(
            cost,
            default_rtt * (-1f64).exp(),
            "one second after creation, the average must have decayed by e^-1"
        );

        // One sequence of instants, one average, bit for bit.
        let replay = |backend: &mut Backend| {
            backend.set_connection_time(Duration::from_millis(80), t0 + Duration::from_millis(10));
            backend.set_connection_time(Duration::from_millis(20), t0 + Duration::from_millis(900));
            backend.peak_ewma_connection(t0 + Duration::from_millis(2_500))
        };
        let mut twin = Backend::new_at(
            "ewma",
            SocketAddr::from(([127, 0, 0, 1], 9200)),
            None,
            None,
            None,
            t0,
        );
        let mut again = Backend::new_at(
            "ewma",
            SocketAddr::from(([127, 0, 0, 1], 9200)),
            None,
            None,
            None,
            t0,
        );
        assert_eq!(
            replay(&mut twin).to_bits(),
            replay(&mut again).to_bits(),
            "one sequence of instants must yield one average, bit for bit"
        );
    }

    // ----- #524: shuffle sharding over the HRW ranking -----

    /// `n` primary backends on distinct loopback ports, under `policy`, sharded
    /// by `sharding`.
    fn sharded_list(
        n: u16,
        policy: LoadBalancingAlgorithms,
        sharding: Option<ShuffleSharding>,
    ) -> BackendList {
        let now = Instant::now();
        let mut list = BackendList::with_seed(524);
        list.set_load_balancing_policy(policy, Some(LoadMetric::Connections), 524);
        for index in 0..n {
            list.add_backend(Backend::new_at(
                &format!("shard-{index}"),
                SocketAddr::from(([127, 0, 0, 1], 20_000 + index)),
                None,
                None,
                None,
                now,
            ));
        }
        list.set_shuffle_sharding(sharding);
        list
    }

    fn sharding(percent: u32, min_backends: u32, mode: ShardMode) -> Option<ShuffleSharding> {
        Some(ShuffleSharding {
            percent,
            min_backends,
            mode,
        })
    }

    /// The addresses of `key`'s shard in `list`, and its members ranked best
    /// first.
    fn shard_of(list: &mut BackendList, key: u64) -> Vec<SocketAddr> {
        assert!(list.compute_shard(Some(key)), "the list must shard");
        let mut ranked: Vec<(f64, SocketAddr)> = list
            .shard
            .iter()
            .map(|&index| {
                let backend = list.backends[index].borrow();
                (hrw_score(key, &backend), backend.address)
            })
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        ranked.into_iter().map(|(_, address)| address).collect()
    }

    /// #524: a shard is the top `k` of the key's HRW ranking over every
    /// primary backend — the same backends whatever their order in the list,
    /// on every call.
    #[test]
    fn a_shard_is_the_top_of_the_hrw_ranking() {
        let unweighted_list = || {
            sharded_list(
                12,
                LoadBalancingAlgorithms::RoundRobin,
                sharding(25, 8, ShardMode::Fallback),
            )
        };
        let mut unweighted = unweighted_list();
        // The same backends with non-uniform weights: the ranking is the
        // weighted HRW score, so heavier backends rank higher more often.
        let mut weighted = unweighted_list();
        for (index, backend) in weighted.backends.iter().enumerate() {
            backend.borrow_mut().load_balancing_parameters = Some(LoadBalancingParams {
                weight: 10 + 90 * (index as i32 % 4),
            });
        }
        let mut weights_moved_a_shard = false;
        for list in [&mut unweighted, &mut weighted] {
            for key in 0..64u64 {
                let shard = shard_of(list, key);
                assert_eq!(shard.len(), 3, "25% of 12 backends is a shard of 3");
                assert_eq!(shard, shard_of(list, key), "a shard is deterministic");
                let mut everyone: Vec<(f64, SocketAddr)> = list
                    .backends
                    .iter()
                    .map(|backend| {
                        let backend = backend.borrow();
                        (hrw_score(key, &backend), backend.address)
                    })
                    .collect();
                everyone.sort_by(|a, b| b.0.total_cmp(&a.0));
                let top: Vec<SocketAddr> = everyone.iter().take(3).map(|(_, a)| *a).collect();
                assert_eq!(shard, top, "key {key}: the shard is the HRW top 3");
            }
        }
        for key in 0..64u64 {
            weights_moved_a_shard |= shard_of(&mut unweighted, key) != shard_of(&mut weighted, key);
        }
        assert!(
            weights_moved_a_shard,
            "the weighted ranking must differ from the unweighted one for some key"
        );
    }

    /// #524: a change of N moves a client only at the tail of its ranking.
    /// Adding a backend with k unchanged replaces at most the lowest-ranked
    /// member; adding one that makes k grow keeps every member; removing a
    /// non-member changes nothing, and removing a member keeps the others.
    ///
    /// TO SEE THIS RED: rank by list position instead of HRW score in
    /// `BackendList::compute_shard`; adding a backend then reshuffles shards
    /// that should not move.
    #[test]
    fn a_shard_changes_only_at_its_tail_when_backends_change() {
        let now = Instant::now();
        let extra = |port: u16| {
            Backend::new_at(
                &format!("extra-{port}"),
                SocketAddr::from(([127, 0, 0, 1], port)),
                None,
                None,
                None,
                now,
            )
        };
        for key in 0..128u64 {
            // 10% of 10 and of 11 both give k = max(2, ceil(1.0 | 1.1)) = 2,
            // so k stays 2 across the add.
            let mut list = sharded_list(
                10,
                LoadBalancingAlgorithms::RoundRobin,
                sharding(10, 8, ShardMode::Fallback),
            );
            let before = shard_of(&mut list, key);
            list.add_backend(extra(21_000));
            let after = shard_of(&mut list, key);
            let lost: Vec<_> = before.iter().filter(|a| !after.contains(a)).collect();
            assert!(lost.len() <= 1, "key {key}: at most one member displaced");
            if let Some(lost) = lost.first() {
                assert_eq!(
                    Some(*lost),
                    before.last(),
                    "key {key}: only the lowest-ranked member may be displaced"
                );
            }

            // k grows with N: every member stays.
            let mut list = sharded_list(
                10,
                LoadBalancingAlgorithms::RoundRobin,
                sharding(20, 8, ShardMode::Fallback),
            );
            let before = shard_of(&mut list, key);
            list.add_backend(extra(21_001));
            let after = shard_of(&mut list, key);
            assert_eq!((before.len(), after.len()), (2, 3));
            assert!(
                before.iter().all(|a| after.contains(a)),
                "key {key}: a growing shard keeps its members"
            );

            // Removing a non-member changes nothing; removing a member keeps
            // the others.
            let mut list = sharded_list(
                10,
                LoadBalancingAlgorithms::RoundRobin,
                sharding(20, 8, ShardMode::Fallback),
            );
            let before = shard_of(&mut list, key);
            let outsider = list
                .backends
                .iter()
                .map(|b| b.borrow().address)
                .find(|a| !before.contains(a))
                .expect("a shard of 2 among 10 leaves outsiders");
            // `sharded_list` names each backend after its port.
            let id_of = |address: &SocketAddr| format!("shard-{}", address.port() - 20_000);
            assert!(list.remove_backend(&id_of(&outsider), &outsider));
            assert_eq!(shard_of(&mut list, key), before, "key {key}");
            assert!(list.remove_backend(&id_of(&before[0]), &before[0]));
            assert!(
                shard_of(&mut list, key).contains(&before[1]),
                "key {key}: removing one member keeps the other"
            );
        }
    }

    /// #524: every selection of a keyed client stays in its shard, under a
    /// policy that would otherwise visit every backend.
    #[test]
    fn a_sharded_selection_stays_in_the_shard() {
        let now = Instant::now();
        for policy in [
            LoadBalancingAlgorithms::RoundRobin,
            LoadBalancingAlgorithms::LeastLoaded,
            LoadBalancingAlgorithms::Random,
            LoadBalancingAlgorithms::Hrw,
        ] {
            let mut list = sharded_list(8, policy, sharding(25, 8, ShardMode::Fallback));
            for key in 0..32u64 {
                let shard = shard_of(&mut list, key);
                for _ in 0..8 {
                    let (picked, outcome) = list.select_with_key(Some(key), now);
                    let picked = picked.expect("a healthy shard selects").borrow().address;
                    assert_eq!(outcome, ShardOutcome::InShard);
                    assert!(
                        shard.contains(&picked),
                        "{policy:?} key {key}: {picked} is outside {shard:?}"
                    );
                }
            }
            // No key, or fewer primaries than the threshold: not sharded.
            assert_eq!(list.select_with_key(None, now).1, ShardOutcome::Unsharded);
            let mut small = sharded_list(7, policy, sharding(25, 8, ShardMode::Fallback));
            assert_eq!(
                small.select_with_key(Some(1), now).1,
                ShardOutcome::Unsharded
            );
        }
    }

    /// Put every member of `key`'s shard out of selection, as a failed
    /// connection does: its retry policy enters its back-off window.
    fn fail_shard(list: &mut BackendList, key: u64) -> Vec<SocketAddr> {
        let shard = shard_of(list, key);
        let now = Instant::now();
        for backend in &list.backends {
            let mut backend = backend.borrow_mut();
            if shard.contains(&backend.address) {
                backend.retry_policy.fail(now, &mut rand::rng());
            }
        }
        shard
    }

    /// #524: with its whole shard down, `STRICT` selects nothing although the
    /// rest of the cluster is healthy, and `FALLBACK` spills over to a backend
    /// outside the shard.
    ///
    /// TO SEE THIS RED: in `BackendList::select_with_key`, spill over in both
    /// modes (drop the `strict` early return); the strict selection then
    /// finds a backend outside the shard.
    #[test]
    fn an_exhausted_shard_refuses_in_strict_and_spills_in_fallback() {
        let now = Instant::now();
        for key in 0..32u64 {
            let mut strict = sharded_list(
                8,
                LoadBalancingAlgorithms::RoundRobin,
                sharding(25, 8, ShardMode::Strict),
            );
            fail_shard(&mut strict, key);
            let (picked, outcome) = strict.select_with_key(Some(key), now);
            assert!(picked.is_none(), "key {key}: strict never leaves the shard");
            assert_eq!(outcome, ShardOutcome::Exhausted);

            let mut fallback = sharded_list(
                8,
                LoadBalancingAlgorithms::RoundRobin,
                sharding(25, 8, ShardMode::Fallback),
            );
            let shard = fail_shard(&mut fallback, key);
            let (picked, outcome) = fallback.select_with_key(Some(key), now);
            let picked = picked.expect("fallback spills over").borrow().address;
            assert_eq!(outcome, ShardOutcome::SpilledOver);
            assert!(
                !shard.contains(&picked),
                "key {key}: the spill leaves the shard"
            );
        }
    }

    /// #524: a strict shard fails open inside itself only. When no backend of
    /// the whole cluster passes its health check (the fail-open regime), a
    /// strict selection still picks a shard member.
    #[test]
    fn a_strict_shard_fails_open_inside_itself() {
        let now = Instant::now();
        for key in 0..16u64 {
            let mut list = sharded_list(
                8,
                LoadBalancingAlgorithms::RoundRobin,
                sharding(25, 8, ShardMode::Strict),
            );
            let shard = shard_of(&mut list, key);
            for backend in &list.backends {
                backend.borrow_mut().health.status = HealthStatus::Unhealthy;
            }
            let (picked, outcome) = list.select_with_key(Some(key), now);
            let picked = picked.expect("fail-open still routes").borrow().address;
            assert!(
                shard.contains(&picked),
                "key {key}: fail-open stays in the shard"
            );
            assert_eq!(outcome, ShardOutcome::InShard);
        }
    }

    /// Fail every member of `key`'s shard by health check, as a probe does:
    /// they stay `Normal` with an `OKAY` retry policy, so fail-open may still
    /// pick them.
    fn unhealthy_shard(list: &mut BackendList, key: u64) -> Vec<SocketAddr> {
        let shard = shard_of(list, key);
        for backend in &list.backends {
            let mut backend = backend.borrow_mut();
            if shard.contains(&backend.address) {
                backend.health.status = HealthStatus::Unhealthy;
            }
        }
        shard
    }

    /// #524 review L3: `STRICT` refuses when its shard fails its health
    /// checks while primary backends outside it are healthy — the fail-open
    /// regime is not reached, because the cluster is not all down.
    ///
    /// TO SEE THIS RED: make the `primaries_can_open` guard of
    /// `BackendList::select_with_key` false; the strict shard then fails open
    /// and picks one of its unhealthy members.
    #[test]
    fn a_strict_shard_failing_health_checks_refuses_while_others_are_healthy() {
        let now = Instant::now();
        for key in 0..32u64 {
            let mut list = sharded_list(
                8,
                LoadBalancingAlgorithms::RoundRobin,
                sharding(25, 8, ShardMode::Strict),
            );
            unhealthy_shard(&mut list, key);
            let (picked, outcome) = list.select_with_key(Some(key), now);
            assert!(
                picked.is_none(),
                "key {key}: strict must refuse, not fail open"
            );
            assert_eq!(outcome, ShardOutcome::Exhausted);
        }
    }

    /// #524 review M1: backups sit outside every shard, so a healthy backup
    /// must not decide a strict shard's fate. With every primary failing its
    /// health checks, a strict shard fails open inside itself whether or not
    /// a backup is healthy.
    ///
    /// TO SEE THIS RED: count the backup tier in `primaries_can_open`
    /// (`available != 0 || <any backup can open>`); the healthy backup then
    /// turns the fail-open into a refusal.
    #[test]
    fn a_healthy_backup_does_not_turn_a_strict_fail_open_into_a_refusal() {
        let now = Instant::now();
        for key in 0..32u64 {
            let mut list = sharded_list(
                8,
                LoadBalancingAlgorithms::RoundRobin,
                sharding(25, 8, ShardMode::Strict),
            );
            let shard = shard_of(&mut list, key);
            for backend in &list.backends {
                backend.borrow_mut().health.status = HealthStatus::Unhealthy;
            }
            list.add_backend(Backend::new_at(
                "healthy-backup",
                SocketAddr::from(([127, 0, 0, 1], 23_000)),
                None,
                None,
                Some(true),
                now,
            ));
            let (picked, outcome) = list.select_with_key(Some(key), now);
            let picked = picked
                .expect("a strict shard fails open inside itself")
                .borrow()
                .address;
            assert!(
                shard.contains(&picked),
                "key {key}: never the backup, never outside"
            );
            assert_eq!(outcome, ShardOutcome::InShard);
        }
    }

    /// #524 review L2: in `FALLBACK`, fail-open over the whole cluster can
    /// pick a member of the exhausted shard; that pick stayed in the shard
    /// and must not count as a spill-over.
    ///
    /// TO SEE THIS RED: drop the `settle_spill_outcome` call after the
    /// fail-open pick in `BackendList::select_with_key`; an in-shard pick is
    /// then reported `SpilledOver`.
    #[test]
    fn a_fallback_fail_open_pick_inside_the_shard_is_not_a_spill_over() {
        let now = Instant::now();
        let key = 3;
        let mut list = sharded_list(
            8,
            LoadBalancingAlgorithms::RoundRobin,
            sharding(25, 8, ShardMode::Fallback),
        );
        let shard = shard_of(&mut list, key);
        for backend in &list.backends {
            backend.borrow_mut().health.status = HealthStatus::Unhealthy;
        }
        let (mut in_shard, mut outside) = (0, 0);
        // Round-robin over the fail-open set visits every backend in 8 picks.
        for _ in 0..8 {
            let (picked, outcome) = list.select_with_key(Some(key), now);
            let picked = picked.expect("fail-open routes").borrow().address;
            if shard.contains(&picked) {
                assert_eq!(outcome, ShardOutcome::InShard, "{picked} is a shard member");
                in_shard += 1;
            } else {
                assert_eq!(outcome, ShardOutcome::SpilledOver, "{picked} is outside");
                outside += 1;
            }
        }
        assert_eq!(
            (in_shard, outside),
            (2, 6),
            "round-robin visits every backend once"
        );
    }

    /// A backend without a `sticky_id` is named in the cookie by its backend
    /// id, and found by it; one that has a `sticky_id` is found by that value
    /// alone. At its cap, the first is skipped as a sticky backend.
    ///
    /// TO SEE THIS RED: compare the cookie with `sticky_id` alone in
    /// `BackendList::find_sticky`, or in `BackendList::sticky_at_cap`.
    #[test]
    fn a_backend_without_a_sticky_id_is_found_by_its_backend_id() {
        let address = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
        let cluster = "sticky-by-backend-id";
        let now = Instant::now();
        let mut map = BackendMap::with_seed(24);
        map.set_load_balancing_policy_for_cluster(
            cluster,
            LoadBalancingAlgorithms::RoundRobin,
            None,
        );
        map.add_backend(
            cluster,
            Backend::new(
                "named",
                address(9320),
                Some("cookie".to_owned()),
                None,
                None,
            ),
        );
        map.add_backend(
            cluster,
            Backend::new("unnamed", address(9321), None, None, None).with_max_connections(Some(4)),
        );
        {
            let list = map.backends.get_mut(cluster).expect("the cluster exists");
            for (cookie, found) in [
                ("cookie", Some(address(9320))),
                ("named", None),
                ("unnamed", Some(address(9321))),
            ] {
                assert_eq!(
                    list.find_sticky(cookie, now).map(|b| b.borrow().address),
                    found,
                    "cookie {cookie:?}"
                );
            }
        }

        // Round-robin alone would take the other backend every other time.
        for _ in 0..4 {
            let reserved = map
                .reserve_sticky_backend(cluster, "unnamed", None, now)
                .expect("the backend has room");
            assert_eq!(reserved.borrow().address, address(9321));
        }
        assert!(
            map.backends[cluster].sticky_at_cap("unnamed", now, &[]),
            "four connections fill the backend the cookie names"
        );
        assert_eq!(
            map.reserve_sticky_backend(cluster, "unnamed", None, now)
                .expect("the other backend has room")
                .borrow()
                .address,
            address(9320),
            "a client whose backend is full is served by another one"
        );
    }

    /// A cookie that is the `sticky_id` of one backend stays with it when the
    /// backend id of another one, which has no `sticky_id`, is the same value.
    ///
    /// TO SEE THIS RED: in `BackendList::find_sticky`, look for the first
    /// backend whose `Backend::sticky_cookie` is the cookie.
    #[test]
    fn a_sticky_id_wins_over_the_backend_id_of_another_backend() {
        let address = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
        let mut list = BackendList::new();
        list.add_backend(Backend::new("shared", address(9330), None, None, None));
        list.add_backend(Backend::new(
            "other",
            address(9331),
            Some("shared".to_owned()),
            None,
            None,
        ));
        assert_eq!(
            list.find_sticky("shared", Instant::now())
                .map(|backend| backend.borrow().address),
            Some(address(9331))
        );
    }

    /// #524: a sticky cookie naming a live backend wins, even outside the
    /// client's shard.
    #[test]
    fn a_sticky_backend_outside_the_shard_wins() {
        let now = Instant::now();
        let key = 7;
        let mut map = BackendMap::with_seed(524);
        map.set_load_balancing_policy_for_cluster(
            "sharded",
            LoadBalancingAlgorithms::RoundRobin,
            None,
        );
        for index in 0..8u16 {
            map.add_backend(
                "sharded",
                Backend::new_at(
                    &format!("shard-{index}"),
                    SocketAddr::from(([127, 0, 0, 1], 22_000 + index)),
                    Some(format!("sticky-{index}")),
                    None,
                    None,
                    now,
                ),
            );
        }
        map.set_shuffle_sharding_for_cluster("sharded", sharding(25, 8, ShardMode::Strict));
        let list = map.backends.get_mut("sharded").expect("the cluster exists");
        let shard = shard_of(list, key);
        let outsider = list
            .backends
            .iter()
            .find(|b| !shard.contains(&b.borrow().address))
            .map(|b| {
                b.borrow()
                    .sticky_id
                    .clone()
                    .expect("every backend has a sticky id")
            })
            .expect("a shard of 2 among 8 leaves outsiders");
        let reserved = map
            .reserve_sticky_backend("sharded", &outsider, Some(key), now)
            .expect("the sticky backend is live");
        assert_eq!(
            reserved.borrow().sticky_id.as_deref(),
            Some(outsider.as_str())
        );
        assert!(!shard.contains(&reserved.borrow().address));
    }

    /// #524: a sharded selection allocates nothing: the scores, the shard and
    /// the candidates live in buffers `add_backend` reserved.
    ///
    /// TO SEE THIS RED: collect the shard into a fresh `Vec` in
    /// `BackendList::compute_shard`; each selection then allocates.
    #[test]
    fn a_sharded_selection_allocates_nothing() {
        use std::hint::black_box;

        use crate::test_allocations::allocations;

        let now = Instant::now();
        let mut list = sharded_list(
            16,
            LoadBalancingAlgorithms::LeastLoaded,
            sharding(25, 8, ShardMode::Fallback),
        );
        // Warm-up: the first selection may settle lazily built policy state.
        drop(list.select_with_key(Some(0), now));
        let mut allocated = 0;
        for key in 0..256u64 {
            let before = allocations();
            let picked = black_box(&mut list).select_with_key(black_box(Some(key)), now);
            allocated += allocations() - before;
            assert_eq!(picked.1, ShardOutcome::InShard);
        }
        assert_eq!(
            allocated, 0,
            "256 sharded selections made {allocated} allocations"
        );
    }

    // ----- #1986: `fail_open = false` -----

    /// The `backends.fail_open` and `backends.fail_closed` counters of this
    /// test thread. `METRICS` is thread-local and may be shared with other
    /// tests libtest runs on the thread, so callers compare deltas.
    fn fail_counters() -> (i64, i64) {
        use crate::socket::tests::proxy_count;
        (
            proxy_count(names::backend::FAIL_OPEN),
            proxy_count(names::backend::FAIL_CLOSED),
        )
    }

    /// Two primary backends a probe marked down, `Normal` with a fresh retry
    /// policy: the fail-open regime. `fail_open` is left at the list's
    /// default when `None`.
    fn every_backend_down(fail_open: Option<bool>) -> BackendList {
        let mut list = BackendList::with_seed(1986);
        list.add_backend(unhealthy_backend("b1", 9031));
        list.add_backend(unhealthy_backend("b2", 9032));
        if let Some(fail_open) = fail_open {
            list.set_fail_open(fail_open);
        }
        list
    }

    /// Unset and `true` keep the historical behaviour: every backend down,
    /// the selection still routes, counted as fail-open only.
    #[test]
    fn fail_open_unset_or_true_still_routes_when_every_backend_is_down() {
        let now = Instant::now();
        for setting in [None, Some(true)] {
            let mut list = every_backend_down(setting);
            assert!(list.fail_open(), "{setting:?}: the list fails open");
            let (open, closed) = fail_counters();
            assert!(
                list.next_available_backend(now).is_some(),
                "{setting:?}: fail-open routes"
            );
            assert_eq!(fail_counters(), (open + 1, closed), "{setting:?}");
            assert!(list.fail_open_warned && !list.fail_closed_warned);
        }
    }

    /// `false` refuses every selection of the regime, counts each refusal,
    /// latches its `warn!` once, and routes again from the first selection
    /// after a backend is marked up.
    ///
    /// TO SEE THIS RED: delete the `if !self.fail_open` branch of
    /// `BackendList::select_tiers`; the selection fails open and picks.
    #[test]
    fn fail_open_false_refuses_counts_and_recovers() {
        let now = Instant::now();
        let mut list = every_backend_down(Some(false));
        let (open, closed) = fail_counters();
        for attempt in 0..3 {
            assert!(
                list.next_available_backend(now).is_none(),
                "attempt {attempt}: fail-closed selects nothing"
            );
            assert!(list.fail_closed_warned, "the first refusal latches");
            assert!(!list.fail_open_warned, "nothing failed open");
        }
        assert_eq!(
            fail_counters(),
            (open, closed + 3),
            "each refusal counts once"
        );

        list.backends[1].borrow_mut().health.status = HealthStatus::Healthy;
        let picked = list
            .next_available_backend(now)
            .expect("the backend marked up serves at once");
        assert_eq!(picked.borrow().backend_id, "b2");
        assert!(
            !list.fail_closed_warned,
            "recovery clears the latch, so the next episode logs again"
        );
        assert_eq!(fail_counters(), (open, closed + 3), "a pick is no refusal");
    }

    /// The refusal comes before the policy is consulted, so it holds under
    /// every load-balancing algorithm, keyed or not.
    #[test]
    fn fail_open_false_refuses_under_every_policy() {
        let now = Instant::now();
        for policy in [
            LoadBalancingAlgorithms::RoundRobin,
            LoadBalancingAlgorithms::Random,
            LoadBalancingAlgorithms::LeastLoaded,
            LoadBalancingAlgorithms::PowerOfTwo,
            LoadBalancingAlgorithms::Hrw,
            LoadBalancingAlgorithms::Maglev,
        ] {
            let mut list = sharded_list(4, policy, None);
            list.set_fail_open(false);
            for backend in &list.backends {
                backend.borrow_mut().health.status = HealthStatus::Unhealthy;
            }
            for key in [None, Some(7)] {
                let (picked, outcome) = list.select_with_key(key, now);
                assert!(picked.is_none(), "{policy:?} {key:?}: refused");
                assert_eq!(outcome, ShardOutcome::Unsharded);
            }
        }
    }

    /// A healthy backup is not the fail-open regime: `false` still routes to
    /// it, and refuses once the backup is down too.
    #[test]
    fn fail_open_false_routes_to_a_healthy_backup_then_refuses_without_it() {
        let now = Instant::now();
        let mut list = every_backend_down(Some(false));
        list.add_backend(Backend::new_at(
            "backup",
            SocketAddr::from(([127, 0, 0, 1], 9033)),
            None,
            None,
            Some(true),
            now,
        ));
        let (open, closed) = fail_counters();
        let picked = list
            .next_available_backend(now)
            .expect("the backup tier serves");
        assert_eq!(picked.borrow().backend_id, "backup");
        assert_eq!(fail_counters(), (open, closed), "not the regime");

        list.backends[2].borrow_mut().health.record_failure(1);
        assert!(list.next_available_backend(now).is_none());
        assert_eq!(fail_counters(), (open, closed + 1));
    }

    /// With every backend held by its retry policy as well, fail-open has
    /// nothing to route to either: the selection is empty whatever the
    /// setting, and `backends.fail_closed` does not count it.
    #[test]
    fn fail_open_false_does_not_count_a_regime_held_by_retry_back_off() {
        let now = Instant::now();
        let mut list = every_backend_down(Some(false));
        for backend in &list.backends {
            backend
                .borrow_mut()
                .retry_policy()
                .fail(now, &mut rand::rng());
        }
        let counters = fail_counters();
        assert!(list.next_available_backend(now).is_none());
        assert_eq!(fail_counters(), counters, "fail-open would refuse too");
        assert!(!list.fail_closed_warned, "no refusal of its own to log");
    }

    /// A retry's exclusion cannot reach fail-open behind `false`: the second,
    /// unexcluding pass of `select_with_key_excluding` refuses as well, and
    /// the refusal counts once.
    #[test]
    fn fail_open_false_refuses_an_excluding_selection() {
        let now = Instant::now();
        let mut list = every_backend_down(Some(false));
        let exclude = [list.backends[0].borrow().address];
        let (open, closed) = fail_counters();
        let (picked, outcome, capacity) =
            list.select_with_key_excluding(None, now, &exclude, RequestUnit::Request);
        assert!(picked.is_none());
        assert_eq!(outcome, ShardOutcome::Unsharded);
        assert_eq!(
            capacity,
            CapacityOutcome::Unconstrained,
            "a fail-closed refusal is a health refusal, not a capacity one"
        );
        assert_eq!(fail_counters(), (open, closed + 1));
    }

    /// `set_fail_open` takes effect from the next selection, and a change
    /// clears both latches; setting the same value again keeps them.
    #[test]
    fn set_fail_open_takes_effect_from_the_next_selection() {
        let now = Instant::now();
        let mut list = every_backend_down(None);
        assert!(list.next_available_backend(now).is_some());
        assert!(list.fail_open_warned);

        list.set_fail_open(false);
        assert!(
            !list.fail_open_warned,
            "a change clears the fail-open latch"
        );
        assert!(list.next_available_backend(now).is_none());
        assert!(list.fail_closed_warned);
        list.set_fail_open(false);
        assert!(list.fail_closed_warned, "the same value keeps the latch");

        list.set_fail_open(true);
        assert!(!list.fail_closed_warned, "a change clears the latch");
        assert!(list.next_available_backend(now).is_some());
    }

    /// `STRICT` fails open inside its shard by default; with `false` it
    /// refuses instead, reported as an exhausted shard and counted.
    ///
    /// TO SEE THIS RED: test `self.fail_open` only on the unsharded path of
    /// `BackendList::select_tiers`; a strict shard then still fails open.
    #[test]
    fn a_strict_shard_does_not_fail_open_inside_itself_when_fail_open_is_false() {
        let now = Instant::now();
        for key in 0..16u64 {
            let mut list = sharded_list(
                8,
                LoadBalancingAlgorithms::RoundRobin,
                sharding(25, 8, ShardMode::Strict),
            );
            list.set_fail_open(false);
            for backend in &list.backends {
                backend.borrow_mut().health.status = HealthStatus::Unhealthy;
            }
            let (open, closed) = fail_counters();
            let (picked, outcome) = list.select_with_key(Some(key), now);
            assert!(picked.is_none(), "key {key}: refused");
            assert_eq!(outcome, ShardOutcome::Exhausted, "key {key}");
            assert_eq!(fail_counters(), (open, closed + 1), "key {key}");
        }
    }

    /// Backups sit outside every shard, so they do not serve a strict shard
    /// whose primaries are all down, with `false` either.
    #[test]
    fn a_healthy_backup_does_not_serve_a_strict_shard_when_fail_open_is_false() {
        let now = Instant::now();
        let mut list = sharded_list(
            8,
            LoadBalancingAlgorithms::RoundRobin,
            sharding(25, 8, ShardMode::Strict),
        );
        list.set_fail_open(false);
        for backend in &list.backends {
            backend.borrow_mut().health.status = HealthStatus::Unhealthy;
        }
        list.add_backend(Backend::new_at(
            "healthy-backup",
            SocketAddr::from(([127, 0, 0, 1], 23_001)),
            None,
            None,
            Some(true),
            now,
        ));
        let (picked, outcome) = list.select_with_key(Some(5), now);
        assert!(picked.is_none());
        assert_eq!(outcome, ShardOutcome::Exhausted);
    }

    /// A strict shard refused while primaries outside it are healthy is shard
    /// isolation, not the fail-open regime: not counted as fail-closed.
    #[test]
    fn a_strict_refusal_outside_the_regime_is_not_counted_as_fail_closed() {
        let now = Instant::now();
        let key = 9;
        let mut list = sharded_list(
            8,
            LoadBalancingAlgorithms::RoundRobin,
            sharding(25, 8, ShardMode::Strict),
        );
        list.set_fail_open(false);
        unhealthy_shard(&mut list, key);
        let counters = fail_counters();
        let (picked, outcome) = list.select_with_key(Some(key), now);
        assert!(picked.is_none());
        assert_eq!(outcome, ShardOutcome::Exhausted);
        assert_eq!(fail_counters(), counters);
        assert!(!list.fail_closed_warned);
    }

    /// `FALLBACK` with `false` has no fail-open anywhere: neither over the
    /// whole cluster nor inside the shard. A healthy backend outside the
    /// shard still takes the spill-over.
    #[test]
    fn a_fallback_shard_has_no_fail_open_anywhere_when_fail_open_is_false() {
        let now = Instant::now();
        let mut list = sharded_list(
            8,
            LoadBalancingAlgorithms::RoundRobin,
            sharding(25, 8, ShardMode::Fallback),
        );
        list.set_fail_open(false);
        for backend in &list.backends {
            backend.borrow_mut().health.status = HealthStatus::Unhealthy;
        }
        let (open, closed) = fail_counters();
        for key in 0..16u64 {
            let (picked, outcome) = list.select_with_key(Some(key), now);
            assert!(picked.is_none(), "key {key}: refused");
            assert_eq!(outcome, ShardOutcome::SpilledOver, "key {key}");
        }
        assert_eq!(fail_counters(), (open, closed + 16));

        let key = 3;
        let shard = shard_of(&mut list, key);
        let outsider = list
            .backends
            .iter()
            .find(|backend| !shard.contains(&backend.borrow().address))
            .cloned()
            .expect("a backend outside the shard");
        outsider.borrow_mut().health.status = HealthStatus::Healthy;
        let (picked, outcome) = list.select_with_key(Some(key), now);
        assert!(Rc::ptr_eq(
            &picked.expect("the healthy outsider serves"),
            &outsider
        ));
        assert_eq!(outcome, ShardOutcome::SpilledOver);
    }

    /// Every `BackendMap` entry point refuses a fail-closed cluster without
    /// reserving or opening anything — TCP's connecting path, the mux's
    /// reservation, a sticky cookie naming a down backend, and UDP's
    /// `BackendSource` — and serves it again once `true` is set.
    #[test]
    fn every_backend_map_entry_point_refuses_a_fail_closed_cluster() {
        use crate::protocol::udp::BackendSource;

        let now = Instant::now();
        let mut map = BackendMap::with_seed(1986);
        let mut sticky = Backend::new(
            "b1",
            SocketAddr::from(([127, 0, 0, 1], 9041)),
            Some("sticky-b1".to_owned()),
            None,
            None,
        );
        sticky.health.record_failure(1);
        map.add_backend("closed", sticky);
        map.set_fail_open_for_cluster("closed", false);
        assert!(!map.backends["closed"].fail_open());

        let refused = |result: &Result<_, BackendError>| {
            matches!(result, Err(BackendError::NoBackendForCluster(_)))
        };
        assert!(refused(
            &map.backend_from_cluster_id(&kernel(), "closed", None, now)
                .map(|_| ())
        ));
        assert!(refused(
            &map.reserve_backend("closed", None, now).map(|_| ())
        ));
        assert!(refused(
            &map.reserve_sticky_backend("closed", "sticky-b1", None, now)
                .map(|_| ())
        ));
        assert!(refused(
            &map.backend_from_cluster_id_with_key("closed", Some(7), now)
                .map(|_| ())
        ));
        assert!(BackendSource::select(&mut map, "closed", Some(7), now).is_none());
        assert_eq!(
            map.backends["closed"].backends[0]
                .borrow()
                .active_connections,
            0,
            "a refusal reserves nothing"
        );

        map.set_fail_open_for_cluster("closed", true);
        assert!(map.reserve_backend("closed", None, now).is_ok());
    }
}

/// A retry skips the backends its request already failed to connect to,
/// under every load-balancing policy (sozu-proxy/sozu#1800).
#[cfg(test)]
mod exclusion_tests {
    use super::*;

    const POLICIES: [LoadBalancingAlgorithms; 6] = [
        LoadBalancingAlgorithms::RoundRobin,
        LoadBalancingAlgorithms::Random,
        LoadBalancingAlgorithms::LeastLoaded,
        LoadBalancingAlgorithms::PowerOfTwo,
        LoadBalancingAlgorithms::Hrw,
        LoadBalancingAlgorithms::Maglev,
    ];

    fn address(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// A list of `count` healthy backends on ports 9100.. under `policy`.
    fn list(policy: LoadBalancingAlgorithms, count: u16) -> BackendList {
        let mut list = BackendList::with_seed(7);
        for index in 0..count {
            list.add_backend(Backend::new(
                &format!("b{index}"),
                address(9100 + index),
                None,
                None,
                None,
            ));
        }
        list.set_load_balancing_policy(policy, None, 11);
        list
    }

    #[test]
    fn a_selection_never_returns_an_excluded_backend_under_any_policy() {
        let now = Instant::now();
        let exclude = [address(9100), address(9101), address(9102)];
        for policy in POLICIES {
            let mut list = list(policy, 4);
            for key in 0..32 {
                // HRW and Maglev pin on the key; the others ignore it.
                let (picked, _, _) =
                    list.select_with_key_excluding(Some(key), now, &exclude, RequestUnit::Request);
                let picked = picked
                    .expect("one backend is not excluded")
                    .borrow()
                    .address;
                assert_eq!(
                    picked,
                    address(9103),
                    "{policy:?} picked {picked}, which the request already tried"
                );
            }
        }
    }

    #[test]
    fn an_empty_exclusion_selects_exactly_as_before() {
        let now = Instant::now();
        for policy in POLICIES {
            let mut excluding = list(policy, 4);
            let mut plain = list(policy, 4);
            for key in 0..16 {
                let left = excluding
                    .select_with_key_excluding(Some(key), now, &[], RequestUnit::Request)
                    .0
                    .map(|backend| backend.borrow().address);
                let right = plain
                    .select_with_key(Some(key), now)
                    .0
                    .map(|backend| backend.borrow().address);
                assert_eq!(left, right, "{policy:?} diverged on key {key}");
            }
        }
    }

    #[test]
    fn excluding_every_backend_falls_back_to_the_plain_selection() {
        let now = Instant::now();
        let exclude = [address(9100), address(9101)];
        for policy in POLICIES {
            let mut list = list(policy, 2);
            let (picked, _, _) =
                list.select_with_key_excluding(Some(3), now, &exclude, RequestUnit::Request);
            assert!(
                picked.is_some(),
                "{policy:?}: a request that tried every backend retries one of them"
            );
        }
    }

    #[test]
    fn an_excluded_sticky_backend_is_not_followed() {
        let now = Instant::now();
        let mut map = BackendMap::with_seed(5);
        for index in 0..2u16 {
            map.add_backend(
                "cluster",
                Backend::new(
                    &format!("b{index}"),
                    address(9200 + index),
                    Some(format!("sticky{index}")),
                    None,
                    None,
                ),
            );
        }
        let followed = map
            .reserve_sticky_backend_excluding("cluster", "sticky0", None, now, &[])
            .expect("a backend is selectable");
        assert_eq!(followed.borrow().address, address(9200));
        let skipped = map
            .reserve_sticky_backend_excluding("cluster", "sticky0", None, now, &[address(9200)])
            .expect("a backend is selectable");
        assert_eq!(
            skipped.borrow().address,
            address(9201),
            "the cookie names a backend the request already failed to reach"
        );
    }
}

/// Two backend ids at one address share that address's load, under every
/// policy: the address is one candidate, whatever the number of ids
/// configured on it.
#[cfg(test)]
mod same_address_tests {
    use super::*;
    use crate::load_balancing::affinity_key_from_value;

    const POLICIES: [LoadBalancingAlgorithms; 6] = [
        LoadBalancingAlgorithms::RoundRobin,
        LoadBalancingAlgorithms::Random,
        LoadBalancingAlgorithms::LeastLoaded,
        LoadBalancingAlgorithms::PowerOfTwo,
        LoadBalancingAlgorithms::Hrw,
        LoadBalancingAlgorithms::Maglev,
    ];

    /// Picks per measured distribution.
    const PICKS: u32 = 20_000;

    const SHARED: SocketAddr = SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
        9300,
    );
    const OTHER: SocketAddr = SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
        9301,
    );

    fn weighted(id: &str, address: SocketAddr, weight: Option<i32>) -> Backend {
        Backend::new(
            id,
            address,
            None,
            weight.map(|weight| LoadBalancingParams { weight }),
            None,
        )
    }

    /// `a` and `b` at [`SHARED`], `c` at [`OTHER`], in that list order.
    fn shared_list(policy: LoadBalancingAlgorithms, a: Backend, b: Backend) -> BackendList {
        let mut list = BackendList::with_seed(1839);
        list.add_backend(a);
        list.add_backend(b);
        list.add_backend(weighted("c", OTHER, None));
        list.set_load_balancing_policy(policy, Some(LoadMetric::Connections), 1839);
        list
    }

    fn equal_list(policy: LoadBalancingAlgorithms) -> BackendList {
        shared_list(
            policy,
            weighted("a", SHARED, None),
            weighted("b", SHARED, None),
        )
    }

    /// Run [`PICKS`] selections and return the picked backend ids. A
    /// load-aware policy sees each pick as one more open connection, and an
    /// affinity policy sees a fresh, well-spread client key per pick.
    fn picks(list: &mut BackendList) -> Vec<String> {
        let now = Instant::now();
        (0..PICKS)
            .map(|index| {
                let key = affinity_key_from_value(&index.to_le_bytes());
                let picked = list
                    .next_available_backend_with_key(Some(key), now)
                    .expect("three healthy backends");
                let mut picked = picked.borrow_mut();
                picked.active_connections += 1;
                picked.backend_id.to_owned()
            })
            .collect()
    }

    fn share_of(ids: &[String], wanted: &[&str]) -> f64 {
        ids.iter()
            .filter(|id| wanted.contains(&id.as_str()))
            .count() as f64
            / ids.len() as f64
    }

    /// The decision of 2026-10-04: one address, one share. Two ids at one
    /// address and one id at another, equal weights: each address takes
    /// half the selections, as HRW already gave it.
    ///
    /// TO SEE THIS RED: remove the `collapse_shared_addresses` calls from
    /// `BackendList::select_tiers`; round robin, random, least loaded and
    /// power of two then give the shared address two thirds.
    #[test]
    fn a_shared_address_takes_the_share_of_one_backend_under_every_policy() {
        let skewed: Vec<String> = POLICIES
            .into_iter()
            .filter_map(|policy| {
                let mut list = equal_list(policy);
                let shared = share_of(&picks(&mut list), &["a", "b"]);
                (!(0.47..=0.53).contains(&shared)).then(|| format!("{policy:?}: {shared:.3}"))
            })
            .collect();
        assert!(
            skewed.is_empty(),
            "the shared address did not take 1/2 of the selections under {skewed:?}"
        );
    }

    /// The shared address is served by its first id in list order when the
    /// weights are equal: the second id is never picked while the first can
    /// take a connection.
    #[test]
    fn the_first_id_at_a_shared_address_represents_it() {
        for policy in POLICIES {
            let mut list = equal_list(policy);
            let ids = picks(&mut list);
            assert!(
                ids.iter().all(|id| id != "b"),
                "{policy:?} picked the second id of the shared address"
            );
            assert!(ids.iter().any(|id| id == "a"), "{policy:?} never picked a");
        }
    }

    /// A down id never serves its address: its eligible sibling does, and
    /// the address keeps the share of one backend.
    #[test]
    fn a_down_id_yields_its_address_to_an_eligible_sibling() {
        for policy in POLICIES {
            let mut down = weighted("a", SHARED, None);
            down.health.record_failure(1);
            assert!(!down.health.is_healthy());
            let mut list = shared_list(policy, down, weighted("b", SHARED, None));
            let ids = picks(&mut list);
            assert!(
                ids.iter().all(|id| id != "a"),
                "{policy:?} picked the unhealthy id"
            );
            let shared = share_of(&ids, &["b"]);
            assert!(
                (0.47..=0.53).contains(&shared),
                "{policy:?} gave the shared address {shared:.3} of the selections, not 1/2"
            );
        }
    }

    /// Unequal weights at one address: the heaviest id represents it, as the
    /// HRW score — monotonic in weight for one address — has always decided.
    #[test]
    fn the_heaviest_id_at_a_shared_address_represents_it() {
        for policy in POLICIES {
            let mut list = shared_list(
                policy,
                weighted("a", SHARED, Some(50)),
                weighted("b", SHARED, Some(200)),
            );
            let ids = picks(&mut list);
            assert!(
                ids.iter().all(|id| id != "a"),
                "{policy:?} picked the lighter id of the shared address"
            );
        }
    }

    /// A shard counts addresses, not ids: eight addresses, one carrying two
    /// ids, at 25% make shards of two addresses, and a shard that holds the
    /// shared address holds both its ids, so the sibling of a down
    /// representative still serves inside the shard.
    #[test]
    fn a_shard_counts_a_shared_address_once_and_holds_all_its_ids() {
        let mut list = BackendList::with_seed(524);
        list.set_load_balancing_policy(LoadBalancingAlgorithms::Hrw, None, 524);
        for index in 0..8u16 {
            list.add_backend(Backend::new(
                &format!("shard-{index}"),
                SocketAddr::from(([127, 0, 0, 1], 20_000 + index)),
                None,
                None,
                None,
            ));
        }
        let shared = SocketAddr::from(([127, 0, 0, 1], 20_000));
        list.add_backend(Backend::new("shard-0-bis", shared, None, None, None));
        list.set_shuffle_sharding(Some(ShuffleSharding {
            percent: 25,
            min_backends: 4,
            mode: ShardMode::Fallback,
        }));

        let mut holding_shared = 0;
        for key in 0..256u64 {
            assert!(list.compute_shard(Some(key)), "the list must shard");
            let mut addresses: Vec<SocketAddr> = list
                .shard
                .iter()
                .map(|&index| list.backends[index].borrow().address)
                .collect();
            let ids = addresses.len();
            addresses.sort_unstable();
            addresses.dedup();
            assert_eq!(addresses.len(), 2, "key {key}: a shard holds two addresses");
            if addresses.contains(&shared) {
                holding_shared += 1;
                assert_eq!(ids, 3, "key {key}: the shared address brings both ids");
            } else {
                assert_eq!(ids, 2, "key {key}: one id per unshared address");
            }
        }
        assert!(
            holding_shared > 0,
            "some shard must hold the shared address"
        );
    }

    /// `LEAST_LOADED` and `POWER_OF_TWO` read an address's load as the sum
    /// over its ids: the representative `a` is idle, but its sibling `b`
    /// carries 5 connections, so the address weighs 5 against `c`'s 3 and
    /// `c` is picked.
    #[test]
    fn a_load_aware_policy_reads_the_load_of_the_whole_address() {
        let now = Instant::now();
        for policy in [
            LoadBalancingAlgorithms::LeastLoaded,
            LoadBalancingAlgorithms::PowerOfTwo,
        ] {
            let mut list = equal_list(policy);
            list.backends[1].borrow_mut().active_connections = 5;
            list.backends[2].borrow_mut().active_connections = 3;
            for key in 0..64 {
                let picked = list
                    .next_available_backend_with_key(Some(key), now)
                    .expect("three healthy backends");
                assert_eq!(
                    picked.borrow().backend_id,
                    "c",
                    "{policy:?} compared the representative's own load, not its address's"
                );
            }
        }
    }

    /// Under `REQUEST_LATENCY` too, the requests in flight are those of the address: `a` has
    /// none, its sibling `b` has sixty, and `c`, which answers as fast, has three. So `c` gets
    /// more of the next ones, about three out of four.
    ///
    /// TO SEE THIS RED: read `active_requests` of the representative alone in
    /// `LatencyShares::of` (`crates/proto/src/load_balancing.rs`).
    #[test]
    fn request_latency_reads_the_requests_of_the_whole_address() {
        let now = Instant::now();
        for policy in [
            LoadBalancingAlgorithms::LeastLoaded,
            LoadBalancingAlgorithms::PowerOfTwo,
        ] {
            let mut list = equal_list(policy);
            list.set_load_balancing_policy(policy, Some(LoadMetric::RequestLatency), 1);
            for (backend, in_flight) in list.backends.iter().zip([0, 60, 3]) {
                let mut backend = backend.borrow_mut();
                backend.active_requests = in_flight;
                backend.request_latency.requests_sent(in_flight + 1);
                backend.request_latency.asked(now);
                backend
                    .request_latency
                    .answered(Duration::from_millis(20), now);
            }
            let picked = (0..64).filter(|&key| {
                let picked = list.next_available_backend_with_key(Some(key), now);
                picked.is_some_and(|picked| picked.borrow().backend_id == "c")
            });
            let picked = picked.count();
            assert!((42..=58).contains(&picked), "{policy:?}: {picked} of 64");
        }
    }

    /// The cost guard: one shared pair among 1000 backends costs a selection
    /// a few units of shared-address work (`SIBLING_STEPS`: one per
    /// representative comparison or sibling-ring step), not one per
    /// candidate. A scan of the candidates per candidate costs a million.
    ///
    /// TO SEE THIS RED: replace the ring walk in
    /// `BackendList::collapse_shared_addresses` with
    /// `candidates.iter().any(|&other| outranks_at_address(..))`.
    #[test]
    fn one_shared_pair_costs_a_selection_constant_work() {
        use crate::load_balancing::SIBLING_STEPS;

        let now = Instant::now();
        // Built once: the debug-only invariant sweep after each insertion is
        // quadratic in the list, so a list per case would dominate the run.
        let mut list = BackendList::with_seed(1856);
        for index in 0..1000u16 {
            let address = SocketAddr::from(([10, (index >> 8) as u8, index as u8, 1], 8080));
            list.add_backend(Backend::new(
                &format!("b{index}"),
                address,
                None,
                None,
                None,
            ));
        }
        let shared = SocketAddr::from(([10, 0, 0, 1], 8080));
        list.add_backend(Backend::new("dup", shared, None, None, None));
        for sharded in [false, true] {
            list.set_shuffle_sharding(sharded.then_some(ShuffleSharding {
                percent: 25,
                min_backends: 8,
                mode: ShardMode::Fallback,
            }));
            for policy in POLICIES {
                list.set_load_balancing_policy(policy, Some(LoadMetric::Connections), 1856);
                let mut worst = 0;
                for key in 0..64u64 {
                    SIBLING_STEPS.with(|steps| steps.set(0));
                    assert!(list.select_with_key(Some(key), now).0.is_some());
                    worst = worst.max(SIBLING_STEPS.with(|steps| steps.get()));
                }
                assert!(
                    worst <= 8,
                    "{policy:?} (sharded: {sharded}) spent {worst} steps on one shared pair"
                );
            }
        }
    }

    /// `backends` is public: a library user may push or pop a backend
    /// without `add_backend`/`remove_backend`, leaving the sibling state of
    /// another length. Selection must then neither panic nor index a stale
    /// ring, under every policy, sharded or not.
    #[test]
    fn a_list_edited_directly_still_selects_without_panicking() {
        let now = Instant::now();
        let sharding = Some(ShuffleSharding {
            percent: 50,
            min_backends: 2,
            mode: ShardMode::Fallback,
        });
        for policy in POLICIES {
            for sharded in [false, true] {
                // Grown: a pushed sibling of the shared address, and a
                // pushed backend at a new address.
                let mut grown = equal_list(policy);
                grown.set_shuffle_sharding(sharded.then_some(sharding).flatten());
                for (id, port) in [("pushed-sibling", 9300), ("pushed", 9302)] {
                    let address = SocketAddr::from(([127, 0, 0, 1], port));
                    grown
                        .backends
                        .push(Rc::new(RefCell::new(weighted(id, address, None))));
                }
                // Shrunk: the last backend popped, the ring still covers it.
                let mut shrunk = equal_list(policy);
                shrunk.set_shuffle_sharding(sharded.then_some(sharding).flatten());
                shrunk.backends.pop();
                for list in [&mut grown, &mut shrunk] {
                    for key in 0..64 {
                        assert!(
                            list.select_with_key(Some(key), now).0.is_some(),
                            "{policy:?} (sharded: {sharded}) selected nothing"
                        );
                    }
                }
            }
        }
    }

    /// Collapsing allocates nothing: the scratch buffer is reserved on the
    /// control plane like the candidate buffer.
    #[test]
    fn a_selection_over_a_shared_address_allocates_nothing() {
        use std::hint::black_box;

        use crate::test_allocations::allocations;

        let now = Instant::now();
        for policy in POLICIES {
            let mut list = equal_list(policy);
            drop(list.select_with_key(Some(0), now));
            let mut allocated = 0;
            for key in 0..256u64 {
                let before = allocations();
                let picked = black_box(&mut list).select_with_key(black_box(Some(key)), now);
                allocated += allocations() - before;
                assert!(picked.0.is_some());
            }
            assert_eq!(
                allocated, 0,
                "{policy:?}: 256 selections made {allocated} allocations"
            );
        }
    }

    /// Nor does comparing latencies, or timing a request.
    #[test]
    fn a_selection_by_request_latency_allocates_nothing() {
        use std::hint::black_box;

        use crate::test_allocations::allocations;

        let now = Instant::now();
        for policy in [
            LoadBalancingAlgorithms::LeastLoaded,
            LoadBalancingAlgorithms::PowerOfTwo,
        ] {
            let mut list = equal_list(policy);
            list.set_load_balancing_policy(policy, Some(LoadMetric::RequestLatency), 1);
            let before = allocations();
            for key in 0..256u64 {
                let (picked, _) = black_box(&mut list).select_with_key(black_box(Some(key)), now);
                let picked = picked.expect("three healthy backends");
                let mut backend = picked.borrow_mut();
                backend.request_latency.requests_sent(1);
                backend.request_latency.asked(now);
                let took = Duration::from_micros(key + 1);
                backend.request_latency.answered(took, now);
            }
            assert_eq!(allocations() - before, 0, "{policy:?}");
        }
    }
}

#[cfg(test)]
mod unix_path_tests {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixListener,
        path::PathBuf,
        time::Instant,
    };

    use mio::net::TcpStream;

    use super::*;
    use crate::network::connect_backend;

    /// A filesystem socket path unique to this test process and `tag`.
    fn socket_path(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("sozu-lib-{tag}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// Wait for the nonblocking `stream` to finish connecting, then echo a
    /// payload through `listener` and back.
    fn assert_round_trip(stream: TcpStream, listener: &UnixListener) {
        let (mut accepted, _) = listener.accept().expect("the dial reaches the listener");
        let mut stream = std::net::TcpStream::from(std::os::fd::OwnedFd::from(stream));
        stream.set_nonblocking(false).unwrap();
        stream.write_all(b"ping").unwrap();
        let mut received = [0u8; 4];
        accepted.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"ping");
        accepted.write_all(b"pong").unwrap();
        stream.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"pong");
    }

    #[test]
    fn a_unix_path_backend_dials_its_socket_not_its_address() {
        let path = socket_path("dial");
        let listener = UnixListener::bind(&path).unwrap();
        // Nothing listens on this port: a TCP dial would be refused.
        let unused: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let stream = connect_backend(unused, path.to_str()).expect("dial the unix socket");
        assert_eq!(
            socket2::SockRef::from(&stream).domain().unwrap(),
            socket2::Domain::UNIX
        );
        assert_round_trip(stream, &listener);
        std::fs::remove_file(&path).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_abstract_unix_path_backend_dials_the_abstract_namespace() {
        use std::os::linux::net::SocketAddrExt;
        let name = format!("sozu-lib-abstract-{}", std::process::id());
        let address = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&address).unwrap();
        let unused: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let stream = connect_backend(unused, Some(&format!("@{name}"))).unwrap();
        assert_round_trip(stream, &listener);
    }

    #[test]
    fn a_missing_unix_socket_is_a_failed_connect() {
        let mut backend = Backend::new("b", "127.0.0.1:1".parse().unwrap(), None, None, None)
            .with_unix_path(Some(socket_path("missing").to_str().unwrap().to_owned()));
        let mut rng = StdRng::seed_from_u64(0);
        let error = backend
            .try_connect(&kernel(), Instant::now(), &mut rng)
            .expect_err("no socket file means no connection");
        assert!(matches!(error, BackendError::MioConnection(_)));
        assert_eq!(backend.failures, 1);
        assert_eq!(backend.active_connections, 0);
    }

    #[test]
    fn a_unix_backend_connects_through_try_connect() {
        let path = socket_path("try-connect");
        let listener = UnixListener::bind(&path).unwrap();
        let mut backend = Backend::new("b", "127.0.0.1:1".parse().unwrap(), None, None, None)
            .with_unix_path(Some(path.to_str().unwrap().to_owned()));
        let mut rng = StdRng::seed_from_u64(0);
        let stream = backend
            .try_connect(&kernel(), Instant::now(), &mut rng)
            .unwrap();
        assert_eq!(backend.active_connections, 1);
        assert_eq!(backend.failures, 0);
        assert_round_trip(stream.into(), &listener);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn re_adding_a_backend_updates_its_unix_path() {
        let address: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let mut list = BackendList::new();
        list.add_backend(Backend::new("b", address, None, None, None));
        list.add_backend(
            Backend::new("b", address, None, None, None)
                .with_unix_path(Some("/run/b.sock".to_owned())),
        );
        assert_eq!(list.backends.len(), 1);
        assert_eq!(
            list.backends[0].borrow().unix_path.as_deref(),
            Some("/run/b.sock")
        );
    }
}

/// Per-backend connection caps (sozu-proxy/sozu#1984): a backend at its
/// `max_connections` is a candidate of no selection path, and a cluster whose
/// usable backends are all at their cap refuses without failing open.
#[cfg(test)]
pub(crate) mod max_connections_tests {
    use sozu_command::proto::command::{
        QueryMetricsOptions, filtered_metrics::Inner, response_content::ContentType,
    };

    use super::*;
    use crate::metrics::METRICS;

    const POLICIES: [LoadBalancingAlgorithms; 6] = [
        LoadBalancingAlgorithms::RoundRobin,
        LoadBalancingAlgorithms::Random,
        LoadBalancingAlgorithms::LeastLoaded,
        LoadBalancingAlgorithms::PowerOfTwo,
        LoadBalancingAlgorithms::Hrw,
        LoadBalancingAlgorithms::Maglev,
    ];

    fn address(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn backend(index: u16) -> Backend {
        Backend::new(
            &format!("b{index}"),
            address(9300 + index),
            None,
            None,
            None,
        )
    }

    /// A list of `count` healthy backends on ports 9300.. under `policy`.
    fn list(policy: LoadBalancingAlgorithms, count: u16) -> BackendList {
        let mut list = BackendList::with_seed(1984);
        for index in 0..count {
            list.add_backend(backend(index));
        }
        list.set_load_balancing_policy(policy, Some(LoadMetric::Connections), 1984);
        list
    }

    /// Give the backend at `position` a cap of `cap` and fill it.
    fn fill(list: &BackendList, position: usize, cap: u32) {
        let mut backend = list.backends[position].borrow_mut();
        backend.max_connections = Some(cap);
        backend.active_connections = cap as usize;
    }

    fn mark_unhealthy(list: &BackendList, position: usize) {
        list.backends[position]
            .borrow_mut()
            .health
            .record_failure(1);
    }

    fn picked_address(picked: Option<Rc<RefCell<Backend>>>) -> Option<SocketAddr> {
        picked.map(|backend| backend.borrow().address)
    }

    /// The cluster-labelled counter `name` of `cluster_id` on this thread's
    /// metrics, `0` when the cluster has none yet.
    pub(crate) fn cluster_count(cluster_id: &str, name: &str) -> i64 {
        let Ok(response) = METRICS.with(|metrics| {
            metrics.borrow_mut().query(&QueryMetricsOptions {
                metric_names: vec![name.to_owned()],
                cluster_ids: vec![cluster_id.to_owned()],
                backend_ids: vec![],
                list: false,
                no_clusters: false,
                workers: false,
            })
        }) else {
            return 0;
        };
        let Some(ContentType::WorkerMetrics(worker)) = response.content_type else {
            return 0;
        };
        worker
            .clusters
            .get(cluster_id)
            .and_then(|cluster| cluster.cluster.get(name))
            .and_then(|metric| match metric.inner {
                Some(Inner::Count(value)) => Some(value),
                _ => None,
            })
            .unwrap_or(0)
    }

    fn no_available_backends_events(cluster_id: &str) -> usize {
        server::QUEUE.with(|queue| {
            queue
                .borrow()
                .iter()
                .filter(|response| {
                    matches!(
                        response.content.as_ref().and_then(|c| c.content_type.as_ref()),
                        Some(ContentType::Event(event))
                            if event.kind == EventKind::NoAvailableBackends as i32
                                && event.cluster_id.as_deref() == Some(cluster_id)
                    )
                })
                .count()
        })
    }

    #[test]
    fn the_connection_limit_resolves_backend_then_cluster_and_zero_is_unlimited() {
        let cases = [
            (None, None, None),
            (None, Some(0), None),
            (None, Some(3), Some(3)),
            (Some(0), Some(3), None),
            (Some(2), Some(3), Some(2)),
            (Some(5), None, Some(5)),
            (Some(5), Some(0), Some(5)),
        ];
        for (own, cluster_default, expected) in cases {
            let backend = backend(0).with_max_connections(own);
            assert_eq!(
                backend.connection_limit(cluster_default),
                expected,
                "backend {own:?} under cluster {cluster_default:?}"
            );
        }

        let mut backend = backend(0).with_max_connections(Some(2));
        assert!(backend.has_connection_room(None));
        backend.active_connections = 1;
        assert!(backend.has_connection_room(None));
        backend.active_connections = 2;
        assert!(!backend.has_connection_room(None), "at its cap");
        backend.max_connections = None;
        assert!(backend.has_connection_room(None), "uncapped never fills");
        assert!(
            !backend.has_connection_room(Some(2)),
            "the cluster default caps it"
        );
        backend.max_connections = Some(0);
        assert!(
            backend.has_connection_room(Some(2)),
            "an explicit 0 is unlimited under a capped cluster"
        );
    }

    /// TO SEE THIS RED: return `self.candidates.len()` at the top of
    /// `BackendList::retain_candidates_with_room`.
    #[test]
    fn no_policy_ever_selects_a_backend_at_its_cap() {
        let now = Instant::now();
        for policy in POLICIES {
            let mut list = list(policy, 3);
            fill(&list, 0, 1);
            for key in 0..64 {
                let (picked, _, capacity) =
                    list.select_with_key_excluding(Some(key), now, &[], RequestUnit::Request);
                let picked = picked_address(picked).expect("two backends have room");
                assert_ne!(picked, address(9300), "{policy:?} picked a full backend");
                assert!(
                    matches!(
                        capacity,
                        CapacityOutcome::SkippedFull | CapacityOutcome::Unconstrained
                    ),
                    "{policy:?}: a pick is never an all-full refusal"
                );
            }
            // The cluster default caps the backends without their own value.
            list.set_max_connections_per_backend(Some(1));
            list.backends[1].borrow_mut().active_connections = 1;
            for key in 0..64 {
                let (picked, _, _) =
                    list.select_with_key_excluding(Some(key), now, &[], RequestUnit::Request);
                assert_eq!(
                    picked_address(picked),
                    Some(address(9302)),
                    "{policy:?}: only the backend below its cap may be picked"
                );
            }
        }
    }

    /// Skipping a backend at its cap is exactly skipping a backend that is
    /// down: the same candidates reach the same policy state, so every
    /// policy picks the same backend. For HRW the full backend gives way to
    /// the next in the key's ranking, for Maglev to the next table entry, and
    /// every key whose backend has room stays where it was.
    #[test]
    fn a_full_backend_is_skipped_exactly_like_a_down_one() {
        let now = Instant::now();
        for policy in POLICIES {
            let mut capped = list(policy, 5);
            let mut down = list(policy, 5);
            fill(&capped, 2, 3);
            mark_unhealthy(&down, 2);
            for key in 0..256 {
                let left = picked_address(capped.select_with_key(Some(key), now).0);
                let right = picked_address(down.select_with_key(Some(key), now).0);
                assert_eq!(left, right, "{policy:?} diverged on key {key}");
                assert_ne!(left, Some(address(9302)));
            }
        }

        for policy in [
            LoadBalancingAlgorithms::Hrw,
            LoadBalancingAlgorithms::Maglev,
        ] {
            let mut free = list(policy, 5);
            let mut capped = list(policy, 5);
            fill(&capped, 2, 3);
            for key in 0..256 {
                let before = picked_address(free.select_with_key(Some(key), now).0);
                let after = picked_address(capped.select_with_key(Some(key), now).0);
                if before != Some(address(9302)) {
                    assert_eq!(
                        before, after,
                        "{policy:?}: key {key} moved although its backend has room"
                    );
                }
            }
        }
    }

    #[test]
    fn a_selection_with_no_cap_is_unchanged() {
        let now = Instant::now();
        for policy in POLICIES {
            let mut plain = list(policy, 4);
            let mut capped_high = list(policy, 4);
            capped_high.set_max_connections_per_backend(Some(1_000));
            for key in 0..64 {
                let (left, left_shard, left_capacity) =
                    plain.select_with_key_excluding(Some(key), now, &[], RequestUnit::Request);
                let (right, right_shard, right_capacity) = capped_high.select_with_key_excluding(
                    Some(key),
                    now,
                    &[],
                    RequestUnit::Request,
                );
                assert_eq!(picked_address(left), picked_address(right), "{policy:?}");
                assert_eq!(left_shard, right_shard);
                assert_eq!(left_capacity, CapacityOutcome::Unconstrained);
                assert_eq!(right_capacity, CapacityOutcome::Unconstrained);
            }
        }
    }

    /// TO SEE THIS RED: drop the `if skipped_full` refusal before the
    /// fail-open regime in `BackendList::select_tiers`.
    #[test]
    fn every_backend_full_refuses_instead_of_failing_open() {
        let now = Instant::now();
        let mut list = list(LoadBalancingAlgorithms::RoundRobin, 2);
        fill(&list, 0, 2);
        // The other backend is down but Normal with a fresh retry policy:
        // exactly what fail-open would route to.
        mark_unhealthy(&list, 1);
        for _ in 0..8 {
            let (picked, shard, capacity) =
                list.select_with_key_excluding(None, now, &[], RequestUnit::Request);
            assert!(picked.is_none(), "a busy cluster must not fail open");
            assert_eq!(shard, ShardOutcome::Unsharded);
            assert_eq!(capacity, CapacityOutcome::AllFull);
        }
        assert!(
            !list.fail_open_warned,
            "the fail-open regime was never entered"
        );
        // Not a health event: the full backend stays up and untouched.
        let full = list.backends[0].borrow();
        assert!(full.is_available() && full.can_open(now));
        assert_eq!(full.failures, 0);
        assert_eq!(full.active_connections, 2);
    }

    #[test]
    fn fail_open_skips_backends_at_their_cap() {
        let now = Instant::now();
        let mut list = list(LoadBalancingAlgorithms::RoundRobin, 3);
        for position in 0..3 {
            mark_unhealthy(&list, position);
        }
        fill(&list, 0, 1);
        for _ in 0..16 {
            let (picked, _, capacity) =
                list.select_with_key_excluding(None, now, &[], RequestUnit::Request);
            let picked = picked_address(picked).expect("fail-open has two backends with room");
            assert_ne!(picked, address(9300), "fail-open picked a full backend");
            assert_eq!(capacity, CapacityOutcome::SkippedFull);
        }
        assert!(list.fail_open_warned);

        fill(&list, 1, 1);
        fill(&list, 2, 1);
        let (picked, _, capacity) =
            list.select_with_key_excluding(None, now, &[], RequestUnit::Request);
        assert!(picked.is_none());
        assert_eq!(capacity, CapacityOutcome::AllFull);
    }

    #[test]
    fn full_primaries_overflow_to_a_backup() {
        let now = Instant::now();
        let mut list = list(LoadBalancingAlgorithms::Random, 2);
        list.add_backend(Backend::new(
            "backup",
            address(9399),
            None,
            None,
            Some(true),
        ));
        fill(&list, 0, 1);
        fill(&list, 1, 1);
        let (picked, _, capacity) =
            list.select_with_key_excluding(None, now, &[], RequestUnit::Request);
        assert_eq!(picked_address(picked), Some(address(9399)));
        assert_eq!(capacity, CapacityOutcome::SkippedFull);

        // A primary with room again wins over the backup.
        list.backends[1].borrow_mut().active_connections = 0;
        let (picked, _, _) = list.select_with_key_excluding(None, now, &[], RequestUnit::Request);
        assert_eq!(picked_address(picked), Some(address(9301)));

        // The backup full too: nothing left with room.
        fill(&list, 1, 1);
        fill(&list, 2, 1);
        let (picked, _, capacity) =
            list.select_with_key_excluding(None, now, &[], RequestUnit::Request);
        assert!(picked.is_none());
        assert_eq!(capacity, CapacityOutcome::AllFull);
    }

    #[test]
    fn a_retry_excluding_its_backend_still_respects_the_cap() {
        let now = Instant::now();
        let mut list = list(LoadBalancingAlgorithms::RoundRobin, 2);
        fill(&list, 0, 1);
        // The request already failed on b1, the only backend with room: the
        // retry goes back to it rather than to the full one.
        for _ in 0..4 {
            let (picked, _, capacity) =
                list.select_with_key_excluding(None, now, &[address(9301)], RequestUnit::Request);
            assert_eq!(picked_address(picked), Some(address(9301)));
            assert_eq!(capacity, CapacityOutcome::SkippedFull);
        }
        fill(&list, 1, 1);
        let (picked, _, capacity) =
            list.select_with_key_excluding(None, now, &[address(9301)], RequestUnit::Request);
        assert!(picked.is_none());
        assert_eq!(capacity, CapacityOutcome::AllFull);
    }

    /// `n` primaries on ports 20000.., sharded at 25% from 4 backends.
    fn sharded(mode: ShardMode) -> BackendList {
        let mut list = BackendList::with_seed(524);
        list.set_load_balancing_policy(LoadBalancingAlgorithms::Random, None, 524);
        for index in 0..8u16 {
            list.add_backend(Backend::new(
                &format!("shard-{index}"),
                SocketAddr::from(([127, 0, 0, 1], 20_000 + index)),
                None,
                None,
                None,
            ));
        }
        list.set_shuffle_sharding(Some(ShuffleSharding {
            percent: 25,
            min_backends: 4,
            mode,
        }));
        list
    }

    #[test]
    fn a_full_shard_spills_over_under_fallback_and_refuses_under_strict() {
        let now = Instant::now();
        let key = 42;
        for mode in [ShardMode::Fallback, ShardMode::Strict] {
            let mut list = sharded(mode);
            assert!(list.compute_shard(Some(key)));
            let members = list.shard.to_owned();
            assert_eq!(members.len(), 2, "25% of 8 backends");
            // A shard member with room keeps the selection in the shard.
            fill(&list, members[0], 1);
            for _ in 0..8 {
                let (picked, shard, capacity) =
                    list.select_with_key_excluding(Some(key), now, &[], RequestUnit::Request);
                let picked = picked.expect("one shard member has room");
                assert!(Rc::ptr_eq(&picked, &list.backends[members[1]]));
                assert_eq!(shard, ShardOutcome::InShard);
                assert_eq!(capacity, CapacityOutcome::SkippedFull);
            }
            fill(&list, members[1], 1);
            let (picked, shard, capacity) =
                list.select_with_key_excluding(Some(key), now, &[], RequestUnit::Request);
            match mode {
                ShardMode::Fallback => {
                    let picked = picked.expect("FALLBACK spills over to a backend with room");
                    assert!(
                        !members
                            .iter()
                            .any(|&member| Rc::ptr_eq(&picked, &list.backends[member]))
                    );
                    assert_eq!(shard, ShardOutcome::SpilledOver);
                    assert_eq!(capacity, CapacityOutcome::SkippedFull);
                }
                ShardMode::Strict => {
                    assert!(picked.is_none(), "STRICT never leaves the shard");
                    assert_eq!(shard, ShardOutcome::Exhausted);
                    assert_eq!(capacity, CapacityOutcome::AllFull);
                    assert!(!list.fail_open_warned, "a full shard must not fail open");
                }
            }
        }
    }

    #[test]
    fn an_upsert_and_the_cluster_default_change_the_cap_in_place() {
        let mut list = list(LoadBalancingAlgorithms::RoundRobin, 1);
        assert_eq!(list.backends[0].borrow().max_connections, None);
        list.add_backend(backend(0).with_max_connections(Some(4)));
        assert_eq!(list.backends.len(), 1, "an upsert, not a second backend");
        assert_eq!(list.backends[0].borrow().max_connections, Some(4));
        list.backends[0].borrow_mut().active_connections = 3;
        // Lowering the cap closes nothing; the backend is just full.
        list.add_backend(backend(0).with_max_connections(Some(2)));
        let kept = list.backends[0].borrow();
        assert_eq!(
            kept.active_connections, 3,
            "the upsert keeps live connections"
        );
        assert!(!kept.has_connection_room(list.max_connections_per_backend()));
        drop(kept);
        list.add_backend(backend(0));
        assert_eq!(list.backends[0].borrow().max_connections, None);
        list.set_max_connections_per_backend(Some(3));
        assert!(
            !list.backends[0]
                .borrow()
                .has_connection_room(list.max_connections_per_backend())
        );
        list.set_max_connections_per_backend(None);
        assert!(
            list.backends[0]
                .borrow()
                .has_connection_room(list.max_connections_per_backend())
        );
    }

    /// TO SEE THIS RED: reserve on the backend `select_backend` returned
    /// without the cap filter, by returning `self.candidates.len()` at the
    /// top of `BackendList::retain_candidates_with_room`.
    #[test]
    fn reservations_never_exceed_the_cap_and_all_full_is_no_outage() {
        let cluster = "maxconn-reserve";
        let now = Instant::now();
        let mut map = BackendMap::with_seed(1984);
        map.set_load_balancing_policy_for_cluster(cluster, LoadBalancingAlgorithms::Random, None);
        map.set_max_connections_per_backend_for_cluster(cluster, Some(2));
        map.add_backend(cluster, backend(0));
        map.add_backend(cluster, backend(1));
        server::QUEUE.with(|queue| queue.borrow_mut().clear());
        let exhausted_before = cluster_count(cluster, names::backend::MAX_CONNECTIONS_EXHAUSTED);
        let skipped_before = cluster_count(cluster, names::backend::MAX_CONNECTIONS_SKIPPED);

        let mut reserved = Vec::new();
        for _ in 0..4 {
            reserved.push(
                map.reserve_backend(cluster, None, now)
                    .expect("room is left"),
            );
        }
        for backend in &map.backends[cluster].backends {
            assert_eq!(
                backend.borrow().active_connections,
                2,
                "each backend holds exactly its cap"
            );
        }
        for _ in 0..3 {
            assert!(matches!(
                map.reserve_backend(cluster, None, now),
                Err(BackendError::NoBackendForCluster(_))
            ));
        }
        assert_eq!(
            cluster_count(cluster, names::backend::MAX_CONNECTIONS_EXHAUSTED) - exhausted_before,
            3,
            "every all-full refusal is counted"
        );
        assert!(map.backends[cluster].all_full_warned);
        // Not a health event: no outage announced, no backend charged.
        assert_eq!(no_available_backends_events(cluster), 0);
        assert_eq!(
            map.backends[cluster].availability.get(),
            ClusterAvailability::Available
        );
        for backend in &map.backends[cluster].backends {
            let backend = backend.borrow();
            assert_eq!(backend.failures, 0);
            assert!(backend.can_open(now));
        }

        // One connection closes: its backend takes the next one.
        let released = reserved.pop().expect("four reservations");
        released.borrow_mut().dec_connections();
        let next = map.reserve_backend(cluster, None, now).expect("room again");
        assert!(Rc::ptr_eq(&next, &released));
        assert!(!map.backends[cluster].all_full_warned, "the episode ended");
        assert!(
            cluster_count(cluster, names::backend::MAX_CONNECTIONS_SKIPPED) - skipped_before >= 1,
            "the pick past the other, full backend is counted"
        );
    }

    #[test]
    fn a_sticky_client_falls_back_when_its_backend_is_full() {
        let cluster = "maxconn-sticky";
        let now = Instant::now();
        let mut map = BackendMap::with_seed(1984);
        map.set_load_balancing_policy_for_cluster(cluster, LoadBalancingAlgorithms::Random, None);
        map.add_backend(
            cluster,
            Backend::new("s0", address(9310), Some("s0".to_owned()), None, None)
                .with_max_connections(Some(1)),
        );
        map.add_backend(
            cluster,
            Backend::new("s1", address(9311), Some("s1".to_owned()), None, None),
        );
        let skipped_before = cluster_count(cluster, names::backend::MAX_CONNECTIONS_SKIPPED);

        let first = map
            .reserve_sticky_backend(cluster, "s0", None, now)
            .expect("s0 has room");
        assert_eq!(first.borrow().address, address(9310));
        for _ in 0..4 {
            let next = map
                .reserve_sticky_backend(cluster, "s0", None, now)
                .expect("s1 has room");
            assert_eq!(
                next.borrow().address,
                address(9311),
                "a full sticky backend sends its client to ordinary selection"
            );
        }
        assert_eq!(
            cluster_count(cluster, names::backend::MAX_CONNECTIONS_SKIPPED) - skipped_before,
            4
        );
        first.borrow_mut().dec_connections();
        let back = map
            .reserve_sticky_backend(cluster, "s0", None, now)
            .expect("s0 has room again");
        assert_eq!(back.borrow().address, address(9310));
    }

    /// The TCP path counts a connection once `connect(2)` started: the cap
    /// holds there too, and a full cluster is refused without a dial.
    #[test]
    fn the_connecting_path_stops_at_the_cap() {
        let cluster = "maxconn-tcp";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let now = Instant::now();
        let mut map = BackendMap::with_seed(1984);
        map.add_backend(
            cluster,
            Backend::new("t0", listener.local_addr().unwrap(), None, None, None)
                .with_max_connections(Some(1)),
        );
        let (held, _stream) = map
            .backend_from_cluster_id(&kernel(), cluster, None, now)
            .expect("the backend has room");
        assert_eq!(held.borrow().active_connections, 1);
        assert!(matches!(
            map.backend_from_cluster_id(&kernel(), cluster, None, now),
            Err(BackendError::NoBackendForCluster(_))
        ));
        assert_eq!(held.borrow().active_connections, 1, "no second dial");
        assert_eq!(
            held.borrow().failures,
            0,
            "a refusal is no connection failure"
        );
    }

    /// UDP flows open no backend connection and are not counted against the
    /// cap, so it never binds on the UDP selection path.
    #[test]
    fn udp_selection_ignores_the_cap() {
        let cluster = "maxconn-udp";
        let now = Instant::now();
        let mut map = BackendMap::with_seed(1984);
        map.set_max_connections_per_backend_for_cluster(cluster, Some(1));
        map.add_backend(cluster, backend(0));
        for key in 0..16 {
            assert_eq!(
                map.backend_from_cluster_id_with_key(cluster, Some(key), now)
                    .map(|(_, address)| address)
                    .ok(),
                Some(address(9300))
            );
        }
        assert_eq!(
            map.backends[cluster].backends[0]
                .borrow()
                .active_connections,
            0
        );
    }

    /// The flows a UDP selection weighs do not use up `max_connections`: a
    /// backend capped at one connection still takes a TCP or HTTP one with
    /// flows open on it.
    #[test]
    fn open_flows_leave_the_connection_cap_alone() {
        let list = list(LoadBalancingAlgorithms::LeastLoaded, 1);
        let mut backend = list.backends[0].borrow_mut();
        backend.max_connections = Some(1);
        for _ in 0..3 {
            backend.open_flow();
        }
        assert_eq!(backend.active_flows, 3);
        assert_eq!(backend.active_connections, 0);
        assert!(backend.has_connection_room(None));
        // A removed backend keeps the flows it was given until they end.
        backend.set_closing();
        backend.close_flow();
        assert_eq!(backend.active_flows, 2);
    }

    /// Two backend ids at one address are one server, so a UDP selection
    /// weighs the flows of both, as `LEAST_LOADED` does for connections.
    #[test]
    fn a_udp_selection_adds_up_the_flows_of_the_ids_at_one_address() {
        let cluster = "udp-shared-address";
        let now = Instant::now();
        let mut map = BackendMap::with_seed(1984);
        map.set_load_balancing_policy_for_cluster(
            cluster,
            LoadBalancingAlgorithms::LeastLoaded,
            None,
        );
        map.add_backend(cluster, backend(0));
        map.add_backend(
            cluster,
            Backend::new("other-id", address(9300), None, None, None),
        );
        map.add_backend(cluster, backend(1));
        for shared in &map.backends[cluster].backends[..2] {
            shared.borrow_mut().open_flow();
        }
        map.backends[cluster].backends[2].borrow_mut().open_flow();
        assert_eq!(
            map.backend_from_cluster_id_with_key(cluster, None, now)
                .map(|(_, address)| address)
                .ok(),
            Some(address(9301)),
            "one flow against two at the shared address"
        );
    }

    /// A connection at rest is one of the open ones, and no session holds it.
    #[test]
    fn a_connection_at_rest_is_open_and_not_in_use() {
        let mut backend = backend(0).with_max_connections(Some(2));
        for _ in 0..2 {
            backend.reserve_connection().expect("the backend is normal");
        }
        assert!(!backend.has_request_room(None), "two sessions fill it");

        let counts = |backend: &Backend| {
            (
                backend.active_connections,
                backend.connections_in_use(),
                backend.has_connection_room(None),
                backend.has_request_room(None),
            )
        };
        backend.rest_connection();
        assert_eq!(counts(&backend), (2, 1, false, true));
        backend.rest_connection();
        assert_eq!(counts(&backend), (2, 0, false, true));
        backend.resume_connection();
        assert_eq!(counts(&backend), (2, 1, false, true));
        assert_eq!(backend.dec_connections(), Some(1));
        assert_eq!(counts(&backend), (1, 0, true, true));

        // Its removal closes the one at rest, and nothing keeps it from its end.
        backend.set_closing();
        backend.resume_connection();
        assert_eq!(backend.dec_connections(), None);
        assert_eq!(backend.status, BackendStatus::Closed);
        assert_eq!(counts(&backend), (0, 0, true, true));
    }

    /// A backend at its cap takes a request while it has a connection for it:
    /// one at rest, or an HTTP/2 one of the session of the request with room for a
    /// stream. It takes no new connection for all that.
    ///
    /// TO SEE THIS RED: in `Demand::has_room`, ask for
    /// `Backend::has_connection_room` whatever the demand.
    #[test]
    fn a_full_backend_takes_a_request_that_needs_no_new_connection() {
        let now = Instant::now();
        let no_stream = |_: &Rc<RefCell<Backend>>| false;
        for policy in POLICIES {
            let mut list = list(policy, 2);
            fill(&list, 0, 3);
            fill(&list, 1, 3);
            let pick = |list: &mut BackendList, demand| {
                let (picked, _, capacity) = list.select_for(Some(7), now, &[], demand);
                (picked_address(picked), capacity)
            };
            let refused = (None, CapacityOutcome::AllFull);
            let second = (Some(address(9301)), CapacityOutcome::SkippedFull);
            let dial = Demand::Connection(RequestUnit::Request);
            assert_eq!(pick(&mut list, dial), refused, "{policy:?}");
            let request = Demand::Request(&no_stream);
            assert_eq!(pick(&mut list, request), refused, "{policy:?}");

            let holder = Rc::clone(&list.backends[1]);
            let has_stream_room = |backend: &Rc<RefCell<Backend>>| Rc::ptr_eq(backend, &holder);
            let request = Demand::Request(&has_stream_room);
            assert_eq!(pick(&mut list, request), second, "{policy:?}");

            list.backends[1].borrow_mut().rest_connection();
            let request = Demand::Request(&no_stream);
            assert_eq!(pick(&mut list, request), second, "{policy:?}");
            assert_eq!(pick(&mut list, dial), refused, "{policy:?}");
        }
    }

    /// The selection of a request reserves nothing. A cookie still leads to its
    /// backend when that one is at its cap with a connection at rest, and to
    /// another one when it has none.
    ///
    /// TO SEE THIS RED: call `BackendList::find_sticky` in `BackendMap::choose`.
    #[test]
    fn a_request_is_given_a_backend_without_a_reservation() {
        const CLUSTER: &str = "selected-for-a-request";
        let now = Instant::now();
        let no_stream = |_: &Rc<RefCell<Backend>>| false;
        let mut map = BackendMap::with_seed(124);
        let policy = LoadBalancingAlgorithms::RoundRobin;
        map.set_load_balancing_policy_for_cluster(CLUSTER, policy, None);
        for index in 0..2 {
            let backend = backend(index).with_max_connections(Some(1));
            map.add_backend(CLUSTER, backend);
        }
        let full = map
            .reserve_sticky_backend(CLUSTER, "b0", None, now)
            .expect("the backend has room");
        let select = |map: &mut BackendMap, cookie| {
            map.select_for_request(CLUSTER, cookie, None, now, &[], &no_stream)
                .map(|backend| backend.borrow().address)
                .ok()
        };

        for cookie in [Some("b0"), None] {
            assert_eq!(select(&mut map, cookie), Some(address(9301)), "{cookie:?}");
        }
        full.borrow_mut().rest_connection();
        for _ in 0..3 {
            // Round robin alone would give the other one in between.
            assert_eq!(select(&mut map, Some("b0")), Some(address(9300)));
        }
        // Under round robin, both serve the clients without a cookie.
        let without_cookie = [select(&mut map, None), select(&mut map, None)];
        assert!(without_cookie.contains(&Some(address(9300))));
        assert!(without_cookie.contains(&Some(address(9301))));
        let excluded = map
            .select_for_request(CLUSTER, Some("b0"), None, now, &[address(9300)], &no_stream)
            .expect("the other backend is free");
        assert_eq!(excluded.borrow().address, address(9301));

        assert_eq!(full.borrow().active_connections, 1, "nothing was reserved");
        assert_eq!(excluded.borrow().active_connections, 0);
        map.reserve_chosen(CLUSTER, &excluded)
            .expect("it is below its cap");
        assert_eq!(excluded.borrow().active_connections, 1);
        assert_eq!(select(&mut map, None), Some(address(9300)));
        full.borrow_mut().resume_connection();
        assert_eq!(select(&mut map, None), None, "both are full");
    }

    /// An update that sends the next dials elsewhere says so, for the
    /// connections that were dialed before it.
    ///
    /// TO SEE THIS RED: in `BackendList::add_backend`, raise the generation on
    /// each update, or on none.
    #[test]
    fn an_update_of_the_way_to_a_backend_raises_its_dial_generation() {
        let mut list = list(LoadBalancingAlgorithms::RoundRobin, 1);
        let generation = |list: &BackendList| list.backends[0].borrow().dial_generation;
        let socket = |path: &str| backend(0).with_unix_path(Some(path.to_owned()));
        for (update, expected) in [
            (backend(0), 0),
            (backend(0).with_max_connections(Some(3)), 0),
            (socket("/run/a.sock"), 1),
            (socket("/run/a.sock"), 1),
            (socket("/run/b.sock"), 2),
            (backend(0), 3),
        ] {
            let path = update.unix_path.clone();
            list.add_backend(update);
            assert_eq!(generation(&list), expected, "{path:?}");
            assert_eq!(list.backends[0].borrow().unix_path, path);
        }
    }
}

/// Passive failure detection (sozu-proxy/sozu#1985): the cluster's
/// `error_limit`, `on_error` and `observe` as a backend applies them.
#[cfg(test)]
mod passive_detection_tests {
    use std::time::Duration;

    use rand::{SeedableRng, rngs::StdRng};

    use super::*;

    /// Longer than any backoff window (`retry::MAX_BACKOFF_EXPONENT`).
    const PAST_ANY_WINDOW: Duration = Duration::from_secs(64);

    fn rng() -> StdRng {
        StdRng::seed_from_u64(0x1985)
    }

    fn detection(error_limit: u32, on_error: OnError, observe: ObserveMode) -> PassiveDetection {
        PassiveDetection {
            error_limit,
            on_error,
            observe,
        }
    }

    fn backend_with(passive: PassiveDetection, port: u16) -> Backend {
        let mut backend = Backend::new(
            &format!("b{port}"),
            format!("127.0.0.1:{port}").parse().unwrap(),
            None,
            None,
            None,
        );
        assert_eq!(
            backend.set_passive_detection(passive),
            PassiveTransition::Unchanged,
            "a fresh backend counted nothing, so taking a detection moves nothing"
        );
        backend
    }

    fn count(backend: &Backend) -> usize {
        backend.retry_policy.current_tries()
    }

    /// Without any of the three settings a backend behaves as every release
    /// before them: six failed connections take it down, nothing observed on
    /// an established connection counts, and a connection brings it back.
    ///
    /// TO SEE THIS RED: default `error_limit` to anything but 6, or `observe`
    /// to `layer4`.
    #[test]
    fn the_default_detection_is_the_historical_behaviour() {
        let mut rng = rng();
        let mut backend = Backend::new("b", "127.0.0.1:9901".parse().unwrap(), None, None, None);
        assert_eq!(backend.passive_detection(), PassiveDetection::default());
        assert_eq!(backend.retry_policy.max_tries(), 6);

        let mut now = Instant::now();
        for _ in 0..5 {
            let outcome = backend.record_observed_error(PassiveError::Layer7, now, &mut rng);
            assert_eq!(outcome.counted, None, "connect ignores a 5xx");
            let outcome = backend.record_observed_error(PassiveError::Layer4, now, &mut rng);
            assert_eq!(outcome.counted, None, "connect ignores a reset");
            let outcome = backend.record_connect_failure(now, &mut rng);
            assert_eq!(outcome.counted, Some(PassiveError::Connect));
            assert_eq!(outcome.transition, PassiveTransition::Unchanged);
            now += PAST_ANY_WINDOW;
        }
        let outcome = backend.record_connect_failure(now, &mut rng);
        assert_eq!(outcome.transition, PassiveTransition::Down, "the sixth one");
        assert!(!backend.is_available());
        assert!(!backend.is_marked_down(), "backoff never marks");
        assert!(
            backend.can_open(now + PAST_ANY_WINDOW),
            "backoff gives trial traffic once the window ends"
        );
        assert_eq!(backend.record_connect_success(now), PassiveTransition::Up);
        assert_eq!(count(&backend), 0);
    }

    /// A failed connection inside an open backoff window is not counted: the
    /// retry policy ignores it, and so does the `backend.passive.errors.connect`
    /// counter.
    #[test]
    fn a_connection_failure_inside_a_window_is_not_counted() {
        let mut rng = rng();
        let mut backend = backend_with(PassiveDetection::default(), 9902);
        let now = Instant::now();
        assert_eq!(
            backend.record_connect_failure(now, &mut rng).counted,
            Some(PassiveError::Connect)
        );
        let outcome = backend.record_connect_failure(now, &mut rng);
        assert_eq!(
            outcome.counted, None,
            "the window opened by the first is open"
        );
        assert_eq!(count(&backend), 1);
        assert_eq!(backend.failures, 2, "`failures` still sees every attempt");
    }

    /// `error_limit` replaces the hard-coded six.
    #[test]
    fn the_error_limit_sets_the_count_that_takes_a_backend_down() {
        let mut rng = rng();
        let mut backend = backend_with(detection(2, OnError::Backoff, ObserveMode::Connect), 9903);
        let now = Instant::now();
        assert_eq!(
            backend.record_connect_failure(now, &mut rng).transition,
            PassiveTransition::Unchanged
        );
        assert_eq!(
            backend
                .record_connect_failure(now + PAST_ANY_WINDOW, &mut rng)
                .transition,
            PassiveTransition::Down
        );
    }

    /// Under `layer7`, 5xx responses count, consecutively: no backoff window
    /// opens below the limit, a non-5xx response starts the count again, and
    /// the error that reaches the limit takes the backend down. A reset
    /// counts too, `layer7` including `layer4`.
    ///
    /// TO SEE THIS RED: open a window on every observed error
    /// (`RetryPolicy::record_error` calling `fail`); `can_open` then answers
    /// false after the first 5xx.
    #[test]
    fn layer7_counts_consecutive_5xx_and_a_good_response_restarts_the_count() {
        let mut rng = rng();
        let mut backend = backend_with(detection(3, OnError::Backoff, ObserveMode::Layer7), 9904);
        let now = Instant::now();

        for _ in 0..2 {
            let outcome = backend.record_observed_error(PassiveError::Layer7, now, &mut rng);
            assert_eq!(outcome.counted, Some(PassiveError::Layer7));
            assert_eq!(outcome.transition, PassiveTransition::Unchanged);
            assert!(backend.can_open(now), "no window below the limit");
        }
        assert_eq!(
            backend.record_observed_success(ObserveMode::Layer7, now),
            PassiveTransition::Unchanged
        );
        assert_eq!(count(&backend), 0, "a good response restarts the count");

        let outcome = backend.record_observed_error(PassiveError::Layer4, now, &mut rng);
        assert_eq!(
            outcome.counted,
            Some(PassiveError::Layer4),
            "layer7 includes layer4"
        );
        backend.record_observed_error(PassiveError::Layer7, now, &mut rng);
        let outcome = backend.record_observed_error(PassiveError::Layer7, now, &mut rng);
        assert_eq!(outcome.transition, PassiveTransition::Down);
        assert!(!backend.can_open(now), "the limit opens a backoff window");
        assert!(!backend.is_available());
        assert_eq!(
            backend.record_observed_success(ObserveMode::Layer7, now),
            PassiveTransition::Up,
            "a good response from the trial traffic brings it back"
        );
    }

    /// Under `layer4` and `layer7`, a connection that merely opened proves
    /// nothing: only a success at the observed level restarts the count.
    /// `layer4` does not count a 5xx, nor reset on a layer-7 success.
    #[test]
    fn under_layer4_only_a_layer4_success_restarts_the_count() {
        let mut rng = rng();
        let mut backend = backend_with(detection(3, OnError::Backoff, ObserveMode::Layer4), 9905);
        let now = Instant::now();

        backend.record_observed_error(PassiveError::Layer4, now, &mut rng);
        backend.record_observed_error(PassiveError::Layer4, now, &mut rng);
        assert_eq!(
            backend.record_connect_success(now),
            PassiveTransition::Unchanged
        );
        assert_eq!(
            count(&backend),
            2,
            "a connection does not restart the count"
        );
        assert_eq!(
            backend
                .record_observed_error(PassiveError::Layer7, now, &mut rng)
                .counted,
            None,
            "layer4 does not count a 5xx"
        );
        assert_eq!(
            backend.record_observed_success(ObserveMode::Layer7, now),
            PassiveTransition::Unchanged
        );
        assert_eq!(count(&backend), 2, "nor does a layer-7 success restart it");
        backend.record_observed_success(ObserveMode::Layer4, now);
        assert_eq!(count(&backend), 0, "a complete response does");

        // A failed connection still counts, and opens its window as before.
        let outcome = backend.record_connect_failure(now, &mut rng);
        assert_eq!(outcome.counted, Some(PassiveError::Connect));
        assert!(!backend.can_open(now));
    }

    /// `mark_down`: at the limit the backend leaves selection for good — no
    /// trial traffic when the window ends, no success lifts it — until the
    /// health check has passed `healthy_threshold` times in a row since the
    /// mark. Clearing it restarts the retry policy.
    ///
    /// TO SEE THIS RED: drop `self.marked_down` from `Backend::can_open`;
    /// the backend is then selectable again when its window ends.
    #[test]
    fn mark_down_holds_a_backend_until_its_health_check_passes() {
        let mut rng = rng();
        let mut backend = backend_with(detection(2, OnError::MarkDown, ObserveMode::Layer7), 9906);
        let now = Instant::now();
        // Probes that passed before the mark prove nothing.
        backend.health.record_success(2);
        backend.health.record_success(2);

        backend.record_observed_error(PassiveError::Layer7, now, &mut rng);
        let outcome = backend.record_observed_error(PassiveError::Layer7, now, &mut rng);
        assert_eq!(outcome.counted, Some(PassiveError::Layer7));
        assert_eq!(
            outcome.transition,
            PassiveTransition::MarkedDown { newly_down: true }
        );
        assert!(backend.is_marked_down());
        assert!(!backend.is_available());
        assert!(
            !backend.can_open(now + PAST_ANY_WINDOW),
            "a marked backend gets no trial traffic"
        );
        assert_eq!(
            backend.record_observed_success(ObserveMode::Layer7, now),
            PassiveTransition::Unchanged,
            "a response fail-open let through does not lift the mark"
        );
        assert!(backend.is_marked_down());
        assert!(
            !backend.clear_mark_on_health_check(2, now),
            "the streak before the mark does not count"
        );

        backend.health.record_success(2);
        assert!(
            !backend.clear_mark_on_health_check(2, now),
            "one probe of two"
        );
        backend.health.record_success(2);
        assert!(backend.clear_mark_on_health_check(2, now), "two in a row");
        assert!(!backend.is_marked_down());
        assert!(backend.is_available());
        assert!(backend.can_open(now));
        assert_eq!(count(&backend), 0, "the retry policy starts again");
    }

    /// Under `observe = connect`, `mark_down` ignores connection successes
    /// too: only the health check lifts the mark.
    #[test]
    fn a_marked_backend_ignores_a_connection_success() {
        let mut rng = rng();
        let mut backend = backend_with(detection(1, OnError::MarkDown, ObserveMode::Connect), 9907);
        let now = Instant::now();
        assert_eq!(
            backend.record_connect_failure(now, &mut rng).transition,
            PassiveTransition::MarkedDown { newly_down: true }
        );
        assert_eq!(
            backend.record_connect_success(now),
            PassiveTransition::Unchanged
        );
        assert!(backend.is_marked_down());
        assert!(!backend.can_open(now + PAST_ANY_WINDOW));
    }

    /// A marked backend stays a fail-open candidate: when no backend of the
    /// cluster can open, fail-open (Normal, retry policy OKAY) still reaches
    /// it. Configurable fail-open is #1986.
    #[test]
    fn fail_open_still_reaches_a_marked_backend() {
        let mut rng = rng();
        let passive = detection(1, OnError::MarkDown, ObserveMode::Layer7);
        let mut list = BackendList::new();
        list.passive = passive;
        list.add_backend(backend_with(passive, 9908));
        let now = Instant::now();
        let outcome = list.backends[0].borrow_mut().record_observed_error(
            PassiveError::Layer7,
            now,
            &mut rng,
        );
        assert_eq!(
            outcome.transition,
            PassiveTransition::MarkedDown { newly_down: true }
        );

        let later = now + PAST_ANY_WINDOW;
        assert!(
            list.available_backends(false, later).is_empty(),
            "the regular path skips a marked backend"
        );
        let picked = list
            .next_available_backend(later)
            .expect("fail-open must still reach the marked backend");
        assert!(picked.borrow().is_marked_down());
    }

    /// A cluster update reaches the backends the cluster already has, keeping
    /// what they counted: a lowered limit takes one down, a raised one brings
    /// it back, a switch to `mark_down` marks it, a switch back releases the
    /// mark. A backend added later takes the cluster's detection.
    #[test]
    fn a_cluster_update_applies_to_its_existing_backends() {
        let mut rng = rng();
        let cluster = "passive-update";
        let mut map = BackendMap::new();
        map.set_passive_detection_for_cluster(
            cluster,
            detection(6, OnError::Backoff, ObserveMode::Layer7),
        );
        map.add_backend(
            cluster,
            Backend::new("b1", "127.0.0.1:9909".parse().unwrap(), None, None, None),
        );
        let backend = Rc::clone(&map.backends[cluster].backends[0]);
        assert_eq!(
            backend.borrow().passive_detection().observe,
            ObserveMode::Layer7
        );
        let now = Instant::now();
        for _ in 0..3 {
            backend
                .borrow_mut()
                .record_observed_error(PassiveError::Layer7, now, &mut rng);
        }
        assert!(backend.borrow().is_available(), "three errors under six");

        map.set_passive_detection_for_cluster(
            cluster,
            detection(3, OnError::Backoff, ObserveMode::Layer7),
        );
        assert!(
            !backend.borrow().is_available(),
            "three errors at a limit of three"
        );
        assert_eq!(backend.borrow().retry_policy.max_tries(), 3);

        map.set_passive_detection_for_cluster(
            cluster,
            detection(10, OnError::Backoff, ObserveMode::Layer7),
        );
        assert!(backend.borrow().is_available(), "three errors under ten");
        assert_eq!(count(&backend.borrow()), 3, "the count survives the update");

        map.set_passive_detection_for_cluster(
            cluster,
            detection(3, OnError::MarkDown, ObserveMode::Layer7),
        );
        assert!(
            backend.borrow().is_marked_down(),
            "a down backend is marked"
        );

        map.set_passive_detection_for_cluster(
            cluster,
            detection(3, OnError::Backoff, ObserveMode::Layer7),
        );
        assert!(
            !backend.borrow().is_marked_down(),
            "backoff releases the mark"
        );
        assert!(
            backend.borrow().can_open(now + PAST_ANY_WINDOW),
            "and gives trial traffic again"
        );

        map.add_backend(
            cluster,
            Backend::new("b2", "127.0.0.1:9910".parse().unwrap(), None, None, None),
        );
        assert_eq!(
            map.backends[cluster].backends[1]
                .borrow()
                .passive_detection(),
            detection(3, OnError::Backoff, ObserveMode::Layer7),
            "a backend added later takes the cluster's detection"
        );
    }

    /// A mark waits for the health check, so the health check going away
    /// releases it rather than leave the backend out for good.
    #[test]
    fn removing_the_health_check_releases_a_mark() {
        let mut rng = rng();
        let cluster = "passive-no-check";
        let mut map = BackendMap::new();
        map.set_health_check_config(cluster, Some(HealthCheckConfig::default()));
        map.set_passive_detection_for_cluster(
            cluster,
            detection(1, OnError::MarkDown, ObserveMode::Layer4),
        );
        map.add_backend(
            cluster,
            Backend::new("b1", "127.0.0.1:9911".parse().unwrap(), None, None, None),
        );
        let backend = Rc::clone(&map.backends[cluster].backends[0]);
        let now = Instant::now();
        backend
            .borrow_mut()
            .record_observed_error(PassiveError::Layer4, now, &mut rng);
        assert!(backend.borrow().is_marked_down());

        map.set_health_check_config(cluster, None);
        assert!(!backend.borrow().is_marked_down());
        assert!(backend.borrow().is_available());
        assert!(backend.borrow().can_open(Instant::now()));
    }

    /// Values that slipped past validation are clamped or read as their
    /// default rather than trusted.
    #[test]
    fn from_cluster_clamps_what_validation_would_have_refused() {
        assert_eq!(
            PassiveDetection::from_cluster(None, None, None),
            PassiveDetection::default()
        );
        assert_eq!(
            PassiveDetection::from_cluster(Some(0), Some(42), Some(-1)),
            detection(1, OnError::Backoff, ObserveMode::Connect)
        );
        assert_eq!(
            PassiveDetection::from_cluster(
                Some(5000),
                Some(OnError::MarkDown as i32),
                Some(ObserveMode::Layer7 as i32)
            ),
            detection(
                sozu_command::config::MAX_ERROR_LIMIT,
                OnError::MarkDown,
                ObserveMode::Layer7
            )
        );
    }
}
