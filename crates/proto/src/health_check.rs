//! Non-blocking health checks for backends
//!
//! Health checks run within the single-threaded mio event loop using non-blocking TCP
//! connections. Each check cycle is triggered by a timer. For each backend with a
//! configured health check, we open a non-blocking TCP connection, then either:
//!
//! - `HealthCheckMode::Http`: send a minimal HTTP/1.1 (or h2c) GET or HEAD
//!   request, parse the response status and judge it against the accepted statuses;
//! - `HealthCheckMode::Tcp`: send nothing and count the probe as passed once the
//!   connection is established, then close it;
//! - `HealthCheckMode::Https` and `HealthCheckMode::Tls`: the same two inside TLS
//!   (`crates/proto/src/health_check/tls.rs`). The first sends its request once the
//!   backend is verified, the second passes there.
//!
//! The result updates the backend's health state accordingly.
//!
//! [`HealthChecker`] opens no socket and reads no clock. Its caller hands it the time
//! and a [`Network`]: the event loop of the worker in production, a network that
//! misbehaves on purpose in a simulation.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque, hash_map::DefaultHasher},
    fmt,
    hash::{Hash, Hasher},
    io,
    net::SocketAddr,
    rc::{Rc, Weak},
    sync::Arc,
    time::{Duration, Instant},
};

use rustls::{RootCertStore, time_provider::TimeProvider};
use sozu_command::{
    config::HEALTH_CHECK_MAX_HPACK_BLOCK,
    proto::command::{
        BackendTlsConfig, BackendTlsVerification, HealthCheckAlpn, HealthCheckConfig,
        HealthCheckMethod, HealthCheckMode, ProtectedHealthCheckPhase, WorkerResponse,
        request::RequestType,
    },
    secret::{ProtectedHeader, ProtectedHeaderSet, Zeroizing},
    state::{ClusterId, ConfigState},
};

use crate::metrics::names;
use crate::{
    Interest, Token,
    backends::{
        Backend, BackendMap, BackendStatus, PassiveTransition, publish_availability,
        publish_passive_outcome, push_health_event,
    },
    probe_schedule::ProbeSchedule,
    probe_tokens::ProbeTokens,
    protected_health_check::ProtectedWorker,
    protocol::mux::{
        hpack::Representation,
        parser::{
            FLAG_END_HEADERS, FLAG_PADDED, FLAG_PRIORITY, FRAME_HEADER_SIZE, FrameType,
            frame_header,
        },
        serializer::H2_PRI,
    },
    transport::{Network, Transport},
};

/// Canonical log envelope tag for the health-checker. Mirrors the
/// hyphenated, all-caps `MUX-H2`/`PROXY-RELAY`/`TLS-RESOLVER` convention.
/// The `log_context!()` macro is the single contact point — every
/// `info!`/`warn!`/`error!`/`debug!`/`trace!` in this module prefixes its
/// format string with `"{} ", log_context!()` so the regression guard at
/// `crates/proto/tests/log_layout.rs` recognises the tag.
macro_rules! log_context {
    () => {
        "HEALTH-CHECK"
    };
    ($cluster:expr) => {
        concat!("HEALTH-CHECK cluster=", $cluster)
    };
}

mod tls;

use tls::{TlsClient, TlsProbe, TlsRequest};
pub use tls::{TlsClientError, validate_tls_client};

/// Base of the dedicated mio token namespace used for health-check
/// sockets. Tokens are allocated in the range
/// `[HEALTH_CHECK_TOKEN_BASE, HEALTH_CHECK_TOKEN_BASE + HEALTH_CHECK_TOKEN_CAPACITY)`
/// so they never collide with slab-allocated session tokens (capped well
/// below `1 << 24` by `Worker::sessions::max_connections`) nor with the
/// mux GOAWAY sentinel `Token(usize::MAX)`.
const HEALTH_CHECK_TOKEN_BASE: usize = 1 << 24;
/// Maximum number of concurrent in-flight health-check sockets. The
/// allocator wraps modulo this capacity and skips slots that are still
/// in flight (see [`ProbeTokens::lend`]); exceeding it is a
/// programmer error and emits an `error!` rather than silently colliding.
const HEALTH_CHECK_TOKEN_CAPACITY: usize = 1 << 16;

/// How much of a response a probe reads before it gives up on it.
const MAX_HEALTH_RESPONSE_SIZE: usize = 4096;

/// How many TLS probes are launched in one turn of the event loop. A handshake costs
/// the worker a key exchange and the verification of a chain, some hundreds of
/// microseconds, and its sessions wait meanwhile (measured by
/// `crates/lib/benches/health_check_turn.rs`). The others wait in
/// `HealthChecker::launches` for the next turns.
const MAX_TLS_LAUNCHES_PER_TURN: usize = 32;

/// What the probes launched in one cycle of a cluster share, as the cycle found it:
/// a later change of the cluster applies from the next one on.
struct Cycle {
    cluster_id: ClusterId,
    /// Without its `tls`, which became [`Self::tls`]: each probe holds a copy of this.
    config: HealthCheckConfig,
    kind: ProbeKind,
    /// The immutable set of header values the probes send: later updates replace the
    /// set in the `BackendMap` and leave this one as it is.
    headers: ProtectedHeaderSet,
    /// Whether the probes speak HTTP/2: `alpn` when it is set, otherwise
    /// `cluster.http2`, the same backend-capability hint the mux router uses, so the
    /// probe wire format matches what the proxy will actually use to reach those
    /// backends. It chooses what TLS offers, the request and the parser together.
    h2c: bool,
    /// The TLS client of modes `HTTPS` and `TLS`.
    tls: Option<TlsClient>,
}

/// A backend to probe.
struct Target {
    backend_id: String,
    /// The address the probe dials ([`probe_address`]).
    address: SocketAddr,
    /// See [`InFlightCheck::backend`].
    backend: Weak<RefCell<Backend>>,
}

/// The TLS client of a cluster, as its check describes it.
#[derive(Debug)]
struct ClusterTls {
    built_from: BackendTlsConfig,
    /// `None` when it cannot be built: no probe is sent.
    client: Option<TlsClient>,
}

/// How far a probe went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeStage {
    Connect,
    Handshake,
    Response,
}

impl fmt::Display for ProbeStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ProbeStage::Connect => "connection",
            ProbeStage::Handshake => "TLS handshake",
            ProbeStage::Response => "response",
        })
    }
}

/// Why a probe failed, for the log line of a backend that goes DOWN. Fixed texts:
/// nothing that the backend sent, nor anything of the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeFailure {
    /// Refused, unreachable or reset.
    Connect,
    Timeout(ProbeStage),
    /// Expired, or signed by nobody the check trusts.
    Certificate,
    /// A good certificate, for another name or address.
    Name,
    /// The backend did not agree on the HTTP version of the request.
    Alpn,
    /// Anything else that `rustls` refuses, and the alerts of the backend.
    Tls,
    /// The backend left before the probe was over.
    Eof,
    /// It said more than a probe reads.
    TooLarge,
    /// A response whose status is not accepted, or that is not one.
    Status,
    /// This worker could not send it.
    Local,
}

impl fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ProbeFailure::Connect => "connection failed",
            ProbeFailure::Timeout(stage) => return write!(f, "timeout during the {stage}"),
            ProbeFailure::Certificate => "certificate not trusted",
            ProbeFailure::Name => "certificate for another name",
            ProbeFailure::Alpn => "HTTP version not agreed on",
            ProbeFailure::Tls => "TLS error",
            ProbeFailure::Eof => "connection closed early",
            ProbeFailure::TooLarge => "response too large",
            ProbeFailure::Status => "response not accepted",
            ProbeFailure::Local => "probe not sent",
        })
    }
}

/// The verdict on a response: `None` until enough of it arrived.
fn verdict(response: Option<bool>) -> Option<Result<(), ProbeFailure>> {
    let passes = response?;
    Some(if passes {
        Ok(())
    } else {
        Err(ProbeFailure::Status)
    })
}

/// Tracks an in-flight health check connection
struct InFlightCheck<S> {
    stream: S,
    token: Token,
    cluster_id: ClusterId,
    backend_id: String,
    /// The probed address: the backend's, or its IP with the health check's
    /// probe `port`. Logs only; the result goes to `backend`.
    address: SocketAddr,
    /// The backend incarnation this probe was launched for. The result
    /// applies to it only while it is still in the cluster's list, so a
    /// probe that outlives a `RemoveBackend` (and a re-add of the same id
    /// and address) never mutates the replacement (#1821).
    backend: Weak<RefCell<Backend>>,
    started_at: Instant,
    timeout: Duration,
    request_bytes: Option<Zeroizing<Vec<u8>>>,
    write_offset: usize,
    response_buf: Vec<u8>,
    config: HealthCheckConfig,
    /// Captured at probe-creation time ([`Cycle::h2c`]).
    /// The response parser needs to know whether to walk H2 frames or
    /// parse an HTTP/1.1 status line; storing it on the in-flight
    /// record avoids racing the cluster's `http2` flag if the
    /// operator flips it mid-probe.
    h2c: bool,
    /// `HealthCheckMode::Tcp`: the probe passes once the connection is
    /// established; nothing is written or read. Captured at probe-creation
    /// time for the same reason as `h2c`.
    tcp_connect_only: bool,
    /// `HealthCheckMode::Https` and `HealthCheckMode::Tls`: the connection is this
    /// one's, `request_bytes` included.
    tls: Option<TlsProbe>,
}

impl<S> InFlightCheck<S> {
    /// When the probe is judged, answered or not.
    fn deadline(&self) -> Instant {
        self.started_at + self.timeout
    }

    /// Whether the backend has all that it needs to answer.
    fn has_asked(&self) -> bool {
        match &self.tls {
            Some(tls) => tls.has_asked(),
            None => self.request_bytes.is_none(),
        }
    }

    /// How far the probe went.
    fn stage(&self) -> ProbeStage {
        match &self.tls {
            Some(tls) => tls.stage(),
            // The request leaves once the connection is established.
            None if self.tcp_connect_only || self.write_offset == 0 => ProbeStage::Connect,
            None => ProbeStage::Response,
        }
    }
}

/// Metadata only: `request_bytes` and `config` carry configured header values
/// (typically an `Authorization`), `response_buf` carries backend bytes.
impl<S> std::fmt::Debug for InFlightCheck<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InFlightCheck")
            .field("token", &self.token)
            .field("cluster_id", &self.cluster_id)
            .field("backend_id", &self.backend_id)
            .field("address", &self.address)
            .field("timeout", &self.timeout)
            .field(
                "request_len",
                &self.request_bytes.as_ref().map(|bytes| bytes.len()),
            )
            .field("write_offset", &self.write_offset)
            .field("response_len", &self.response_buf.len())
            .field("header_count", &self.config.headers.len())
            .field("h2c", &self.h2c)
            .field("tcp_connect_only", &self.tcp_connect_only)
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}

/// Manages health checks across all clusters and backends, over the network `N`
pub struct HealthChecker<N: Network> {
    in_flight: Vec<InFlightCheck<N::Stream>>,
    /// The clusters of `BackendMap::health_check_configs`, as of the last poll.
    schedule: ProbeSchedule,
    /// The tokens of `in_flight`.
    tokens: ProbeTokens,
    ready_tokens: HashSet<Token>,
    /// The TLS probes that wait for a turn ([`MAX_TLS_LAUNCHES_PER_TURN`]), first
    /// come first served.
    launches: VecDeque<(Rc<Cycle>, Target)>,
    /// The TLS clients of the clusters whose check has one.
    tls: HashMap<ClusterId, ClusterTls>,
    /// The date that the certificates of the backends are judged at.
    tls_time: Arc<dyn TimeProvider>,
    /// The authorities of the checks that name none, empty when the system has none.
    system_roots: Arc<RootCertStore>,
}

impl<N: Network> fmt::Debug for HealthChecker<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HealthChecker")
            .field("in_flight", &self.in_flight)
            .field("schedule", &self.schedule)
            .field("tokens", &self.tokens)
            .field("ready_tokens", &self.ready_tokens)
            .field("launches", &self.launches.len())
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}

impl<N: Network> HealthChecker<N> {
    /// A checker that probes nothing yet. `tls_time` is the date that it judges the
    /// certificates of the backends at, `clock::tls_time` in a worker. `system_roots` are
    /// the authorities of the checks that name none, `system_roots::shared` in a worker.
    pub fn new(tls_time: Arc<dyn TimeProvider>, system_roots: Arc<RootCertStore>) -> Self {
        HealthChecker {
            in_flight: Vec::new(),
            schedule: ProbeSchedule::default(),
            tokens: ProbeTokens::new(HEALTH_CHECK_TOKEN_BASE, HEALTH_CHECK_TOKEN_CAPACITY),
            ready_tokens: HashSet::new(),
            launches: VecDeque::new(),
            tls: HashMap::new(),
            tls_time,
            system_roots,
        }
    }

    /// Trust these authorities instead of the ones the system has, for a test that
    /// cannot choose what its system trusts. No probe may have been sent.
    #[cfg(any(test, feature = "e2e-hooks"))]
    pub(crate) fn replace_system_roots(&mut self, system_roots: Arc<RootCertStore>) {
        debug_assert!(self.tls.is_empty(), "no TLS client was built yet");
        debug_assert!(self.in_flight.is_empty(), "no probe was sent yet");
        self.system_roots = system_roots;
    }

    /// Lend a token to a new probe. Returns `None` when the entire capacity is
    /// occupied — caller must surface the error rather than silently colliding
    /// with another in-flight stream's readiness events.
    fn allocate_token(&mut self) -> Option<Token> {
        let token = self.tokens.lend();
        // Pair assertions: a lent token is owned by this namespace, and none is
        // missing while there is room.
        debug_assert!(
            token.is_none_or(|token| self.owns_token(token)),
            "allocated token must fall inside the health-check namespace"
        );
        debug_assert!(
            token.is_some() || self.in_flight.len() == HEALTH_CHECK_TOKEN_CAPACITY,
            "allocation only fails when every slot is occupied"
        );
        if token.is_none() {
            error!(
                "{} token-table full ({} in-flight checks); refusing to allocate a new probe slot",
                log_context!(),
                self.in_flight.len()
            );
        }
        token
    }

    /// Number of probes in flight, each with its socket.
    pub(crate) fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    /// Returns true iff `token` falls in the bounded range reserved for
    /// health-check sockets. Critically, the upper bound prevents this
    /// helper from falsely claiming the mux GOAWAY sentinel
    /// `Token(usize::MAX)` (CVE-class regression caught during the
    /// post-1209 rebase cross-check).
    pub fn owns_token(&self, token: Token) -> bool {
        let owned = token.0 >= HEALTH_CHECK_TOKEN_BASE
            && token.0 < HEALTH_CHECK_TOKEN_BASE + HEALTH_CHECK_TOKEN_CAPACITY;
        // The upper bound is load-bearing: it must reject the mux GOAWAY
        // sentinel `Token(usize::MAX)`, which would otherwise be misclaimed as
        // a health-check socket (CVE-class regression). Assert the relationship
        // the comparison encodes rather than restating it.
        debug_assert!(
            !owned || token.0 - HEALTH_CHECK_TOKEN_BASE < HEALTH_CHECK_TOKEN_CAPACITY,
            "an owned token must map to a valid bounded slot offset"
        );
        debug_assert!(
            owned || token != Token(HEALTH_CHECK_TOKEN_BASE),
            "the base token itself must always be classified as owned"
        );
        owned
    }

    /// Called by the server event loop when the network reports readiness for a health check socket.
    pub fn ready(&mut self, token: Token) {
        self.ready_tokens.insert(token);
        // Post-condition: the readiness set now records this token. The set is
        // drained wholesale in `progress_checks`, so a missed insert here would
        // strand the socket until timeout.
        debug_assert!(
            self.ready_tokens.contains(&token),
            "ready() must record the token in the readiness set"
        );
    }

    /// Whether TLS probes wait for the next turn of the event loop. No event will
    /// announce them: the worker must not sleep on them.
    pub fn has_launches_left(&self) -> bool {
        !self.launches.is_empty()
    }

    /// When the first of the probes in flight has to be judged. The worker turns
    /// then: an answer that comes later is only read by a worker that was held up.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.in_flight.iter().map(InFlightCheck::deadline).min()
    }

    /// Whether [`Self::poll`] has nothing to do: no cluster has a health check
    /// and no probe is in flight, or waits to be. Most workers are in that case on every turn
    /// of their event loop, which asks first and reads the clock only when
    /// there is something to give it to.
    pub fn is_idle(&self, backends: &Rc<RefCell<BackendMap>>) -> bool {
        self.in_flight.is_empty()
            && self.launches.is_empty()
            && backends.borrow().health_check_configs.is_empty()
    }

    /// Called on each event loop iteration. Initiates new health checks when intervals
    /// have elapsed, and progresses in-flight checks. `now` never goes backwards from
    /// one call to the next.
    pub fn poll(&mut self, backends: &Rc<RefCell<BackendMap>>, network: &N, now: Instant) {
        if self.is_idle(backends) {
            return;
        }
        self.initiate_checks(backends, network, now);
        self.progress_checks(backends, network, now);
        #[cfg(debug_assertions)]
        self.tokens
            .check_held(self.in_flight.iter().map(|check| check.token));
    }

    /// Whether a probe can be sent to `backend` now. One is in flight, or waits to be,
    /// at a time per backend incarnation: a probe still draining for a removed incarnation does not
    /// delay the first probe of its replacement.
    fn can_probe(&self, backend: &Rc<RefCell<Backend>>) -> bool {
        backend.borrow().status == BackendStatus::Normal
            && !self
                .in_flight
                .iter()
                .any(|check| std::ptr::eq(check.backend.as_ptr(), Rc::as_ptr(backend)))
            && !self
                .launches
                .iter()
                .any(|(_, target)| std::ptr::eq(target.backend.as_ptr(), Rc::as_ptr(backend)))
    }

    /// Keep the TLS client of a cluster in step with its check. It is built again only
    /// when `tls` changed; the probes in flight keep the one they began with.
    fn update_tls(&mut self, cluster_id: &ClusterId, config: &HealthCheckConfig) {
        let Some(tls) = &config.tls else {
            self.tls.remove(cluster_id);
            return;
        };
        let held = self.tls.get(cluster_id);
        if held.is_some_and(|held| held.built_from == *tls) {
            return;
        }
        let had_name = held.is_some_and(|held| held.built_from.server_name.is_some());
        let had_ca_file = held.is_some_and(|held| {
            held.built_from.verification() == BackendTlsVerification::CaCertificates
        });
        let system_roots = || Arc::clone(&self.system_roots);
        let client = match TlsClient::build(tls, Arc::clone(&self.tls_time), system_roots) {
            Ok(client) => Some(client),
            Err(error) => {
                error!(
                    "{} no probe is sent to cluster {}: {}",
                    log_context!(),
                    cluster_id,
                    error
                );
                None
            }
        };
        debug_assert!(
            client
                .as_ref()
                .is_none_or(|client| client.has_name() == tls.server_name.is_some()),
            "the client verifies the name that the check gives"
        );
        if had_name && tls.server_name.is_none() {
            warn!(
                "{} the backends of cluster {} are now verified by their addresses: its health check lost its server name",
                log_context!(),
                cluster_id
            );
        }
        // Without a client nothing is verified: the error above says so.
        if had_ca_file
            && client.is_some()
            && tls.verification() == BackendTlsVerification::SystemRoots
        {
            warn!(
                "{} the backends of cluster {} are now verified with the root certificates of the system: its health check lost its ca_file, and any authority that the system trusts can vouch for them",
                log_context!(),
                cluster_id
            );
        }
        let built_from = tls.to_owned();
        self.tls
            .insert(cluster_id.to_owned(), ClusterTls { built_from, client });
        debug_assert!(self.tls.contains_key(cluster_id));
    }

    fn initiate_checks(&mut self, backends: &Rc<RefCell<BackendMap>>, network: &N, now: Instant) {
        let changed = backends.borrow_mut().health_check_configs.take_changed();
        let backend_map = backends.borrow();
        for cluster_id in changed {
            if let Some(config) = backend_map.health_check_configs.get(&cluster_id) {
                self.update_tls(&cluster_id, config);
                let interval = jittered_interval(&cluster_id, config);
                self.schedule.set_interval(cluster_id, interval);
            }
        }

        let mut to_check: Vec<(Cycle, Vec<Target>)> = Vec::new();

        for cluster_id in self.schedule.take_due(now) {
            let Some(config) = backend_map.health_check_configs.get(&cluster_id) else {
                self.schedule.forget(&cluster_id);
                self.tls.remove(&cluster_id);
                continue;
            };

            let Some(kind) = probe_kind(config.mode) else {
                self.schedule.begin(&cluster_id, now);
                error!(
                    "{} cluster {} has a health check of an unknown mode: no probe sent",
                    log_context!(),
                    cluster_id
                );
                continue;
            };

            // Without its TLS client a check cannot verify anything, and it never
            // falls back to cleartext: no request is built, and the backends keep the
            // health they have.
            let tls = match self.tls.get(&cluster_id) {
                None if !kind.is_tls => None,
                Some(ClusterTls {
                    client: Some(client),
                    ..
                }) if kind.is_tls => Some(client.to_owned()),
                _ => {
                    self.schedule.begin(&cluster_id, now);
                    count!(names::health_check::TLS_CLIENT_ERROR, 1);
                    debug!(
                        "{} cluster {} has no usable TLS client: no probe sent",
                        log_context!(),
                        cluster_id
                    );
                    continue;
                }
            };

            // A configuration that names headers is probed only with the values
            // it was fingerprinted from. Without them (restored from a saved
            // state, set through the legacy verb, or replaced behind the
            // worker's back) no request is built: the backends keep the health
            // they have, neither up nor down.
            let headers = if config.headers.is_empty() {
                ProtectedHeaderSet::new(Vec::new())
            } else {
                match backend_map
                    .protected_health_check_headers
                    .get(&cluster_id)
                    .filter(|held| held.is_for(config))
                {
                    Some(held) => held.to_owned(),
                    None => {
                        self.schedule.begin(&cluster_id, now);
                        count!(names::health_check::MISSING_SECRET, 1);
                        debug!(
                            "{} cluster {} names health check headers whose values this worker does not hold: no probe sent",
                            log_context!(),
                            cluster_id
                        );
                        continue;
                    }
                }
            };

            if let Some(backend_list) = backend_map.backends.get(&cluster_id) {
                let targets: Vec<Target> = backend_list
                    .backends
                    .iter()
                    .filter(|b| self.can_probe(b))
                    .map(|b| {
                        let backend = b.borrow();
                        Target {
                            backend_id: backend.backend_id.to_owned(),
                            // The dial, the HTTP `Host` and the logs
                            // all name the probed address.
                            address: probe_address(backend.address, config.port),
                            backend: Rc::downgrade(b),
                        }
                    })
                    .collect();

                if !targets.is_empty() {
                    let cluster_http2 = backend_map.cluster_http2.get(&cluster_id);
                    let h2c = match config.alpn {
                        Some(alpn) => alpn == HealthCheckAlpn::H2 as i32,
                        None => cluster_http2.copied().unwrap_or(false),
                    };
                    let mut config = config.to_owned();
                    config.tls = None;
                    let cycle = Cycle {
                        cluster_id,
                        config,
                        kind,
                        headers,
                        h2c,
                        tls,
                    };
                    to_check.push((cycle, targets));
                }
            }
        }

        drop(backend_map);

        for (cycle, targets) in to_check {
            self.schedule.begin(&cycle.cluster_id, now);
            let cycle = Rc::new(cycle);
            if cycle.tls.is_some() {
                let launches = targets
                    .into_iter()
                    .map(|target| (Rc::clone(&cycle), target));
                self.launches.extend(launches);
                continue;
            }
            for target in targets {
                self.launch(&cycle, target, backends, network, now);
            }
        }
        // Before the queue: a probe that it drops, or fails to launch, leaves a backend to
        // probe, and wakes its cluster for the next turn. That one checks it here.
        #[cfg(debug_assertions)]
        self.check_nothing_missed(&backends.borrow(), now);
        self.launch_queued(backends, network, now);
    }

    /// Launch the TLS probes that have waited the longest, as many as a turn may.
    fn launch_queued(&mut self, backends: &Rc<RefCell<BackendMap>>, network: &N, now: Instant) {
        let waiting = self.launches.len();
        let mut launched = 0;
        while launched < MAX_TLS_LAUNCHES_PER_TURN
            && let Some((cycle, target)) = self.launches.pop_front()
        {
            // Its backend may have left the cluster while it waited.
            let is_there = backends
                .borrow()
                .backends
                .get(&cycle.cluster_id)
                .is_some_and(|list| list.find_incarnation(&target.backend).is_some());
            if !is_there {
                continue;
            }
            // Its header values may have been replaced or withdrawn, and are not sent
            // then. The next cycle has the new ones, if there are any.
            let is_current = cycle.headers.is_empty()
                || backends
                    .borrow()
                    .protected_health_check_headers
                    .get(&cycle.cluster_id)
                    .is_some_and(|held| held.ptr_eq(&cycle.headers));
            if !is_current {
                self.schedule.wake(&cycle.cluster_id);
                continue;
            }
            self.launch(&cycle, target, backends, network, now);
            // The cluster may have come due while this one waited. If the launch failed,
            // nothing else will say that the backend can be probed again.
            self.schedule.wake(&cycle.cluster_id);
            launched += 1;
        }
        debug_assert!(
            waiting == 0 || self.launches.len() < waiting,
            "a turn always takes some of the queue"
        );
        debug_assert!(
            launched == MAX_TLS_LAUNCHES_PER_TURN || self.launches.is_empty(),
            "a turn leaves a probe only when it launched all it may"
        );
    }

    /// Send a probe to `target`. One that cannot be sent has failed: that counts
    /// towards the threshold like any other failure.
    fn launch(
        &mut self,
        cycle: &Cycle,
        target: Target,
        backends: &Rc<RefCell<BackendMap>>,
        network: &N,
        now: Instant,
    ) {
        let incarnation = Weak::clone(&target.backend);
        if let Err(failure) = self.begin_probe(cycle, target, network, now) {
            Self::record_check_result(
                backends,
                &cycle.cluster_id,
                &incarnation,
                Err(failure),
                &cycle.config,
                now,
            );
        }
    }

    fn begin_probe(
        &mut self,
        cycle: &Cycle,
        target: Target,
        network: &N,
        now: Instant,
    ) -> Result<(), ProbeFailure> {
        let Cycle {
            cluster_id,
            config,
            kind,
            ..
        } = cycle;
        let Target {
            backend_id,
            address,
            backend,
        } = target;
        // Dialed like traffic is, so a `unix_path` backend is probed
        // over its UNIX socket; `address` is the probed one, whose port
        // `health_check.port` can set. A backend removed since the list
        // was taken is not probed.
        // `health_check.port` and `unix_path` never meet in a cluster
        // (`HEALTH_CHECK_PORT_UNIX_REFUSED`), nor does the verification of an
        // address (`HEALTH_CHECK_TLS_IP_UNIX_REFUSED`).
        let dialed = match backend.upgrade() {
            Some(backend) => {
                // Nobody holds a backend while it dials (`Network::make_room_with`).
                let unix_path = backend.borrow().unix_path.clone();
                network.dial(address, unix_path.as_deref())
            }
            None => Err(io::ErrorKind::NotFound.into()),
        };
        let mut stream = dialed.map_err(|e| {
            debug!(
                "{} failed to connect to {} ({}) for cluster {}: {}",
                log_context!(),
                backend_id,
                address,
                cluster_id,
                e
            );
            ProbeFailure::Connect
        })?;
        // The allocator already logged at error level when it has none left: the
        // probe fails so that the threshold logic can still fire.
        let token = self.allocate_token().ok_or(ProbeFailure::Local)?;

        // A connect-only probe never writes or reads: it waits for the
        // writability that signals the end of the handshake of TCP. TLS does both,
        // even when it asks for nothing.
        let tcp_connect_only = !kind.is_tls && !kind.sends_request;
        let interest = if tcp_connect_only {
            Interest::WRITABLE
        } else {
            Interest::READABLE | Interest::WRITABLE
        };
        if let Err(e) = network.register(&mut stream, token, interest) {
            self.tokens.give_back(token);
            debug!(
                "{} failed to register socket for {} ({}) in cluster {}: {}",
                log_context!(),
                backend_id,
                address,
                cluster_id,
                e
            );
            return Err(ProbeFailure::Local);
        }
        trace!(
            "{} initiated connection to {} ({}) for cluster {}",
            log_context!(),
            backend_id,
            address,
            cluster_id
        );
        let request_bytes = if kind.sends_request {
            let Some(bytes) = build_probe(cycle, address) else {
                // Validation bounds the block; reaching this
                // is an invariant break. The probe fails
                // rather than send a truncated request.
                error!(
                    "{} h2c probe request for cluster {} exceeds the HEADERS frame limit",
                    log_context!(),
                    cluster_id
                );
                let _ = network.deregister(&mut stream);
                self.tokens.give_back(token);
                return Err(ProbeFailure::Local);
            };
            Some(bytes)
        } else {
            None
        };
        // A probe that ends with a connection or a handshake carries no request;
        // every HTTP probe carries one.
        debug_assert_eq!(
            request_bytes.is_none(),
            !kind.sends_request,
            "only a probe of mode TCP or TLS may skip the HTTP request"
        );
        // Inside TLS, the request stays with the session until the backend is verified.
        let (request_bytes, tls) = match &cycle.tls {
            None => (request_bytes, None),
            Some(client) => {
                let request = request_bytes.map(|bytes| TlsRequest {
                    bytes,
                    http2: cycle.h2c,
                });
                let probe = TlsProbe::new(client.to_owned(), address.ip(), request);
                (None, Some(probe))
            }
        };
        debug_assert_eq!(
            tls.is_some(),
            kind.is_tls,
            "a probe goes in cleartext exactly when its check says so"
        );
        self.in_flight.push(InFlightCheck {
            stream,
            token,
            cluster_id: cluster_id.to_owned(),
            backend_id,
            address,
            backend,
            started_at: now,
            timeout: Duration::from_secs(u64::from(config.timeout)),
            request_bytes,
            write_offset: 0,
            response_buf: Vec::with_capacity(256),
            config: config.to_owned(),
            h2c: cycle.h2c,
            tcp_connect_only,
            tls,
        });
        Ok(())
    }

    /// The schedule left out no cluster that is due and has a backend to probe. This
    /// reads every cluster, as each turn did before there was a schedule.
    #[cfg(debug_assertions)]
    fn check_nothing_missed(&self, backend_map: &BackendMap, now: Instant) {
        for (cluster_id, config) in backend_map.health_check_configs.iter() {
            let is_due = self.schedule.last(cluster_id).is_none_or(|last| {
                last != now && now.duration_since(last) >= jittered_interval(cluster_id, config)
            });
            let backend_list = backend_map.backends.get(cluster_id);
            let mut backends = backend_list.iter().flat_map(|list| &list.backends);
            debug_assert!(
                !is_due || !backends.any(|backend| self.can_probe(backend)),
                "{cluster_id} is due, and it has a backend to probe"
            );
        }
    }

    fn progress_checks(&mut self, backends: &Rc<RefCell<BackendMap>>, network: &N, now: Instant) {
        let mut completed: Vec<(usize, Result<(), ProbeFailure>)> = Vec::new();
        let mut late: Vec<usize> = Vec::new();
        let ready = std::mem::take(&mut self.ready_tokens);
        // Post-condition of the wholesale take: the live readiness set is now
        // empty, so a token re-armed during this pass is handled next loop.
        debug_assert!(
            self.ready_tokens.is_empty(),
            "readiness set must be drained before processing in-flight checks"
        );
        let in_flight_before = self.in_flight.len();

        for (idx, check) in self.in_flight.iter_mut().enumerate() {
            // Index must address a live in-flight slot — the basis for the
            // descending-sort swap_remove below.
            debug_assert!(
                idx < in_flight_before,
                "in-flight index ({idx}) must be within the live slot range ({in_flight_before})"
            );
            // The write cursor never runs past the request it is draining.
            debug_assert!(
                check
                    .request_bytes
                    .as_ref()
                    .is_none_or(|r| check.write_offset <= r.len()),
                "write_offset must never exceed the request length"
            );

            // A probe past its deadline is read once more before it is judged: the
            // answer of a backend that was in time waits in the socket when the
            // worker itself was held up, and maybe no event told of it yet.
            let is_late = now >= check.deadline();
            if is_late {
                late.push(idx);
                // Too late to ask.
                if !check.has_asked() {
                    continue;
                }
            }

            // Skip I/O if the socket has not been reported ready by the network
            if !is_late && !ready.contains(&check.token) {
                continue;
            }

            if let Some(tls) = &mut check.tls {
                let (config, h2c) = (&check.config, check.h2c);
                let judge = |response: &[u8]| parse_probe_response(response, config, h2c);
                let outcome = tls.advance(&mut check.stream, &mut check.response_buf, judge);
                completed.extend(outcome.map(|outcome| (idx, outcome)));
                continue;
            }

            if check.tcp_connect_only {
                // Nothing to send: the probe only waits for the handshake.
                // Dropping the stream after `deregister` closes it: a FIN
                // while the receive queue is empty, which is the usual case
                // since nothing was asked for. A backend that greets first
                // (an SMTP or SSH banner) and whose bytes already arrived
                // makes the kernel answer the close with an RST instead;
                // the probe never reads them, and the verdict is the same.
                if let Some(success) = tcp_connect_outcome(&check.stream) {
                    let outcome = if success {
                        Ok(())
                    } else {
                        Err(ProbeFailure::Connect)
                    };
                    completed.push((idx, outcome));
                }
                continue;
            }

            if let Some(ref request_bytes) = check.request_bytes {
                match check.stream.raw_write(&request_bytes[check.write_offset..]) {
                    Ok(n) => {
                        check.write_offset += n;
                        if check.write_offset >= request_bytes.len() {
                            check.request_bytes = None;
                        } else {
                            continue;
                        }
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        continue;
                    }
                    // Nothing left yet: the connection was refused, most often.
                    Err(_) if check.write_offset == 0 => {
                        completed.push((idx, Err(ProbeFailure::Connect)));
                        continue;
                    }
                    Err(_) => {
                        completed.push((idx, Err(ProbeFailure::Eof)));
                        continue;
                    }
                }
            }

            // The probe socket is registered edge-triggered, so the kernel
            // raises one readiness event per arrival and none for bytes that
            // stay queued after a read: a single 256-byte read would leave the
            // rest of a burst unread with nothing to wake the probe again
            // before its timeout. Read until the queue is empty (`WouldBlock`),
            // the peer closes, a verdict is reached or the response fills
            // `MAX_HEALTH_RESPONSE_SIZE`. Every iteration that does not leave
            // the loop appends at least one byte to a buffer capped at that
            // size, so the loop is bounded.
            let mut buf = [0u8; 256];
            loop {
                // No more than what is left before the limit: a read that went
                // past it would refuse a status that ends before it.
                let room = MAX_HEALTH_RESPONSE_SIZE - check.response_buf.len();
                if room == 0 {
                    completed.push((idx, Err(ProbeFailure::TooLarge)));
                    break;
                }
                let room = room.min(buf.len());
                match check.stream.raw_read(&mut buf[..room]) {
                    Ok(0) => {
                        let response =
                            parse_probe_response(&check.response_buf, &check.config, check.h2c);
                        completed.push((idx, verdict(response).unwrap_or(Err(ProbeFailure::Eof))));
                        break;
                    }
                    Ok(n) => {
                        // A successful read never reports more bytes than it
                        // was given room for.
                        debug_assert!(
                            n <= room,
                            "read reported {n} bytes into a {room}-byte buffer"
                        );
                        check.response_buf.extend_from_slice(&buf[..n]);
                        // The accumulator stays within the documented ceiling.
                        debug_assert!(
                            check.response_buf.len() <= MAX_HEALTH_RESPONSE_SIZE,
                            "response buffer must stay within the max health response size"
                        );
                        let response =
                            parse_probe_response(&check.response_buf, &check.config, check.h2c);
                        if let Some(outcome) = verdict(response) {
                            completed.push((idx, outcome));
                            break;
                        }
                    }
                    // The queue is drained: wait for the next readiness edge.
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_e) => {
                        completed.push((idx, Err(ProbeFailure::Eof)));
                        break;
                    }
                }
            }
        }

        let answered = completed.len();
        for idx in late {
            // One outcome at most per check, in the order of `in_flight`.
            let outcomes = &completed[..answered];
            if outcomes.binary_search_by_key(&idx, |one| one.0).is_ok() {
                continue;
            }
            let check = &self.in_flight[idx];
            debug!(
                "{} timeout for {} ({}) in cluster {}",
                log_context!(),
                check.backend_id,
                check.address,
                check.cluster_id
            );
            completed.push((idx, Err(ProbeFailure::Timeout(check.stage()))));
        }

        // Sort indices in descending order so swap_remove doesn't invalidate
        // later indices — it moves the last element to the removed position,
        // which has already been processed or is beyond our range.
        completed.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        // We never schedule the same slot for removal twice, and never more
        // removals than there are in-flight checks.
        debug_assert!(
            completed.len() <= in_flight_before,
            "cannot complete more checks ({}) than were in flight ({in_flight_before})",
            completed.len()
        );
        debug_assert!(
            completed.windows(2).all(|w| w[0].0 > w[1].0),
            "completed indices must be strictly descending and unique for swap_remove safety"
        );
        for (idx, outcome) in completed {
            let len_before = self.in_flight.len();
            let mut check = self.in_flight.swap_remove(idx);
            // swap_remove drops exactly one in-flight slot.
            debug_assert_eq!(
                self.in_flight.len(),
                len_before - 1,
                "swap_remove must drop exactly one in-flight check"
            );
            let _ = network.deregister(&mut check.stream);
            self.tokens.give_back(check.token);
            Self::record_check_result(
                backends,
                &check.cluster_id,
                &check.backend,
                outcome,
                &check.config,
                now,
            );
            self.schedule.wake(&check.cluster_id);
        }
    }

    /// Apply a probe result to the backend `incarnation` it was launched
    /// for. A result whose incarnation left the cluster (removed, or
    /// replaced by a re-add of the same id and address) is dropped; it never
    /// lands on a sibling at the same address nor on the replacement (#1821).
    fn record_check_result(
        backends: &Rc<RefCell<BackendMap>>,
        cluster_id: &str,
        incarnation: &Weak<RefCell<Backend>>,
        outcome: Result<(), ProbeFailure>,
        config: &HealthCheckConfig,
        now: Instant,
    ) {
        let mut backend_map = backends.borrow_mut();
        let Some(backend_list) = backend_map.backends.get_mut(cluster_id) else {
            return;
        };

        let Some(backend_ref) = backend_list.find_incarnation(incarnation) else {
            debug!(
                "{} dropping a result for a backend no longer in cluster {}",
                log_context!(),
                cluster_id
            );
            return;
        };

        let mut backend = backend_ref.borrow_mut();
        let backend_id = backend.backend_id.to_owned();
        let backend_id = backend_id.as_str();
        let address = backend.address;

        if outcome.is_ok() {
            // Snapshot the hysteresis status before the counter mutation so we
            // can assert the flip happens exactly at the threshold. Read only
            // inside debug_assert! → dead in release, but must compile.
            let was_healthy = backend.health.is_healthy();
            let transitioned = backend.health.record_success(config.healthy_threshold);
            // A success resets the failure counter and bumps the success
            // counter; the rise counter must stay within [0, threshold] at the
            // transition boundary. `transitioned` is true iff we crossed from
            // unhealthy to healthy at exactly the configured threshold.
            debug_assert!(
                backend.health.consecutive_failures == 0,
                "a recorded success must zero the consecutive-failure counter"
            );
            debug_assert_eq!(
                transitioned,
                !was_healthy && backend.health.is_healthy(),
                "transition flag must be set iff the backend just flipped to healthy"
            );
            debug_assert!(
                !transitioned || backend.health.consecutive_successes >= config.healthy_threshold,
                "an UP transition only fires once the rise counter reaches the healthy threshold"
            );
            debug_assert!(
                !transitioned || backend.health.is_healthy(),
                "after an UP transition the backend must report healthy"
            );
            if transitioned {
                backend.request_latency.forgive();
                info!(
                    "{} backend {} at {} marked UP (health check passed {} consecutive times) for cluster {}",
                    log_context!(),
                    backend_id,
                    address,
                    config.healthy_threshold,
                    cluster_id
                );
                incr!(names::health_check::UP);
                publish_availability(&backend, Some(cluster_id), None);
                push_health_event(&backend, cluster_id);
            }
            // Passive detection `on_error = mark_down` (sozu-proxy/sozu#1985):
            // a backend it took out of selection comes back only here, once
            // the check has passed `healthy_threshold` times in a row since the
            // mark. The un-mark also restarts its retry policy.
            let was_marked = backend.is_marked_down();
            if backend.clear_mark_on_health_check(config.healthy_threshold, now) {
                debug_assert!(
                    was_marked && !backend.is_marked_down(),
                    "only a marked backend is reinstated, and it leaves the mark behind"
                );
                info!(
                    "{} backend {} at {} reinstated after a passive mark down (health check passed {} consecutive times) for cluster {}",
                    log_context!(),
                    backend_id,
                    address,
                    config.healthy_threshold,
                    cluster_id
                );
                publish_passive_outcome(
                    PassiveTransition::Up.into(),
                    Some(cluster_id),
                    &backend,
                    None,
                );
            }
            debug_assert!(
                !backend.is_marked_down()
                    || backend.health.consecutive_successes < config.healthy_threshold
                    || !backend.health.is_healthy(),
                "a marked backend whose check passed the healthy threshold is reinstated"
            );
            count!(names::health_check::SUCCESS, 1);
        } else {
            let was_healthy = backend.health.is_healthy();
            let transitioned = backend.health.record_failure(config.unhealthy_threshold);
            // A failure resets the success counter and bumps the failure
            // counter; the fall counter must stay within [0, threshold] at the
            // transition boundary. `transitioned` is true iff we crossed from
            // healthy to unhealthy at exactly the configured threshold.
            debug_assert!(
                backend.health.consecutive_successes == 0,
                "a recorded failure must zero the consecutive-success counter"
            );
            debug_assert_eq!(
                transitioned,
                was_healthy && !backend.health.is_healthy(),
                "transition flag must be set iff the backend just flipped to unhealthy"
            );
            debug_assert!(
                !transitioned || backend.health.consecutive_failures >= config.unhealthy_threshold,
                "a DOWN transition only fires once the fall counter reaches the unhealthy threshold"
            );
            debug_assert!(
                !transitioned || !backend.health.is_healthy(),
                "after a DOWN transition the backend must report unhealthy"
            );
            if transitioned && let Err(failure) = outcome {
                warn!(
                    "{} backend {} at {} marked DOWN (health check failed {} consecutive times, the last one: {}) for cluster {}",
                    log_context!(),
                    backend_id,
                    address,
                    config.unhealthy_threshold,
                    failure,
                    cluster_id
                );
                incr!(names::health_check::DOWN);
                publish_availability(&backend, Some(cluster_id), None);
                push_health_event(&backend, cluster_id);
            }
            count!(names::health_check::FAILURE, 1);
        }

        // Emit the healthy-backend gauge on every result update, including
        // `healthy == 0`. Previously it was gated on
        // `healthy > 0 && healthy * 2 <= total`, so when all backends went
        // unhealthy the gauge retained its last non-zero value and operators
        // could not see fail-open in dashboards.
        //
        // The "critically low" warning (≤50% healthy) keeps its original
        // condition — only the gauge emission is unconditional.
        drop(backend);
        let (healthy, total) = backend_list.publish_healthy_backends(cluster_id);
        if healthy > 0 && healthy * 2 <= total {
            warn!(
                "{} cluster {} has only {}/{} healthy backends",
                log_context!(),
                cluster_id,
                healthy,
                total
            );
        }
        // Re-evaluate per-cluster availability so an `Available -> AllDown`
        // or `AllDown -> Available` transition driven purely by health-check
        // results (no failed routing call to observe it) still emits the
        // log + counter + Event. This is the only path that catches
        // passive-only recoveries — a cluster whose backends came back via
        // successful HC probes but whose retry policies haven't been
        // touched by any session.
        // `backend_list` is a `&BackendList` reborrowed from
        // `backend_map.backends.get(cluster_id)` above. The `&backend_map`
        // borrow it depends on lasts until the next use of `backend_map`,
        // so we just stop using `backend_list` and call the helper, which
        // re-takes its own `&self` borrow internally.
        backend_map.record_cluster_availability(cluster_id);
    }

    /// Answer a protected health-check order through [`ProtectedWorker`], then
    /// finish what an abort leaves to the prober. `None` when `request_type` is
    /// no such order.
    ///
    /// The handler restores the `ConfigState` and the `BackendMap`, and resets
    /// the backends the aborted configuration marked DOWN when it restores no
    /// configuration at all, but it cannot reach the probes. An abort that
    /// leaves a cluster without a health check leaves it without a prober too,
    /// and the probes the aborted configuration launched (the poll that ends
    /// the loop turn of the commit launches the first at once) are still in
    /// flight: their verdicts would be recorded by
    /// `Self::record_check_result`, which never consults the configurations,
    /// and nothing could ever mark such a backend UP again. They are dropped
    /// here, as [`Self::stop_checking`] does for every other removal of a
    /// health check. A cluster that still has a configuration after the abort
    /// keeps its prober, and the probes of the version it replaced drain as for
    /// any change of policy.
    pub fn handle_protected_order(
        &mut self,
        request_id: &str,
        request_type: &mut RequestType,
        protected: &mut ProtectedWorker,
        state: &mut ConfigState,
        backends: &mut BackendMap,
    ) -> Option<WorkerResponse> {
        let aborted = match request_type {
            RequestType::ProtectedHealthCheckOrder(order)
                if order.phase == ProtectedHealthCheckPhase::ProtectedHealthCheckAbort as i32 =>
            {
                Some(order.cluster_id.to_owned())
            }
            _ => None,
        };
        let response = protected.handle(request_id, request_type, state, backends);
        if let Some(cluster_id) = aborted
            && !backends
                .health_check_configs
                .contains_key(cluster_id.as_str())
        {
            self.remove_cluster(&cluster_id);
        }
        response
    }

    /// Stop health checking `cluster_id`: drop its in-flight probes, then
    /// forget its configuration and reset every backend it marked DOWN, since
    /// no probe will ever mark them UP again (#1811). Dropping the probes first
    /// keeps one already in flight from marking a backend DOWN after the reset.
    pub fn stop_checking(
        &mut self,
        cluster_id: &str,
        protected: &mut ProtectedWorker,
        backends: &mut BackendMap,
    ) {
        protected.forget_cluster(cluster_id);
        self.remove_cluster(cluster_id);
        backends.set_health_check_config(cluster_id, None);
    }

    /// Drop the probes of `cluster_id` that are in flight or wait to be, and forget
    /// its TLS client and when it was last probed.
    pub fn remove_cluster(&mut self, cluster_id: &str) {
        self.schedule.restart(cluster_id);
        let dropped = |check: &mut InFlightCheck<_>| *check.cluster_id == *cluster_id;
        for check in self.in_flight.extract_if(.., dropped) {
            self.tokens.give_back(check.token);
        }
        self.launches
            .retain(|(cycle, _)| *cycle.cluster_id != *cluster_id);
        self.tls.remove(cluster_id);
        // Post-condition: no in-flight probe references the removed cluster.
        debug_assert!(
            self.in_flight.iter().all(|c| *c.cluster_id != *cluster_id),
            "remove_cluster must drop every in-flight check for the cluster"
        );
        debug_assert!(
            self.launches
                .iter()
                .all(|(cycle, _)| *cycle.cluster_id != *cluster_id),
            "remove_cluster must drop every probe that waits for the cluster"
        );
        debug_assert!(
            self.schedule.last(cluster_id).is_none(),
            "remove_cluster must forget the cluster's last-check timestamp"
        );
    }
}

/// What the probes of a mode do once connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProbeKind {
    is_tls: bool,
    /// Whether they send an HTTP request, inside TLS or not.
    sends_request: bool,
}

/// `None` for a mode that this worker does not know: no probe is sent, least of all in
/// cleartext.
fn probe_kind(mode: i32) -> Option<ProbeKind> {
    let (is_tls, sends_request) = match HealthCheckMode::try_from(mode).ok()? {
        HealthCheckMode::Http => (false, true),
        HealthCheckMode::Tcp => (false, false),
        HealthCheckMode::Https => (true, true),
        HealthCheckMode::Tls => (true, false),
    };
    Some(ProbeKind {
        is_tls,
        sends_request,
    })
}

/// The request of a probe sent to `address`. `None` when it does not fit
/// ([`build_h2_probe`]).
fn build_probe(cycle: &Cycle, address: SocketAddr) -> Option<Zeroizing<Vec<u8>>> {
    // The URI was validated at the worker `SetHealthCheck`
    // boundary by `sozu_command::config::validate_health_check_config`
    // (CR/LF/NUL/C0 rejected, leading `/` enforced). The probe
    // runtime trusts that contract — no second silent strip
    // here, no defense-in-depth divergence between what the
    // operator typed and what hits the wire.
    let uri = cycle.config.uri.as_str();
    // Validated there too: an unset method is a GET.
    let method = cycle.config.method();
    let headers = cycle.headers.headers();
    let (scheme, authority) = match &cycle.tls {
        Some(client) => ("https", client.authority(address)),
        None => ("http", address.to_string()),
    };
    if cycle.h2c {
        build_h2_probe(scheme, method, uri, &authority, headers)
    } else {
        Some(build_h1_probe(method, uri, authority, headers))
    }
}

/// Top-level dispatch: pick the HTTP/1.1 status-line parser or the
/// HTTP/2 frame walker depending on whether the probe was sent as h2c.
/// `h2c` is captured from `BackendMap.cluster_http2` on the
/// `InFlightCheck` at probe-creation time.
fn parse_probe_response(buf: &[u8], config: &HealthCheckConfig, h2c: bool) -> Option<bool> {
    if h2c {
        try_parse_h2c_status(buf, config)
    } else {
        try_parse_status_line(buf, config)
    }
}

/// Judge the final HTTP/1.1 response: interim `1xx` responses (RFC 9110
/// §15.2, e.g. `100 Continue` or `103 Early Hints`) are skipped, header
/// section included, so the verdict is the status of the response that
/// follows them. `101 Switching Protocols` is final. `None` means the
/// final status line has not fully arrived yet.
fn try_parse_status_line(buf: &[u8], config: &HealthCheckConfig) -> Option<bool> {
    let mut head = buf;
    loop {
        let line_end = find_subslice(head, b"\r\n")?;
        let status_line = &head[..line_end];
        // The status line is the prefix before the first CRLF, so it can
        // never be longer than the buffer it was sliced from.
        debug_assert!(
            status_line.len() < head.len(),
            "status line must be a strict prefix ending before the CRLF"
        );
        // The reason phrase means nothing to a probe, but one in Latin-1 makes
        // the proxy refuse the response, unless it is built to accept it.
        if !cfg!(feature = "tolerant-http1-parser") && std::str::from_utf8(status_line).is_err() {
            return None;
        }

        let status = status_line.split(|byte| *byte == b' ').nth(1)?;
        let status = std::str::from_utf8(status).ok();
        let status_code: u32 = status.and_then(|text| text.parse().ok()).unwrap_or(0);
        if !is_interim_status(status_code) {
            return Some(is_status_healthy(status_code, config));
        }
        // An interim response ends with its (possibly empty) header section.
        let head_end = find_subslice(head, b"\r\n\r\n")? + 4;
        debug_assert!(
            head_end > line_end && head_end <= head.len(),
            "skipping an interim response must consume at least its status line"
        );
        head = &head[head_end..];
    }
}

/// Interim (informational) statuses precede the final response; `101`
/// ends the HTTP exchange and is final for the probe.
fn is_interim_status(status: u32) -> bool {
    (100..200).contains(&status) && status != 101
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The time from the beginning of a cycle of the cluster to the next one: the interval
/// of its check, and up to a fifth of it more. What is added depends on the id of the
/// cluster alone, and keeps the clusters from being probed all at once.
fn jittered_interval(cluster_id: &ClusterId, config: &HealthCheckConfig) -> Duration {
    let interval = Duration::from_secs(u64::from(config.interval));
    let mut hasher = DefaultHasher::new();
    cluster_id.hash(&mut hasher);
    let jitter_ms = hasher.finish() % (interval.as_millis() as u64 / 5).max(1);
    interval + Duration::from_millis(jitter_ms)
}

/// The address a probe dials: the backend's `address`, with its port
/// replaced by the health check's probe `port` when one is set. The HTTP
/// probe names this address in its `Host` (h2c `:authority`), since it is
/// the one probed.
fn probe_address(address: SocketAddr, port: Option<u32>) -> SocketAddr {
    // PRE: the worker `SetHealthCheck` handler ran
    // `sozu_command::config::validate_health_check_config`, which bounds
    // the probe port to 1..=65535.
    debug_assert!(
        port.is_none_or(|port| port != 0 && u16::try_from(port).is_ok()),
        "a validated probe port is a non-zero 16-bit port, got {port:?}"
    );
    let Some(port) = port else {
        return address;
    };
    // `set_port` keeps an IPv6 scope id, which a link-local backend needs.
    // An out-of-range port cannot pass validation; should one get here, port
    // 0 makes the dial fail, so the probe fails rather than silently probing
    // the data port.
    let mut probed = address;
    probed.set_port(u16::try_from(port).unwrap_or(0));
    // POST: only the port moves; the probe targets the backend's own IP.
    debug_assert_eq!(probed.ip(), address.ip(), "the probe keeps the backend IP");
    probed
}

/// Outcome of a connect-only probe on a readiness event: `Some(true)` once
/// the backend accepted the connection, `Some(false)` when it failed (refused,
/// unreachable, reset), `None` while the connect is still in progress.
fn tcp_connect_outcome<T: Transport>(stream: &T) -> Option<bool> {
    match stream.connect_outcome() {
        Ok(true) => Some(true),
        Ok(false) => None,
        Err(_) => Some(false),
    }
}

/// Whether an HTTP probe's response status passes: within one of
/// `accepted_statuses` when that list is set, otherwise any 2xx for
/// `expected_status == 0` or exactly `expected_status`. Validation
/// (`validate_health_check_config` in `crates/command/src/config.rs`) refuses
/// a config that sets both, so the list never silently overrides a
/// non-zero `expected_status`.
fn is_status_healthy(actual: u32, config: &HealthCheckConfig) -> bool {
    let expected = config.expected_status;
    let healthy = if !config.accepted_statuses.is_empty() {
        config
            .accepted_statuses
            .iter()
            .any(|range| (range.start..=range.end).contains(&actual))
    } else if expected == 0 {
        (200..300).contains(&actual)
    } else {
        actual == expected
    };
    // Without a list, a specific expected status means exact equality.
    debug_assert!(
        !config.accepted_statuses.is_empty() || expected == 0 || healthy == (actual == expected),
        "with a specific expected status, health must be exact equality"
    );
    // With a list, health is membership in it and nothing else.
    debug_assert!(
        config.accepted_statuses.is_empty()
            || healthy
                == config
                    .accepted_statuses
                    .iter()
                    .any(|range| range.start <= actual && actual <= range.end),
        "with accepted statuses, health must be membership in one of the ranges"
    );
    healthy
}

/// The method of a probe as it is written on the wire (RFC 9110 §9.1).
fn method_token(method: HealthCheckMethod) -> &'static str {
    match method {
        HealthCheckMethod::Get => "GET",
        HealthCheckMethod::Head => "HEAD",
    }
}

/// Compose the HTTP/1.1 probe request.
///
/// RFC 9110 §7.2: `Host` MUST carry the authority component, including the
/// port when it differs from the URI scheme's default. SocketAddr's Display
/// impl emits `ip:port` (with brackets for IPv6), which is unambiguous against
/// any non-default backend port. Backends that demand a specific virtual-host
/// name should expose a non-vhost health endpoint (the same pattern
/// nginx/apache document), or be probed inside TLS with its server name
/// ([`TlsClient::authority`]). The configured `headers`, validated by
/// `sozu_command::config::validate_health_check_config`, follow in order.
fn build_h1_probe(
    method: HealthCheckMethod,
    uri: &str,
    authority: impl fmt::Display,
    headers: &[ProtectedHeader],
) -> Zeroizing<Vec<u8>> {
    let mut request = Zeroizing::new(
        format!(
            "{} {uri} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n",
            method_token(method)
        )
        .into_bytes(),
    );
    // The head is sized once so that appending the values never reallocates,
    // which would leave an unwiped copy of the ones already written.
    let extra: usize = headers
        .iter()
        .map(|header| header.name().len() + header.value().expose_secret_bytes().len() + 4)
        .sum();
    request.reserve_exact(extra + 2);
    for header in headers {
        request.extend_from_slice(header.name().as_bytes());
        request.extend_from_slice(b": ");
        request.extend_from_slice(header.value().expose_secret_bytes());
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"\r\n");
    request
}

/// Compose a bare-minimum HTTP/2 probe, sent in cleartext with prior knowledge
/// (h2c) or inside TLS once ALPN chose `h2`, as `scheme` says: the 24-byte connection preface, an empty client SETTINGS
/// frame (acknowledging the spec-mandated handshake), and a single
/// HEADERS frame on stream 1 carrying `<method> <path>` with
/// END_STREAM | END_HEADERS.
///
/// HPACK encoding is delegated to `crate::protocol::mux::hpack::Encoder` —
/// the same encoder the H2 mux uses for live traffic
/// (`crates/kawa/src/protocol/h2/converter.rs`). The probe inherits whatever
/// static/dynamic-table behaviour the encoder picks. The connection
/// preface comes from `serializer::H2_PRI` so the probe and the live
/// mux stay in lockstep.
///
/// The custom `headers` follow the four pseudo-headers, names lowercased,
/// each as a never-indexed literal so that a credential never enters an HPACK
/// table. `None` when `headers` is not empty and the block exceeds one
/// frame ([`HEALTH_CHECK_MAX_HPACK_BLOCK`]): nothing is truncated or dropped.
/// A headerless probe is never refused, as before.
fn build_h2_probe(
    scheme: &str,
    method: HealthCheckMethod,
    uri: &str,
    authority: &str,
    headers: &[ProtectedHeader],
) -> Option<Zeroizing<Vec<u8>>> {
    // Build the HPACK header block first so we know its length for the
    // HEADERS frame header. A fresh encoder per probe keeps things
    // stateless — we never reuse the dynamic table across probes.
    let mut encoder = crate::protocol::mux::hpack::Encoder::new();
    // Sized for the largest block validation lets through, so that encoding a
    // value never reallocates and leaves an unwiped copy behind.
    let mut hpack: Zeroizing<Vec<u8>> = Zeroizing::new(Vec::with_capacity(if headers.is_empty() {
        0
    } else {
        HEALTH_CHECK_MAX_HPACK_BLOCK
    }));
    let pseudo_headers: [(&[u8], &[u8]); 4] = [
        (b":method", method_token(method).as_bytes()),
        (b":scheme", scheme.as_bytes()),
        (b":path", uri.as_bytes()),
        (b":authority", authority.as_bytes()),
    ];
    encoder.encode_into(pseudo_headers, &mut hpack);
    for header in headers {
        encoder.encode_field(
            header.name().to_ascii_lowercase().as_bytes(),
            header.value().expose_secret_bytes(),
            Representation::NeverIndexed,
            false,
            &mut hpack,
        );
    }
    if !headers.is_empty() && hpack.len() > HEALTH_CHECK_MAX_HPACK_BLOCK {
        return None;
    }

    // Pre-allocate: preface + SETTINGS (9) + HEADERS header (9) + block.
    let mut out = Zeroizing::new(Vec::with_capacity(
        H2_PRI.len() + FRAME_HEADER_SIZE * 2 + hpack.len(),
    ));
    out.extend_from_slice(H2_PRI.as_bytes());

    // Empty client SETTINGS frame: length=0, type=Settings(0x04), flags=0, sid=0.
    out.extend_from_slice(&[0, 0, 0, 0x04, 0, 0, 0, 0, 0]);

    // HEADERS frame: length=hpack.len(), type=Headers(0x01),
    // flags=END_STREAM|END_HEADERS=0x05, stream=1.
    let len = hpack.len() as u32;
    out.push(((len >> 16) & 0xFF) as u8);
    out.push(((len >> 8) & 0xFF) as u8);
    out.push((len & 0xFF) as u8);
    out.push(0x01); // HEADERS
    out.push(0x05); // END_STREAM | END_HEADERS
    out.extend_from_slice(&[0, 0, 0, 1]); // stream id = 1
    out.extend_from_slice(&hpack);
    // Post-condition: a well-formed probe begins with the H2 connection
    // preface and carries exactly preface + 2 frame headers + the HPACK block.
    debug_assert!(
        out.starts_with(H2_PRI.as_bytes()),
        "an HTTP/2 probe must begin with the connection preface"
    );
    debug_assert_eq!(
        out.len(),
        H2_PRI.len() + FRAME_HEADER_SIZE * 2 + hpack.len(),
        "probe length must be preface + SETTINGS + HEADERS header + HPACK block"
    );
    Some(out)
}

/// Walk the buffered H2 frames looking for a HEADERS frame (plus any
/// CONTINUATION frames until END_HEADERS) on stream 1, then HPACK-decode
/// the assembled block via `crate::protocol::mux::hpack::Decoder` and pull `:status`.
///
/// Returns:
///
/// * `Some(true)` — the final `:status` decoded and passes [`is_status_healthy`]
///   (`config.accepted_statuses`, else `config.expected_status`); interim
///   `1xx` HEADERS blocks before it are skipped.
/// * `Some(false)` — `:status` decoded but does not match, the HPACK
///   block was malformed, or a GOAWAY frame arrived.
/// * `None` — buffer truncated mid-frame; caller should keep reading.
///
/// Frames with PADDED / PRIORITY flags are normalised correctly via the
/// `mux::parser` flag constants (`FLAG_PADDED` / `FLAG_PRIORITY`). Unknown
/// HPACK encodings, Huffman-coded values, and CONTINUATION fragmentation
/// all fall through to the decoder rather than the hand-rolled byte walk
/// the previous implementation used.
fn try_parse_h2c_status(buf: &[u8], config: &HealthCheckConfig) -> Option<bool> {
    // RFC 9113 §4.2: the absolute upper bound for SETTINGS_MAX_FRAME_SIZE
    // is 2^24 - 1. The probe never advertises a custom limit, so accept
    // anything within the spec ceiling.
    const MAX_FRAME_SIZE: u32 = (1 << 24) - 1;

    let mut remaining: &[u8] = buf;
    // Buffer accumulating HEADERS + CONTINUATION block fragments for
    // stream 1 until END_HEADERS lands. RFC 9113 §6.10: until the
    // continuation chain ends, no other frames may arrive on the
    // connection, but we still tolerate interleaved control frames
    // for robustness — the decoder only fires on END_HEADERS.
    let mut headers_block: Option<Vec<u8>> = None;
    // One HPACK decoder for the whole walk: an interim HEADERS block may
    // insert into the dynamic table the final block then references.
    let mut decoder = crate::protocol::mux::hpack::Decoder::new();

    while !remaining.is_empty() {
        // The `mux::parser::frame_header` is built from `nom::number::complete`
        // primitives which emit `Err::Error` (not `Err::Incomplete`) on short
        // input, so distinguish "header still arriving" from "header arrived
        // but is malformed" by an explicit length check before parsing.
        if remaining.len() < FRAME_HEADER_SIZE {
            return None;
        }
        let consumable = remaining.len();
        let (rest, header) = match frame_header(remaining, MAX_FRAME_SIZE) {
            Ok(parsed) => parsed,
            // Header bytes are present but parser rejected them: malformed
            // framing (oversized payload, invalid stream-id parity, etc.).
            // → probe is unhealthy.
            Err(_) => return Some(false),
        };
        // Parser post-conditions: it consumes exactly the 9-byte header (never
        // grows its input) and honours the size bound it was handed.
        debug_assert!(
            rest.len() < consumable,
            "frame_header must consume at least the fixed frame header"
        );
        debug_assert_eq!(
            consumable - rest.len(),
            FRAME_HEADER_SIZE,
            "frame_header must consume exactly the fixed-size frame header"
        );
        debug_assert!(
            header.payload_len <= MAX_FRAME_SIZE,
            "frame_header must enforce the max-frame-size bound it was given"
        );

        let payload_len = header.payload_len as usize;
        if rest.len() < payload_len {
            // Body of the frame has not arrived yet.
            return None;
        }
        let (payload, after) = rest.split_at(payload_len);
        // Splitting at the declared payload length must not lose bytes: the
        // payload plus the remainder reconstitute `rest`, and the walk makes
        // forward progress so the loop terminates.
        debug_assert_eq!(
            payload.len(),
            payload_len,
            "payload split must yield exactly the declared payload length"
        );
        debug_assert_eq!(
            payload.len() + after.len(),
            rest.len(),
            "payload + remainder must equal the pre-split buffer"
        );
        debug_assert!(
            after.len() < remaining.len(),
            "each iteration must shrink the remaining buffer to guarantee termination"
        );

        match header.frame_type {
            FrameType::Headers if header.stream_id == 1 => {
                let block = strip_padded_priority(payload, header.flags)?;
                let mut accumulator = headers_block.take().unwrap_or_default();
                accumulator.extend_from_slice(block);
                if header.flags & FLAG_END_HEADERS != 0 {
                    match decode_status_from_block(&mut decoder, &accumulator) {
                        // RFC 9113 §8.1: interim responses arrive as their
                        // own HEADERS before the final one; keep walking.
                        Some(code) if is_interim_status(code) => {}
                        Some(code) => return Some(is_status_healthy(code, config)),
                        None => return Some(false),
                    }
                } else {
                    headers_block = Some(accumulator);
                }
            }
            FrameType::Continuation if header.stream_id == 1 => {
                // CONTINUATION carries no padding/priority flags; the
                // payload is a raw block fragment.
                let Some(mut accumulator) = headers_block.take() else {
                    // CONTINUATION without a preceding HEADERS is a
                    // protocol error per RFC 9113 §6.10.
                    return Some(false);
                };
                accumulator.extend_from_slice(payload);
                if header.flags & FLAG_END_HEADERS != 0 {
                    match decode_status_from_block(&mut decoder, &accumulator) {
                        // RFC 9113 §8.1: interim responses arrive as their
                        // own HEADERS before the final one; keep walking.
                        Some(code) if is_interim_status(code) => {}
                        Some(code) => return Some(is_status_healthy(code, config)),
                        None => return Some(false),
                    }
                } else {
                    headers_block = Some(accumulator);
                }
            }
            FrameType::GoAway => return Some(false),
            // SETTINGS, SETTINGS-ACK, DATA, PING, etc. — keep walking
            // until we find HEADERS on stream 1.
            _ => {}
        }

        remaining = after;
    }
    None
}

/// Trim the optional 1-byte pad-length prefix and the 5-byte priority
/// dependency (RFC 9113 §6.2). Returns `None` when the flags claim
/// padding/priority but the payload is too short to satisfy them; the
/// HEADERS arm of `try_parse_h2c_status` propagates it with `?`, so the
/// probe keeps reading and is judged at EOF (unparsable, unhealthy) or
/// when its timeout fires.
fn strip_padded_priority(payload: &[u8], flags: u8) -> Option<&[u8]> {
    let mut start = 0usize;
    let mut end = payload.len();

    if flags & FLAG_PADDED != 0 {
        let &pad_len = payload.first()?;
        start = 1;
        let pad = pad_len as usize;
        // Trailing padding bytes must fit within the remaining payload
        // (after dropping the 1-byte pad-length prefix) — otherwise the
        // frame is malformed.
        let available = end.checked_sub(start)?;
        if pad > available {
            return None;
        }
        end -= pad;
    }
    if flags & FLAG_PRIORITY != 0 {
        let new_start = start.checked_add(5)?;
        if new_start > end {
            return None;
        }
        start = new_start;
    }
    // Post-condition: the surviving window `[start, end)` lies inside the
    // input payload and never grows it. A returned slice is therefore a
    // sub-slice of the original frame body.
    debug_assert!(
        start <= end && end <= payload.len(),
        "stripped header window [{start}, {end}) must lie within the payload ({})",
        payload.len()
    );
    let block = payload.get(start..end)?;
    debug_assert!(
        block.len() <= payload.len(),
        "stripped block must never be larger than the original payload"
    );
    Some(block)
}

/// Run the walk's `crate::protocol::mux::hpack::Decoder` over an assembled
/// HEADERS block and return its `:status`. Unknown HPACK encodings,
/// malformed integers, Huffman fallbacks, and `:status` values that fail
/// UTF-8 / numeric parsing all yield `None` — the caller records the probe
/// as unhealthy, never panics.
fn decode_status_from_block(
    decoder: &mut crate::protocol::mux::hpack::Decoder,
    block: &[u8],
) -> Option<u32> {
    let mut status: Option<u32> = None;
    let decode_result = decoder.decode_with_cb(block, |name, value| {
        if status.is_some() {
            return;
        }
        if name.as_ref() == b":status"
            && let Ok(s) = std::str::from_utf8(value.as_ref())
            && let Ok(parsed) = s.parse::<u32>()
        {
            status = Some(parsed);
        }
    });
    if decode_result.is_err() {
        return None;
    }
    status
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use mio::net::TcpStream;
    use sozu_command::proto::command::HttpStatusRange;

    use super::*;
    use crate::{
        backends::{Backend, HealthState},
        network::MioNetwork,
    };

    /// The checker of a worker.
    type HealthChecker = super::HealthChecker<MioNetwork>;

    /// An HTTP-mode config judging statuses by `expected_status` and
    /// `accepted_statuses` (given as `(start, end)` pairs).
    fn status_config(expected: u32, accepted: &[(u32, u32)]) -> HealthCheckConfig {
        HealthCheckConfig {
            expected_status: expected,
            accepted_statuses: accepted
                .iter()
                .map(|&(start, end)| HttpStatusRange { start, end })
                .collect(),
            ..h2c_config(0)
        }
    }

    #[test]
    fn test_is_status_healthy_any_2xx() {
        let config = status_config(0, &[]);
        assert!(is_status_healthy(200, &config));
        assert!(is_status_healthy(204, &config));
        assert!(is_status_healthy(299, &config));
        assert!(!is_status_healthy(301, &config));
        assert!(!is_status_healthy(500, &config));
        assert!(!is_status_healthy(0, &config));
    }

    #[test]
    fn test_is_status_healthy_specific() {
        let config = status_config(200, &[]);
        assert!(is_status_healthy(200, &config));
        assert!(!is_status_healthy(204, &config));
        assert!(!is_status_healthy(500, &config));
    }

    #[test]
    fn accepted_statuses_list_of_codes_accepts_only_those_codes() {
        let config = status_config(0, &[(200, 200), (404, 404)]);
        assert!(is_status_healthy(200, &config));
        assert!(is_status_healthy(404, &config));
        assert!(
            !is_status_healthy(204, &config),
            "a 2xx outside the list fails"
        );
        assert!(!is_status_healthy(403, &config));
        assert!(!is_status_healthy(500, &config));
    }

    #[test]
    fn accepted_statuses_ranges_are_inclusive_at_both_bounds() {
        let config = status_config(0, &[(200, 399), (401, 401)]);
        assert!(is_status_healthy(200, &config));
        assert!(is_status_healthy(302, &config));
        assert!(is_status_healthy(399, &config));
        assert!(is_status_healthy(401, &config));
        assert!(!is_status_healthy(199, &config));
        assert!(!is_status_healthy(400, &config));
        assert!(!is_status_healthy(404, &config));
        assert!(!is_status_healthy(500, &config));
    }

    #[test]
    fn accepted_statuses_any_accepts_every_valid_status_but_no_garbage() {
        // `"any"` parses to 100-599 (`parse_http_status_range` in
        // `crates/command/src/config.rs`).
        let config = status_config(0, &[(100, 599)]);
        for status in [100, 200, 301, 401, 404, 500, 503, 599] {
            assert!(is_status_healthy(status, &config), "{status} must pass");
        }
        // An unparsable status line yields 0, never a pass.
        assert!(!is_status_healthy(0, &config));
        assert!(!is_status_healthy(600, &config));
        let buf = b"HTTP/1.1 500 Internal Server Error\r\n\r\n";
        assert_eq!(try_parse_status_line(buf, &config), Some(true));
        let buf = b"HTTP/1.1 garbage\r\n\r\n";
        assert_eq!(try_parse_status_line(buf, &config), Some(false));
    }

    #[test]
    fn accepted_statuses_replace_the_default_2xx_when_expected_status_is_zero() {
        // `expected_status = 0` is the "unset" value: the list alone decides,
        // so a 2xx outside the list fails and a 404 inside it passes.
        let config = status_config(0, &[(404, 404)]);
        assert!(!is_status_healthy(200, &config));
        assert!(is_status_healthy(404, &config));
        // The h2c path judges `:status` with the same rule.
        let block = encode_response_headers(&[(b":status", b"404")]);
        let buf = frame_with_header(0x01, FLAG_END_HEADERS, 1, &block);
        assert_eq!(try_parse_h2c_status(&buf, &config), Some(true));
        let block = encode_response_headers(&[(b":status", b"200")]);
        let buf = frame_with_header(0x01, FLAG_END_HEADERS, 1, &block);
        assert_eq!(try_parse_h2c_status(&buf, &config), Some(false));
    }

    #[test]
    fn http1_interim_responses_are_skipped_for_the_final_status() {
        // Default 2xx: a `103 Early Hints` with headers, then the final 200.
        let default = status_config(0, &[]);
        let buf = b"HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\nHTTP/1.1 200 OK\r\n\r\n";
        assert_eq!(try_parse_status_line(buf, &default), Some(true));
        // `1xx` accepted: an interim `100 Continue` must not stand in for a
        // final 500.
        let informational = status_config(0, &[(100, 199)]);
        let buf = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 500 Internal Server Error\r\n\r\n";
        assert_eq!(try_parse_status_line(buf, &informational), Some(false));
        // `101 Switching Protocols` is final.
        let buf = b"HTTP/1.1 101 Switching Protocols\r\n\r\n";
        assert_eq!(try_parse_status_line(buf, &informational), Some(true));
        // Until the final status line arrives, keep reading.
        for partial in [
            &b"HTTP/1.1 100 Continue\r\n"[..],
            b"HTTP/1.1 100 Continue\r\n\r\n",
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200",
        ] {
            assert_eq!(
                try_parse_status_line(partial, &default),
                None,
                "{partial:?}"
            );
        }
    }

    #[test]
    fn h2c_interim_headers_are_skipped_for_the_final_status() {
        // One encoder for both blocks, as a server would use. `x-hint` is
        // not in the HPACK static table, so the encoder inserts it in the
        // dynamic table with the interim block and the final block refers
        // to that entry: a decoder rebuilt per block cannot decode it.
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut interim = Vec::new();
        encoder.encode_into(
            [(&b":status"[..], &b"103"[..]), (b"x-hint", b"warm")],
            &mut interim,
        );
        let mut last = Vec::new();
        encoder.encode_into(
            [(&b":status"[..], &b"200"[..]), (b"x-hint", b"warm")],
            &mut last,
        );
        let mut buf = frame_with_header(0x01, FLAG_END_HEADERS, 1, &interim);
        assert_eq!(
            try_parse_h2c_status(&buf, &h2c_config(0)),
            None,
            "wait for the final HEADERS"
        );
        buf.extend_from_slice(&frame_with_header(0x01, FLAG_END_HEADERS, 1, &last));
        assert_eq!(try_parse_h2c_status(&buf, &h2c_config(0)), Some(true));
        // `1xx` accepted: the interim block is still not the verdict.
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut interim = Vec::new();
        encoder.encode_into([(&b":status"[..], &b"100"[..])], &mut interim);
        let mut last = Vec::new();
        encoder.encode_into([(&b":status"[..], &b"500"[..])], &mut last);
        let mut buf = frame_with_header(0x01, FLAG_END_HEADERS, 1, &interim);
        buf.extend_from_slice(&frame_with_header(0x01, FLAG_END_HEADERS, 1, &last));
        assert_eq!(
            try_parse_h2c_status(&buf, &status_config(0, &[(100, 199)])),
            Some(false)
        );
    }

    /// A connect-only probe of a `unix_path` backend passes once its socket
    /// accepted the dial, although std's `peer_addr` refuses its AF_UNIX peer.
    #[test]
    fn tcp_connect_outcome_passes_a_listening_unix_backend() {
        let path =
            std::env::temp_dir().join(format!("sozu-health-unix-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let stream =
            crate::network::connect_backend("127.0.0.1:1".parse().unwrap(), path.to_str()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut outcome = tcp_connect_outcome(&stream);
        while outcome.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            outcome = tcp_connect_outcome(&stream);
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(outcome, Some(true), "a listening unix backend must pass");
    }

    #[test]
    fn tcp_connect_outcome_reports_established_and_refused() {
        // Established: a listener completes the handshake in the kernel
        // without `accept`.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stream = TcpStream::connect(address).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut outcome = tcp_connect_outcome(&stream);
        while outcome.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            outcome = tcp_connect_outcome(&stream);
        }
        assert_eq!(outcome, Some(true), "a listening backend must pass");

        // Refused: a socket bound but never listening holds its port, so
        // no concurrent test can take it while the kernel answers RST.
        drop(stream);
        drop(listener);
        let closed =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        closed
            .bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())
            .unwrap();
        let address = closed.local_addr().unwrap().as_socket().unwrap();
        let stream = TcpStream::connect(address).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut outcome = tcp_connect_outcome(&stream);
        while outcome.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            outcome = tcp_connect_outcome(&stream);
        }
        assert_eq!(outcome, Some(false), "a refused connection must fail");
    }

    /// An unset probe port keeps the backend's data port; a set one
    /// replaces the port alone, on IPv4 and IPv6.
    #[test]
    fn probe_address_replaces_only_the_port_when_one_is_set() {
        for address in ["192.0.2.10:8080", "[2001:db8::10]:8080"] {
            let address: SocketAddr = address.parse().unwrap();
            assert_eq!(
                probe_address(address, None),
                address,
                "an unset probe port keeps the data port"
            );
            for port in [1, 9090, 65535] {
                let probed = probe_address(address, Some(port));
                assert_eq!(probed.ip(), address.ip(), "the probe keeps the backend IP");
                assert_eq!(
                    u32::from(probed.port()),
                    port,
                    "the probe dials its own port"
                );
            }
        }
        assert_eq!(
            probe_address("[2001:db8::10]:8080".parse().unwrap(), Some(9090)).to_string(),
            "[2001:db8::10]:9090",
            "an IPv6 probe address renders bracketed, as the Host header needs"
        );
    }

    /// The proxy refuses a response whose reason phrase is in Latin-1, unless
    /// it is built with `tolerant-http1-parser`. A probe does the same: it
    /// would else mark DOWN a backend that the proxy serves. Run this test with
    /// that feature too.
    ///
    /// To SEE THIS RED: with the feature, read the whole line as UTF-8; without
    /// it, do not.
    #[test]
    fn a_reason_phrase_in_latin_1_is_judged_as_the_proxy_does() {
        let config = status_config(0, &[]);
        let is_read = cfg!(feature = "tolerant-http1-parser");
        let final_status = b"HTTP/1.1 200 Succ\xe8s\r\n\r\n";
        assert_eq!(
            try_parse_status_line(final_status, &config),
            is_read.then_some(true)
        );
        let refused = b"HTTP/1.1 500 \xc9chec\r\n\r\n";
        assert_eq!(
            try_parse_status_line(refused, &config),
            is_read.then_some(false)
        );
        let interim = b"HTTP/1.1 103 \xc0 suivre\r\n\r\nHTTP/1.1 200 OK\r\n\r\n";
        assert_eq!(
            try_parse_status_line(interim, &config),
            is_read.then_some(true)
        );
        // In UTF-8, it never hides the status.
        let utf_8 = "HTTP/1.1 200 Succès\r\n\r\n".as_bytes();
        assert_eq!(try_parse_status_line(utf_8, &config), Some(true));
        // The status itself is never in Latin-1.
        let garbage = b"HTTP/1.1 2\xb20 OK\r\n\r\n";
        assert_eq!(
            try_parse_status_line(garbage, &config),
            is_read.then_some(false)
        );
    }

    #[test]
    fn test_try_parse_status_line() {
        let config = HealthCheckConfig {
            uri: "/health".to_owned(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            expected_status: 0,
            mode: HealthCheckMode::Http as i32,
            accepted_statuses: Vec::new(),
            port: None,
            headers: Vec::new(),
            method: None,
            tls: None,
            alpn: None,
        };

        let buf = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(try_parse_status_line(buf, &config), Some(true));

        let buf = b"HTTP/1.1 500 Internal Server Error\r\n\r\n";
        assert_eq!(try_parse_status_line(buf, &config), Some(false));

        let buf = b"HTTP/1.1 200";
        assert_eq!(try_parse_status_line(buf, &config), None);
    }

    #[test]
    fn test_health_state_transitions() {
        let mut state = HealthState::default();
        assert!(state.is_healthy());

        assert!(!state.record_failure(3));
        assert!(!state.record_failure(3));
        assert!(state.is_healthy());

        assert!(state.record_failure(3));
        assert!(!state.is_healthy());

        assert!(!state.record_success(3));
        assert!(!state.record_success(3));
        assert!(!state.is_healthy());

        assert!(state.record_success(3));
        assert!(state.is_healthy());
    }

    /// The health of the backend `backend_id` at `address` in `cluster`.
    fn is_healthy_by_id(
        backends: &Rc<RefCell<BackendMap>>,
        cluster: &str,
        backend_id: &str,
        address: SocketAddr,
    ) -> bool {
        backends.borrow().backends[cluster]
            .find_backend_by_identity(backend_id, &address)
            .expect("the backend is in the cluster")
            .borrow()
            .health
            .is_healthy()
    }

    /// #1821: a probe launched before `RemoveBackend` can complete after the
    /// same id and address are added again; its result belongs to the
    /// removed incarnation and must not mark the replacement DOWN.
    #[test]
    fn late_result_after_remove_and_readd_same_identity_does_not_mutate_replacement() {
        const CLUSTER: &str = "late-result-cluster";
        const BACKEND: &str = "late-result-backend";
        let address: SocketAddr = "127.0.0.1:23110".parse().unwrap();
        let mut backend_map = BackendMap::new();
        backend_map.add_backend(CLUSTER, Backend::new(BACKEND, address, None, None, None));
        let backends = Rc::new(RefCell::new(backend_map));
        // What `initiate_checks` captures when it launches the probe, and a
        // session still holding the removed backend, which keeps it alive.
        let held = Rc::clone(&backends.borrow().backends[CLUSTER].backends[0]);
        let stale = Rc::downgrade(&held);

        assert!(
            backends
                .borrow_mut()
                .remove_backend(CLUSTER, BACKEND, &address)
        );
        backends
            .borrow_mut()
            .add_backend(CLUSTER, Backend::new(BACKEND, address, None, None, None));

        let mut config = h2c_config(0);
        config.unhealthy_threshold = 1;
        HealthChecker::record_check_result(
            &backends,
            CLUSTER,
            &stale,
            Err(ProbeFailure::Connect),
            &config,
            Instant::now(),
        );
        assert!(
            is_healthy_by_id(&backends, CLUSTER, BACKEND, address),
            "a late result from the removed incarnation must not mark its replacement DOWN"
        );

        // Positive control: a result for the replacement does apply.
        let current = Rc::downgrade(&backends.borrow().backends[CLUSTER].backends[0]);
        HealthChecker::record_check_result(
            &backends,
            CLUSTER,
            &current,
            Err(ProbeFailure::Connect),
            &config,
            Instant::now(),
        );
        assert!(
            !is_healthy_by_id(&backends, CLUSTER, BACKEND, address),
            "a result for the live incarnation must mark it DOWN"
        );
    }

    /// A backend that failed its requests for long is not tried for as long, under
    /// `REQUEST_LATENCY` (`crates/proto/src/request_latency.rs`). Its health check knows better:
    /// once that one finds it up again, the failures are of the past.
    ///
    /// TO SEE THIS RED: in `HealthChecker::record_check_result`, drop the call of
    /// `RequestLatency::forgive`. Or make it whenever a check passes: a backend whose page for
    /// checks is fine while its requests fail is then tried each time.
    #[test]
    fn a_backend_that_is_up_again_is_forgiven_its_failed_requests() {
        const CLUSTER: &str = "forgiven-cluster";
        let address: SocketAddr = "127.0.0.1:23111".parse().unwrap();
        let mut backend_map = BackendMap::new();
        backend_map.add_backend(CLUSTER, Backend::new("b", address, None, None, None));
        let backend = Rc::clone(&backend_map.backends[CLUSTER].backends[0]);
        let backends = Rc::new(RefCell::new(backend_map));
        let now = Instant::now();
        {
            let latency = &mut backend.borrow_mut().request_latency;
            latency.requests_sent(1);
            latency.asked(now);
            latency.failed(Duration::from_millis(1), now);
        }

        let mut config = h2c_config(0);
        (config.healthy_threshold, config.unhealthy_threshold) = (2, 1);
        for (outcome, is_forgiven) in [
            (Ok(()), false),
            (Err(ProbeFailure::Connect), false),
            (Ok(()), false),
            (Ok(()), true),
        ] {
            let current = Rc::downgrade(&backend);
            HealthChecker::record_check_result(&backends, CLUSTER, &current, outcome, &config, now);
            let fastest = crate::request_latency::SHORTEST;
            let expected = backend.borrow().expected_latency(fastest, now);
            assert_eq!(expected == fastest, is_forgiven, "{expected}");
        }
    }

    /// #1821: duplicate-probe detection is per backend incarnation. A probe
    /// still in flight for a removed incarnation must not delay the first
    /// probe of a replacement re-added with the same id and address.
    #[test]
    fn in_flight_probe_for_removed_incarnation_does_not_block_replacement_probe() {
        const CLUSTER: &str = "in-flight-incarnation-cluster";
        const BACKEND: &str = "in-flight-incarnation-backend";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let poll = mio::Poll::new().unwrap();
        let mut backend_map = BackendMap::new();
        backend_map.add_backend(CLUSTER, Backend::new(BACKEND, address, None, None, None));
        backend_map
            .health_check_configs
            .insert(CLUSTER.into(), h2c_config(0));
        let backends = Rc::new(RefCell::new(backend_map));
        let mut checker =
            HealthChecker::new(crate::clock::tls_time(), Arc::new(RootCertStore::empty()));

        checker.initiate_checks(&backends, &MioNetwork::of(&poll).unwrap(), Instant::now());
        assert_eq!(
            checker.in_flight.len(),
            1,
            "the first cycle probes the backend"
        );

        assert!(
            backends
                .borrow_mut()
                .remove_backend(CLUSTER, BACKEND, &address)
        );
        backends
            .borrow_mut()
            .add_backend(CLUSTER, Backend::new(BACKEND, address, None, None, None));
        let replacement = Rc::clone(&backends.borrow().backends[CLUSTER].backends[0]);

        // Make the cluster due again while the removed incarnation's probe
        // is still in flight.
        let next_cycle = Instant::now() + Duration::from_secs(12);
        checker.initiate_checks(&backends, &MioNetwork::of(&poll).unwrap(), next_cycle);
        assert_eq!(
            checker.in_flight.len(),
            2,
            "the replacement must be probed without waiting for the removed incarnation's probe"
        );
        assert!(
            std::ptr::eq(
                checker.in_flight[1].backend.as_ptr(),
                Rc::as_ptr(&replacement)
            ),
            "the new probe targets the replacement incarnation"
        );
    }

    /// A cluster whose cycle is due waits while it has no backend, and while each of
    /// its backends has a probe in flight. It is probed on the first turn after that,
    /// not one interval later. Dropping its probes forgets its last cycle: it is then
    /// probed at once, like a new one.
    #[test]
    fn a_cluster_that_is_due_is_probed_as_soon_as_it_can_be() {
        const CLUSTER: &str = "due-cluster";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let poll = mio::Poll::new().unwrap();
        let backends = Rc::new(RefCell::new(BackendMap::new()));
        let add = |id| {
            let backend = Backend::new(id, address, None, None, None);
            backends.borrow_mut().add_backend(CLUSTER, backend);
        };
        let config = HealthCheckConfig {
            interval: 1_000,
            timeout: 5_000,
            ..h2c_config(0)
        };
        let set = |config| {
            let mut backends = backends.borrow_mut();
            backends.set_health_check_config(CLUSTER, config);
        };
        set(Some(config.to_owned()));

        // What a turn leaves in flight: the second at which each probe left. The
        // checker is never told that a socket is ready, so they end out of time.
        let start = Instant::now();
        let turn = |checker: &mut HealthChecker, second| {
            let now = start + Duration::from_secs(second);
            checker.poll(&backends, &MioNetwork::of(&poll).unwrap(), now);
            let left = checker.in_flight.iter().map(|check| check.started_at);
            left.map(|left| (left - start).as_secs())
                .collect::<Vec<_>>()
        };
        let mut checker =
            HealthChecker::new(crate::clock::tls_time(), Arc::new(RootCertStore::empty()));
        assert!(
            turn(&mut checker, 0).is_empty(),
            "there is no backend to probe"
        );
        assert!(turn(&mut checker, 1).is_empty());
        add("b1");
        assert_eq!(turn(&mut checker, 2), [2]);
        assert_eq!(
            turn(&mut checker, 1_300),
            [2],
            "the cycle is due and `b1` is not free"
        );
        add("b2");
        assert_eq!(turn(&mut checker, 1_301), [2, 1_301]);
        assert_eq!(
            turn(&mut checker, 5_003),
            [1_301],
            "the probe of `b1` ran out of time"
        );
        assert_eq!(turn(&mut checker, 5_004), [1_301, 5_004]);

        checker.remove_cluster(CLUSTER);
        assert_eq!(turn(&mut checker, 5_005), [5_005, 5_005]);
        checker.remove_cluster(CLUSTER);
        set(None);
        assert!(turn(&mut checker, 5_006).is_empty(), "the check is gone");
        set(Some(config));
        assert_eq!(turn(&mut checker, 5_007), [5_007, 5_007]);
    }

    /// A cycle comes one interval after the last one, or up to a fifth of it later.
    /// How much later depends on the cluster: they do not all go at once.
    #[test]
    fn the_clusters_spread_their_cycles_over_a_fifth_of_the_interval() {
        let config = h2c_config(0);
        let interval = Duration::from_secs(config.interval.into());
        let spread = interval / 5;
        let mut clusters = [0; 10];
        for index in 0..1_000 {
            let cluster_id = ClusterId::from(format!("cluster-{index}"));
            let later = jittered_interval(&cluster_id, &config) - interval;
            assert!(later < spread, "{cluster_id} waits {later:?} more");
            clusters[(later.as_millis() * 10 / spread.as_millis()) as usize] += 1;
        }
        // Each tenth of the spread gets a share of them.
        assert!(
            clusters.iter().all(|count| (50..200).contains(count)),
            "{clusters:?}"
        );
    }

    /// A probe `port` moves the dial off the data port: the probe reaches
    /// the listener on the probe port, none on the data port, and keeps the
    /// exact backend incarnation it was launched for.
    #[test]
    fn probe_dials_the_probe_port_not_the_data_port() {
        const CLUSTER: &str = "probe-port-cluster";
        let data = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        data.set_nonblocking(true).unwrap();
        probe.set_nonblocking(true).unwrap();
        let address = data.local_addr().unwrap();
        let poll = mio::Poll::new().unwrap();
        let mut backend_map = BackendMap::new();
        backend_map.add_backend(CLUSTER, Backend::new("b", address, None, None, None));
        backend_map.health_check_configs.insert(
            CLUSTER.into(),
            HealthCheckConfig {
                mode: HealthCheckMode::Tcp as i32,
                port: Some(u32::from(probe.local_addr().unwrap().port())),
                ..h2c_config(0)
            },
        );
        let backends = Rc::new(RefCell::new(backend_map));
        let mut checker =
            HealthChecker::new(crate::clock::tls_time(), Arc::new(RootCertStore::empty()));

        checker.initiate_checks(&backends, &MioNetwork::of(&poll).unwrap(), Instant::now());

        assert_eq!(checker.in_flight.len(), 1);
        assert_eq!(
            checker.in_flight[0].address,
            probe.local_addr().unwrap(),
            "the probe names the address it dials"
        );
        assert!(
            std::ptr::eq(
                checker.in_flight[0].backend.as_ptr(),
                Rc::as_ptr(&backends.borrow().backends[CLUSTER].backends[0])
            ),
            "the probe keeps the incarnation it was launched for"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let accepted = loop {
            match probe.accept() {
                Ok(_) => break true,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept on the probe port failed: {e}"),
            }
        };
        assert!(accepted, "the probe port listener must receive the dial");
        assert!(
            matches!(data.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "the data port must not be dialed"
        );
    }

    /// Run `checker` the way the server loop does until `done` holds or
    /// `deadline` passes: wait on a real `mio::Poll`, hand every event of a
    /// probe socket to `HealthChecker::ready`, then progress the checks.
    /// Nothing else wakes a probe, so a pass that leaves bytes unread gets no
    /// second chance unless the kernel raises a new edge.
    fn pump_probes(
        checker: &mut HealthChecker,
        backends: &Rc<RefCell<BackendMap>>,
        poll: &mut mio::Poll,
        events: &mut mio::Events,
        deadline: Instant,
        done: impl Fn(&HealthChecker) -> bool,
    ) -> bool {
        while !done(checker) {
            if Instant::now() >= deadline {
                return false;
            }
            poll.poll(events, Some(Duration::from_millis(50))).unwrap();
            for event in events.iter() {
                let token = Token(event.token().0);
                if checker.owns_token(token) {
                    checker.ready(token);
                }
            }
            checker.progress_checks(backends, &MioNetwork::of(poll).unwrap(), Instant::now());
        }
        true
    }

    /// Probe one backend whose listener, once the probe has sent its whole
    /// request, answers with `burst` in a single write and then keeps the
    /// connection open (a close would raise one more edge and one more read).
    /// The probe timeout is 30 s, so only a verdict can end the probe inside
    /// the 2 s window. Returns the probes still in flight afterwards and the
    /// backend's `(consecutive_successes, consecutive_failures)`.
    fn probe_answered_by_one_burst(h2c: bool, burst: &[u8]) -> (usize, (u32, u32)) {
        const CLUSTER: &str = "one-burst-cluster";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut poll = mio::Poll::new().unwrap();
        let mut events = mio::Events::with_capacity(16);
        let mut backend_map = BackendMap::new();
        backend_map.add_backend(CLUSTER, Backend::new("b", address, None, None, None));
        backend_map.health_check_configs.insert(
            CLUSTER.into(),
            HealthCheckConfig {
                timeout: 30,
                ..h2c_config(0)
            },
        );
        if h2c {
            backend_map.cluster_http2.insert(CLUSTER.into(), true);
        }
        let backends = Rc::new(RefCell::new(backend_map));
        let mut checker =
            HealthChecker::new(crate::clock::tls_time(), Arc::new(RootCertStore::empty()));

        checker.initiate_checks(&backends, &MioNetwork::of(&poll).unwrap(), Instant::now());
        assert_eq!(checker.in_flight.len(), 1, "one probe is launched");

        // The probe writes its request, then reads: nothing has been
        // answered yet, so that first read finds an empty queue.
        let request_sent = pump_probes(
            &mut checker,
            &backends,
            &mut poll,
            &mut events,
            Instant::now() + Duration::from_secs(5),
            |checker| {
                checker
                    .in_flight
                    .first()
                    .is_none_or(|check| check.request_bytes.is_none())
            },
        );
        assert!(request_sent, "the probe must send its request");
        assert_eq!(
            checker.in_flight_len(),
            1,
            "nothing has been answered yet, so the probe is still waiting"
        );

        let (mut accepted, _) = listener.accept().expect("the probe dialed the listener");
        accepted.write_all(burst).unwrap();

        pump_probes(
            &mut checker,
            &backends,
            &mut poll,
            &mut events,
            Instant::now() + Duration::from_secs(2),
            |checker| checker.in_flight_len() == 0,
        );
        let health = backends.borrow().backends[CLUSTER].backends[0]
            .borrow()
            .health
            .clone();
        drop(accepted);
        (
            checker.in_flight_len(),
            (health.consecutive_successes, health.consecutive_failures),
        )
    }

    /// The worker was held up past the deadline of a probe: what its backend said
    /// waits in the socket, and no event told of it. The probe is judged on that,
    /// and only fails for want of an answer when there is none.
    ///
    /// To SEE THIS RED: in `progress_checks`, count a late probe as failed before it
    /// is read, read it only when `ready` has its token, or let it ask.
    #[test]
    fn a_probe_past_its_deadline_is_read_before_it_is_judged() {
        const CLUSTER: &str = "held-up-cluster";
        let answer = |status: &str| Some(format!("HTTP/1.1 {status}\r\n\r\n"));
        // (mode, what the backend said, `(consecutive_successes, consecutive_failures)`)
        let cases = [
            (HealthCheckMode::Http, answer("200 OK"), (1, 0)),
            (HealthCheckMode::Http, answer("500 No"), (0, 1)),
            (HealthCheckMode::Http, None, (0, 1)),
            // The connection is all that it asks for.
            (HealthCheckMode::Tcp, None, (1, 0)),
            // These have yet to begin the handshake, and it is too late.
            (HealthCheckMode::Https, None, (0, 1)),
            (HealthCheckMode::Tls, None, (0, 1)),
        ];
        for (mode, said, counts) in cases {
            let case = format!("{mode:?}, {said:?}");
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let mut poll = mio::Poll::new().unwrap();
            let mut events = mio::Events::with_capacity(16);
            let mut backend_map = BackendMap::new();
            backend_map.add_backend(CLUSTER, Backend::new("b", address, None, None, None));
            let is_tls = matches!(mode, HealthCheckMode::Https | HealthCheckMode::Tls);
            let config = HealthCheckConfig {
                mode: mode as i32,
                timeout: 30,
                tls: is_tls.then(|| BackendTlsConfig {
                    verification: Some(BackendTlsVerification::None as i32),
                    ..Default::default()
                }),
                ..h2c_config(0)
            };
            backend_map
                .health_check_configs
                .insert(CLUSTER.into(), config);
            let backends = Rc::new(RefCell::new(backend_map));
            let mut checker =
                HealthChecker::new(crate::clock::tls_time(), Arc::new(RootCertStore::empty()));
            let start = Instant::now();
            checker.poll(&backends, &MioNetwork::of(&poll).unwrap(), start);
            assert_eq!(
                checker.next_deadline(),
                Some(start + Duration::from_secs(30))
            );
            let (mut accepted, _) = listener.accept().expect("the probe dialed the listener");
            if mode == HealthCheckMode::Http {
                let asked = |checker: &HealthChecker| checker.in_flight[0].request_bytes.is_none();
                let until = Instant::now() + Duration::from_secs(5);
                let network = &mut poll;
                assert!(
                    pump_probes(&mut checker, &backends, network, &mut events, until, asked),
                    "{case}: the probe must send its request"
                );
            }
            if let Some(said) = said {
                accepted.write_all(said.as_bytes()).unwrap();
                let mut byte = [0];
                while checker.in_flight[0].stream.peek(&mut byte).is_err() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }

            let deadline = checker.next_deadline().expect("a probe is in flight");
            checker.progress_checks(&backends, &MioNetwork::of(&poll).unwrap(), deadline);

            assert_eq!(checker.in_flight_len(), 0, "{case}: it is over");
            assert_eq!(checker.next_deadline(), None);
            let backends = backends.borrow();
            let backend = backends.backends[CLUSTER].backends[0].borrow();
            let health = &backend.health;
            assert_eq!(
                (health.consecutive_successes, health.consecutive_failures),
                counts,
                "{case}"
            );
            if is_tls {
                let mut heard = Vec::new();
                std::io::Read::read_to_end(&mut accepted, &mut heard).unwrap();
                assert_eq!(heard, b"", "{case}: nothing is asked for too late");
            }
        }
    }

    /// Control for the two tests below: a response that fits in the probe's
    /// first read is judged, through the same harness, from one burst.
    #[test]
    fn probe_judges_a_response_that_fits_one_read() {
        let block = encode_response_headers(&[(b":status", b"200")]);
        let h2c_burst = frame_with_header(0x01, FLAG_END_HEADERS, 1, &block);
        assert!(h2c_burst.len() < 256);
        assert_eq!(probe_answered_by_one_burst(true, &h2c_burst), (0, (1, 0)));

        let h1_burst = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(probe_answered_by_one_burst(false, h1_burst), (0, (1, 0)));
    }

    /// The probe reads at most 256 bytes per readiness edge, and a socket
    /// registered edge-triggered raises no second edge for bytes already
    /// queued. An h2c response whose stream-1 HEADERS frame ends past that
    /// first read, delivered in one burst by a backend that keeps the
    /// connection open, must still be judged; today it waits out the probe
    /// timeout. `doc/health_checks.md` promises 4096 bytes.
    #[test]
    fn h2c_probe_judges_a_headers_frame_larger_than_one_read() {
        let pad = "0123456789abcdef".repeat(75);
        let block = encode_response_headers(&[(b":status", b"200"), (b"x-pad", pad.as_bytes())]);
        let burst = frame_with_header(0x01, FLAG_END_HEADERS, 1, &block);
        assert!(
            burst.len() > 2 * 256,
            "the burst outlasts two 256-byte reads"
        );
        assert!(
            burst.len() < 4096,
            "the burst is within the documented limit"
        );
        assert_eq!(
            try_parse_h2c_status(&burst, &h2c_config(0)),
            Some(true),
            "the burst is one complete, healthy response"
        );

        let (in_flight, (successes, failures)) = probe_answered_by_one_burst(true, &burst);

        assert_eq!(
            in_flight, 0,
            "the probe must judge a complete response delivered in one burst"
        );
        assert_eq!(
            (successes, failures),
            (1, 0),
            "a healthy response counts as one success"
        );
    }

    /// Same defect over HTTP/1.1: an interim `103` whose header section and
    /// the final status line that follows it end past the first 256 bytes.
    #[test]
    fn h1_probe_judges_an_interim_response_larger_than_one_read() {
        let pad = "0123456789abcdef".repeat(40);
        let burst = format!(
            "HTTP/1.1 103 Early Hints\r\nLink: </a.css>; rel=preload\r\nX-Pad: {pad}\r\n\r\n\
             HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"
        );
        assert!(
            burst.len() > 2 * 256,
            "the burst outlasts two 256-byte reads"
        );
        assert!(
            burst.len() < 4096,
            "the burst is within the documented limit"
        );
        assert_eq!(
            try_parse_status_line(burst.as_bytes(), &h2c_config(0)),
            Some(true),
            "the burst is one complete, healthy response"
        );

        let (in_flight, (successes, failures)) =
            probe_answered_by_one_burst(false, burst.as_bytes());

        assert_eq!(
            in_flight, 0,
            "the probe must judge a complete response delivered in one burst"
        );
        assert_eq!(
            (successes, failures),
            (1, 0),
            "a healthy response counts as one success"
        );
    }

    /// A status that ends within the 4096 bytes that a probe reads is judged,
    /// however the response is cut into packets.
    #[test]
    fn probe_judges_a_status_that_ends_at_the_limit_however_it_is_cut() {
        const CLUSTER: &str = "cut-response-cluster";
        let status = "HTTP/1.1 200 OK\r\n";
        let rest = format!("Content-Length: 300\r\n\r\n{}", "y".repeat(300));
        for (end, health) in [(3842, (1, 0)), (4096, (1, 0)), (4097, (0, 1))] {
            let interim = "HTTP/1.1 103 Early Hints\r\nX-Pad: ";
            let pad = "x".repeat(end - interim.len() - 4 - status.len());
            let response = format!("{interim}{pad}\r\n\r\n{status}{rest}");
            assert_eq!(&response[end - status.len()..end], status);

            let whole = probe_answered_by_one_burst(false, response.as_bytes());
            assert_eq!(whole, (0, health), "a status that ends at byte {end}");

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let mut poll = mio::Poll::new().unwrap();
            let mut events = mio::Events::with_capacity(16);
            let mut backend_map = BackendMap::new();
            backend_map.add_backend(CLUSTER, Backend::new("b", address, None, None, None));
            let config = HealthCheckConfig {
                timeout: 30,
                ..h2c_config(0)
            };
            let configs = &mut backend_map.health_check_configs;
            configs.insert(CLUSTER.into(), config);
            let backends = Rc::new(RefCell::new(backend_map));
            let mut checker =
                HealthChecker::new(crate::clock::tls_time(), Arc::new(RootCertStore::empty()));
            checker.initiate_checks(&backends, &MioNetwork::of(&poll).unwrap(), Instant::now());
            let (mut accepted, _) = listener.accept().expect("the probe dialed the listener");

            // The first byte comes alone: every later read starts one byte further
            // than when they all come together.
            let (first, rest) = response.as_bytes().split_at(1);
            for (part, left) in [(first, 1), (rest, 0)] {
                accepted.write_all(part).unwrap();
                let is_read = pump_probes(
                    &mut checker,
                    &backends,
                    &mut poll,
                    &mut events,
                    Instant::now() + Duration::from_secs(5),
                    |checker| {
                        let mut read = checker.in_flight.iter().map(|check| &check.response_buf);
                        checker.in_flight_len() == left && read.all(|read| *read == first)
                    },
                );
                assert!(is_read, "{} bytes of a response", part.len());
            }
            let cut = backends.borrow().backends[CLUSTER].backends[0]
                .borrow()
                .health
                .to_owned();
            let cut = (cut.consecutive_successes, cut.consecutive_failures);
            assert_eq!(cut, health, "a status that ends at byte {end}, cut");
        }
    }

    /// A `unix_path` backend whose cluster sets no probe `port` is probed
    /// through its UNIX socket, with the exact incarnation retained; its
    /// identity `address` is never dialed.
    #[test]
    fn unix_backend_without_probe_port_is_probed_through_its_socket() {
        const CLUSTER: &str = "unix-probe-cluster";
        let path =
            std::env::temp_dir().join(format!("sozu-health-init-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let poll = mio::Poll::new().unwrap();
        // Nothing listens on this identity address.
        let address: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let mut backend_map = BackendMap::new();
        backend_map.add_backend(
            CLUSTER,
            Backend::new("u", address, None, None, None)
                .with_unix_path(path.to_str().map(ToOwned::to_owned)),
        );
        backend_map.health_check_configs.insert(
            CLUSTER.into(),
            HealthCheckConfig {
                mode: HealthCheckMode::Tcp as i32,
                ..h2c_config(0)
            },
        );
        let backends = Rc::new(RefCell::new(backend_map));
        let mut checker =
            HealthChecker::new(crate::clock::tls_time(), Arc::new(RootCertStore::empty()));

        checker.initiate_checks(&backends, &MioNetwork::of(&poll).unwrap(), Instant::now());

        assert_eq!(checker.in_flight.len(), 1);
        assert_eq!(
            socket2::SockRef::from(&checker.in_flight[0].stream)
                .domain()
                .unwrap(),
            socket2::Domain::UNIX,
            "a unix_path backend is probed over its UNIX socket"
        );
        assert!(
            std::ptr::eq(
                checker.in_flight[0].backend.as_ptr(),
                Rc::as_ptr(&backends.borrow().backends[CLUSTER].backends[0])
            ),
            "the probe keeps the incarnation it was launched for"
        );
        listener.accept().expect("the socket receives the dial");
        std::fs::remove_file(&path).unwrap();
    }

    /// #1821: two ids may share an address; a probe result updates the id
    /// that was probed, never the first sibling at that address.
    #[test]
    fn probe_result_updates_the_backend_id_that_was_probed() {
        const CLUSTER: &str = "sibling-cluster";
        let address: SocketAddr = "127.0.0.1:23111".parse().unwrap();
        let mut backend_map = BackendMap::new();
        backend_map.add_backend(CLUSTER, Backend::new("a", address, None, None, None));
        backend_map.add_backend(CLUSTER, Backend::new("b", address, None, None, None));
        let backends = Rc::new(RefCell::new(backend_map));
        let probed = Rc::downgrade(
            backends.borrow().backends[CLUSTER]
                .find_backend_by_identity("b", &address)
                .unwrap(),
        );

        let mut config = h2c_config(0);
        config.unhealthy_threshold = 1;
        HealthChecker::record_check_result(
            &backends,
            CLUSTER,
            &probed,
            Err(ProbeFailure::Connect),
            &config,
            Instant::now(),
        );
        assert_eq!(
            (
                is_healthy_by_id(&backends, CLUSTER, "a", address),
                is_healthy_by_id(&backends, CLUSTER, "b", address),
            ),
            (true, false),
            "a failed probe for backend b must mutate b, not the first backend at its address"
        );
    }

    fn h2c_config(expected: u32) -> HealthCheckConfig {
        HealthCheckConfig {
            uri: "/health".to_owned(),
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            expected_status: expected,
            mode: HealthCheckMode::Http as i32,
            accepted_statuses: Vec::new(),
            port: None,
            headers: Vec::new(),
            method: None,
            tls: None,
            alpn: None,
        }
    }

    /// Wrap an HPACK-encoded header block in an H2 frame header with the
    /// given type, flags and stream id. Frame body bytes live in
    /// `payload`.
    fn frame_with_header(frame_type: u8, flags: u8, sid: u32, payload: &[u8]) -> Vec<u8> {
        let payload_len = payload.len();
        let mut out = Vec::with_capacity(FRAME_HEADER_SIZE + payload_len);
        out.push(((payload_len >> 16) & 0xFF) as u8);
        out.push(((payload_len >> 8) & 0xFF) as u8);
        out.push((payload_len & 0xFF) as u8);
        out.push(frame_type);
        out.push(flags);
        out.extend_from_slice(&sid.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Encode `:status <code>` (plus optional extra response headers) into
    /// a fresh HPACK block via the same encoder the live mux uses. This
    /// keeps the tests aligned with whatever the encoder picks for static
    /// vs. literal vs. Huffman encoding instead of pinning bytes.
    fn encode_response_headers(headers: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut encoder = crate::protocol::mux::hpack::Encoder::new();
        let mut out = Vec::new();
        encoder.encode_into(headers.iter().copied(), &mut out);
        out
    }

    #[test]
    fn build_h2c_probe_starts_with_preface_and_frames() {
        let bytes = build_h2c_probe_bytes("/health", "127.0.0.1:8080".parse().unwrap(), &[])
            .expect("a headerless probe is always built");

        // Connection preface (24 bytes).
        assert!(bytes.starts_with(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"));

        // SETTINGS frame after the preface: empty payload, type=0x04, flags=0, sid=0.
        let settings_start = 24;
        assert_eq!(&bytes[settings_start..settings_start + 3], &[0u8, 0, 0]); // length = 0
        assert_eq!(bytes[settings_start + 3], 0x04); // SETTINGS
        assert_eq!(bytes[settings_start + 4], 0); // flags
        assert_eq!(
            &bytes[settings_start + 5..settings_start + 9],
            &[0u8, 0, 0, 0]
        );

        // HEADERS frame on stream 1, END_STREAM | END_HEADERS = 0x05.
        let headers_start = settings_start + 9;
        assert_eq!(bytes[headers_start + 3], 0x01); // HEADERS
        assert_eq!(bytes[headers_start + 4], 0x05);
        assert_eq!(
            &bytes[headers_start + 5..headers_start + 9],
            &[0u8, 0, 0, 1]
        );

        // The HEADERS payload must HPACK-decode back to the four pseudo-headers.
        let payload_start = headers_start + 9;
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut method = None;
        let mut scheme = None;
        let mut path = None;
        let mut authority = None;
        decoder
            .decode_with_cb(&bytes[payload_start..], |name, value| match name.as_ref() {
                b":method" => method = Some(value.to_vec()),
                b":scheme" => scheme = Some(value.to_vec()),
                b":path" => path = Some(value.to_vec()),
                b":authority" => authority = Some(value.to_vec()),
                _ => {}
            })
            .expect("the HPACK decoder decodes a freshly-encoded probe");
        assert_eq!(method.as_deref(), Some(b"GET" as &[u8]));
        assert_eq!(scheme.as_deref(), Some(b"http" as &[u8]));
        assert_eq!(path.as_deref(), Some(b"/health" as &[u8]));
        assert_eq!(authority.as_deref(), Some(b"127.0.0.1:8080" as &[u8]));
    }

    /// The h1 probe of a health check that sets no method.
    fn build_h1_probe_bytes(
        uri: &str,
        address: SocketAddr,
        headers: &[ProtectedHeader],
    ) -> Zeroizing<Vec<u8>> {
        build_h1_probe(h2c_config(0).method(), uri, address, headers)
    }

    /// The h2c probe of a health check that sets no method.
    fn build_h2c_probe_bytes(
        uri: &str,
        address: SocketAddr,
        headers: &[ProtectedHeader],
    ) -> Option<Zeroizing<Vec<u8>>> {
        let authority = address.to_string();
        build_h2_probe("http", h2c_config(0).method(), uri, &authority, headers)
    }

    fn header(name: &str, value: &str) -> ProtectedHeader {
        let key =
            sozu_command::secret::FingerprintKey::from_parts(Zeroizing::new([3; 32]), [4; 16]);
        let mut carrier = sozu_command::proto::command::HealthCheckHeaderValue {
            name: name.to_owned(),
            value: value.as_bytes().to_vec(),
        };
        let value = sozu_command::secret::SecretValue::take_from_ingress(&mut carrier)
            .expect("a valid test value");
        ProtectedHeader::new(&key, name.to_owned(), value)
    }

    /// The configuration metadata that names the headers of a probe.
    fn metadata(
        headers: &[ProtectedHeader],
    ) -> Vec<sozu_command::proto::command::HealthCheckHeader> {
        headers
            .iter()
            .map(|header| sozu_command::proto::command::HealthCheckHeader {
                name: header.name().to_owned(),
                fingerprint: header.fingerprint().to_string(),
            })
            .collect()
    }

    const PROBE_ADDRESS: &str = "127.0.0.1:8080";

    /// The HPACK block of a probe: its HEADERS payload.
    fn h2c_block(uri: &str, headers: &[ProtectedHeader]) -> Vec<u8> {
        let bytes = build_h2c_probe_bytes(uri, PROBE_ADDRESS.parse().unwrap(), headers)
            .expect("the probe is built");
        // preface + empty SETTINGS + HEADERS frame header.
        bytes[H2_PRI.len() + FRAME_HEADER_SIZE * 2..].to_vec()
    }

    /// Read one HPACK string literal (RFC 7541 §5.2) that is not Huffman coded
    /// and shorter than 127 bytes; return it and the rest of the block.
    fn raw_string(block: &[u8]) -> (&[u8], &[u8]) {
        assert_eq!(block[0] & 0x80, 0, "the string is not Huffman coded");
        let len = usize::from(block[0] & 0x7f);
        assert!(len < 127, "a one-byte length");
        (&block[1..=len], &block[len + 1..])
    }

    #[test]
    fn h1_probe_without_headers_is_byte_for_byte_the_legacy_request() {
        let address: SocketAddr = PROBE_ADDRESS.parse().unwrap();
        assert_eq!(
            build_h1_probe_bytes("/health?a=b", address, &[]).as_slice(),
            b"GET /health?a=b HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn h1_probe_keeps_custom_name_case_and_declared_order() {
        let address: SocketAddr = PROBE_ADDRESS.parse().unwrap();
        let bytes = build_h1_probe_bytes(
            "/health",
            address,
            &[
                header("X-Zeta", "last: value"),
                header("Authorization", "Bearer abc"),
                header("x-empty", ""),
            ],
        );
        assert_eq!(
            bytes.as_slice(),
            b"GET /health HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nConnection: close\r\nX-Zeta: last: value\r\nAuthorization: Bearer abc\r\nx-empty: \r\n\r\n"
        );
    }

    #[test]
    fn h2c_probe_without_headers_keeps_the_four_pseudo_headers_only() {
        let block = h2c_block("/health", &[]);
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut fields = Vec::new();
        decoder
            .decode_with_cb(&block, |name, value| {
                fields.push((name.to_vec(), value.to_vec()))
            })
            .expect("a headerless block decodes");
        let expected: Vec<(Vec<u8>, Vec<u8>)> = [
            (":method", "GET"),
            (":scheme", "http"),
            (":path", "/health"),
            (":authority", PROBE_ADDRESS),
        ]
        .iter()
        .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
        .collect();
        assert_eq!(fields, expected);
    }

    #[test]
    fn h2c_probe_sends_custom_fields_lowercase_ordered_and_never_indexed() {
        let headers = [
            header("Authorization", "Bearer Exact-Value"),
            header("X-Custom-Name", "MiXeD Case"),
            header("X-Empty", ""),
        ];
        let block = h2c_block("/health", &headers);
        let pseudo_len = h2c_block("/health", &[]).len();

        // Semantics: pseudo-headers first, then the fields in declared order,
        // names lowercased, values untouched.
        let mut decoder = crate::protocol::mux::hpack::Decoder::new();
        let mut fields = Vec::new();
        decoder
            .decode_with_cb(&block, |name, value| {
                fields.push((name.to_vec(), value.to_vec()))
            })
            .expect("the block decodes");
        let names: Vec<&[u8]> = fields.iter().map(|(name, _)| name.as_slice()).collect();
        assert_eq!(
            names,
            [
                b":method" as &[u8],
                b":scheme",
                b":path",
                b":authority",
                b"authorization",
                b"x-custom-name",
                b"x-empty"
            ]
        );
        assert_eq!(fields[4].1, b"Bearer Exact-Value");
        assert_eq!(fields[5].1, b"MiXeD Case");
        assert_eq!(fields[6].1, b"");

        // Representation: every custom field starts with the 0001 pattern of
        // RFC 7541 §6.2.3. `authorization` is a static-table name (index 23,
        // which overflows the 4-bit prefix to `0x1f 0x08`), the others are new
        // names (index 0, the name follows as a literal).
        let rest = &block[pseudo_len..];
        assert_eq!(&rest[..2], &[0x1f, 0x08], "static name, never indexed");
        let (value, rest) = raw_string(&rest[2..]);
        assert_eq!(value, b"Bearer Exact-Value");
        assert_eq!(rest[0], 0x10, "new name, never indexed");
        let (name, rest) = raw_string(&rest[1..]);
        assert_eq!(name, b"x-custom-name");
        let (value, rest) = raw_string(rest);
        assert_eq!(value, b"MiXeD Case");
        assert_eq!(rest[0], 0x10, "new name, never indexed");
        let (name, rest) = raw_string(&rest[1..]);
        assert_eq!(name, b"x-empty");
        let (value, rest) = raw_string(rest);
        assert_eq!(value, b"");
        assert!(rest.is_empty(), "no trailing bytes");
    }

    /// Encoded block length of a probe whose single custom field carries a
    /// `value_len`-byte value.
    fn block_len_with_value(value_len: usize) -> usize {
        h2c_block("/", &[header("x-pad", &"v".repeat(value_len))]).len()
    }

    #[test]
    fn h2c_probe_guard_accepts_one_full_frame_and_refuses_one_byte_more() {
        let limit = HEALTH_CHECK_MAX_HPACK_BLOCK;
        assert_eq!(limit, 16384, "RFC 9113 §6.5.2 default max frame size");
        // The block grows by one byte per value byte in this range.
        let probe = 2000;
        let value_len = probe + limit - block_len_with_value(probe);
        assert_eq!(block_len_with_value(value_len), limit);
        let address: SocketAddr = PROBE_ADDRESS.parse().unwrap();

        let at = build_h2c_probe_bytes("/", address, &[header("x-pad", &"v".repeat(value_len))])
            .expect("a block of exactly one frame is accepted");
        let frame_len = (usize::from(at[H2_PRI.len() + FRAME_HEADER_SIZE]) << 16)
            | (usize::from(at[H2_PRI.len() + FRAME_HEADER_SIZE + 1]) << 8)
            | usize::from(at[H2_PRI.len() + FRAME_HEADER_SIZE + 2]);
        assert_eq!(frame_len, limit);

        assert!(
            build_h2c_probe_bytes("/", address, &[header("x-pad", &"v".repeat(value_len + 1))])
                .is_none(),
            "one byte over the frame is refused, never truncated"
        );
    }

    /// A probe whose request does not fit one frame fails without sending anything, and
    /// leaves its token to the next probe: [`HealthChecker::poll`] checks that no token
    /// is kept without a probe.
    #[test]
    fn an_h2c_probe_too_large_for_one_frame_fails_and_keeps_no_token() {
        const CLUSTER: &str = "too-large-cluster";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let headers = vec![header("x-pad", &"v".repeat(HEALTH_CHECK_MAX_HPACK_BLOCK))];
        let config = HealthCheckConfig {
            headers: metadata(&headers),
            unhealthy_threshold: 1,
            ..h2c_config(0)
        };
        let held = ProtectedHeaderSet::issued_for(headers, &config);
        let mut backend_map = BackendMap::new();
        backend_map.add_backend(CLUSTER, Backend::new("b", address, None, None, None));
        backend_map.cluster_http2.insert(CLUSTER.into(), true);
        backend_map
            .health_check_configs
            .insert(CLUSTER.into(), config);
        backend_map
            .protected_health_check_headers
            .insert(CLUSTER.into(), held);
        let backends = Rc::new(RefCell::new(backend_map));
        let poll = mio::Poll::new().unwrap();
        let mut checker =
            HealthChecker::new(crate::clock::tls_time(), Arc::new(RootCertStore::empty()));

        checker.poll(&backends, &MioNetwork::of(&poll).unwrap(), Instant::now());

        assert_eq!(checker.in_flight_len(), 0, "nothing is sent");
        let backends = backends.borrow();
        let backend = backends.backends[CLUSTER].backends[0].borrow();
        assert!(!backend.health.is_healthy(), "the probe failed");
    }

    /// The last word before a probe: values that were given for a verified backend never
    /// leave in cleartext, though the configuration names them and was put in place
    /// without [`BackendMap::set_health_check_config`], which drops them.
    ///
    /// TO SEE THIS RED: ask `ProtectedHeaderSet::satisfies` in `initiate_checks`.
    #[test]
    fn values_given_for_a_tls_probe_never_leave_in_cleartext() {
        const CLUSTER: &str = "downgraded-cluster";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        for (given_for, probes) in [(HealthCheckMode::Http, 1), (HealthCheckMode::Https, 0)] {
            let headers = vec![header("Authorization", "Bearer Exact-Value")];
            let config = HealthCheckConfig {
                headers: metadata(&headers),
                ..h2c_config(0)
            };
            let issued = HealthCheckConfig {
                mode: given_for as i32,
                ..config.to_owned()
            };
            let held = ProtectedHeaderSet::issued_for(headers, &issued);
            let mut map = BackendMap::new();
            map.add_backend(CLUSTER, Backend::new("b", address, None, None, None));
            map.health_check_configs.insert(CLUSTER.into(), config);
            map.protected_health_check_headers
                .insert(CLUSTER.into(), held);
            let backends = Rc::new(RefCell::new(map));
            let poll = mio::Poll::new().unwrap();
            let mut checker =
                HealthChecker::new(crate::clock::tls_time(), Arc::new(RootCertStore::empty()));
            checker.poll(&backends, &MioNetwork::of(&poll).unwrap(), Instant::now());
            assert_eq!(checker.in_flight_len(), probes, "{given_for:?}");
            let backend = backends.borrow().backends[CLUSTER].backends[0].to_owned();
            assert!(backend.borrow().health.is_healthy(), "no verdict yet");
        }
    }

    #[test]
    fn h2c_probe_guard_never_refuses_a_headerless_legacy_configuration() {
        let address: SocketAddr = PROBE_ADDRESS.parse().unwrap();
        let long_uri = format!("/{}", "a".repeat(HEALTH_CHECK_MAX_HPACK_BLOCK + 100));
        assert!(
            build_h2c_probe_bytes(&long_uri, address, &[]).is_some(),
            "no header, no new rejection"
        );
    }

    #[test]
    fn validator_bound_is_conservative_against_the_encoded_block() {
        let headers = vec![
            header("Authorization", "Bearer Exact-Value"),
            header("X-Custom-Name", &"v".repeat(300)),
        ];
        let config = HealthCheckConfig {
            headers: metadata(&headers),
            ..h2c_config(0)
        };
        let actual = h2c_block(&config.uri, &headers).len();
        let lens: Vec<usize> = headers
            .iter()
            .map(|header| header.value().expose_secret_bytes().len())
            .collect();
        let bound = sozu_command::config::health_check_hpack_upper_bound(&config, &lens);
        assert!(bound >= actual, "bound {bound} < encoded {actual}");
    }

    #[test]
    fn h1_head_probe_only_changes_the_method() {
        let address: SocketAddr = PROBE_ADDRESS.parse().unwrap();
        let headers = [header("X-Probe", "1")];
        assert_eq!(
            build_h1_probe(HealthCheckMethod::Head, "/health?a=b", address, &headers).as_slice(),
            b"HEAD /health?a=b HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nConnection: close\r\nX-Probe: 1\r\n\r\n"
        );
    }

    /// The HPACK block of a HEAD probe sent to `address`.
    fn h2c_head_block(uri: &str, address: SocketAddr, headers: &[ProtectedHeader]) -> Vec<u8> {
        let authority = address.to_string();
        let bytes = build_h2_probe("http", HealthCheckMethod::Head, uri, &authority, headers)
            .expect("the probe is built");
        bytes[H2_PRI.len() + FRAME_HEADER_SIZE * 2..].to_vec()
    }

    #[test]
    fn h2c_head_probe_only_changes_the_method() {
        let headers = [header("X-Probe", "1")];
        let block = h2c_head_block("/health", PROBE_ADDRESS.parse().unwrap(), &headers);
        let mut fields = Vec::new();
        crate::protocol::mux::hpack::Decoder::new()
            .decode_with_cb(&block, |name, value| {
                let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).expect("text");
                fields.push((text(&name), text(&value)));
            })
            .expect("the block decodes");
        let expected = [
            (":method", "HEAD"),
            (":scheme", "http"),
            (":path", "/health"),
            (":authority", PROBE_ADDRESS),
            ("x-probe", "1"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        assert_eq!(fields, expected);
    }

    /// With the longest `:authority`, the bound of the validation leaves no
    /// room for the bytes of `HEAD` unless it counts them. The largest block it
    /// accepts is then one that the probe can send.
    #[test]
    fn validator_bound_is_conservative_for_head_at_the_frame_limit() {
        let address = SocketAddr::V6(std::net::SocketAddrV6::new(
            "1111:1111:1111:1111:1111:1111:1111:1111".parse().unwrap(),
            65535,
            0,
            u32::MAX,
        ));
        assert_eq!(
            address.to_string().len(),
            sozu_command::config::HEALTH_CHECK_MAX_AUTHORITY_LEN,
            "the longest authority there is"
        );
        let bound = |config: &HealthCheckConfig| {
            sozu_command::config::health_check_hpack_upper_bound(config, &[1])
        };
        let headers = [header("x-pad", "v")];
        let mut config = HealthCheckConfig {
            headers: metadata(&headers),
            method: Some(HealthCheckMethod::Head as i32),
            uri: format!("/{}", "a".repeat(200)),
            ..h2c_config(0)
        };
        let spare = HEALTH_CHECK_MAX_HPACK_BLOCK - bound(&config);
        // One byte of `spare` goes to the longer length of the URI.
        config.uri.push_str(&"a".repeat(spare - 1));
        assert_eq!(bound(&config), HEALTH_CHECK_MAX_HPACK_BLOCK);

        let encoded = h2c_head_block(&config.uri, address, &headers).len();
        assert!(
            encoded <= HEALTH_CHECK_MAX_HPACK_BLOCK,
            "accepted by the validation and encoded in {encoded} bytes"
        );
        assert!(
            HEALTH_CHECK_MAX_HPACK_BLOCK - encoded < 5,
            "the bound is tight here: it would be too low without the bytes of HEAD, {encoded}"
        );
    }

    /// The response to a HEAD may announce the length of the body a GET would
    /// have got (RFC 9110 §8.6). The verdict comes from the status: it waits
    /// neither for that body nor for the end of the connection.
    #[test]
    fn a_head_response_is_judged_without_the_body_it_announces() {
        let config = HealthCheckConfig {
            method: Some(HealthCheckMethod::Head as i32),
            ..h2c_config(0)
        };
        for (status, passes) in [(200, true), (204, true), (404, false), (500, false)] {
            let h1 = format!(
                "HTTP/1.1 {status} Whatever\r\nContent-Length: 1234\r\nConnection: keep-alive\r\n\r\n"
            );
            assert_eq!(
                parse_probe_response(h1.as_bytes(), &config, false),
                Some(passes),
                "HTTP/1.1 {status}"
            );
            let block = encode_response_headers(&[
                (b":status", status.to_string().as_bytes()),
                (b"content-length", b"1234"),
            ]);
            // END_STREAM (0x1): no DATA frame follows.
            let h2c = frame_with_header(0x01, FLAG_END_HEADERS | 0x01, 1, &block);
            assert_eq!(
                parse_probe_response(&h2c, &config, true),
                Some(passes),
                "h2c {status}"
            );
        }
    }

    #[test]
    fn in_flight_check_debug_hides_request_response_and_config_bytes() {
        const SENTINEL: &str = "SYNTHETIC-HC-WIRE-SENTINEL-9d1e";
        let numeric = format!("{:?}", SENTINEL.as_bytes());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stream = TcpStream::connect(address).unwrap();
        let long = |fill: &str| {
            let mut bytes = fill.repeat(4000).into_bytes();
            bytes.extend_from_slice(SENTINEL.as_bytes());
            bytes.extend_from_slice(fill.repeat(4000).as_bytes());
            bytes
        };
        let request_bytes = long("r");
        let response_buf = long("s");
        let (request_len, response_len) = (request_bytes.len(), response_buf.len());
        let check = InFlightCheck {
            stream,
            token: Token(7),
            cluster_id: "debug-cluster".into(),
            backend_id: "debug-backend".to_owned(),
            address,
            backend: Weak::new(),
            started_at: Instant::now(),
            timeout: Duration::from_secs(5),
            request_bytes: Some(Zeroizing::new(request_bytes)),
            write_offset: 3,
            response_buf,
            config: HealthCheckConfig {
                headers: metadata(&[header("Authorization", SENTINEL)]),
                ..h2c_config(0)
            },
            h2c: false,
            tcp_connect_only: false,
            tls: None,
        };

        for rendered in [format!("{check:?}"), format!("{check:#?}")] {
            assert!(rendered.len() < 1024, "unbounded: {} bytes", rendered.len());
            assert!(!rendered.contains(SENTINEL), "{rendered}");
            // `Vec<u8>` prints as a list of numbers: a string search alone
            // would not notice it.
            assert!(!rendered.contains(&numeric), "{rendered}");
            assert!(!rendered.contains("83, 89, 78, 84"), "{rendered}");
            assert!(
                rendered.contains(&format!("request_len: Some({request_len})"))
                    || rendered.contains(&format!("Some(\n        {request_len},")),
                "{rendered}"
            );
            assert!(rendered.contains(&response_len.to_string()), "{rendered}");
            assert!(rendered.contains("header_count"), "{rendered}");
            assert!(rendered.contains("debug-cluster"), "{rendered}");
        }
    }

    #[test]
    fn h2c_response_with_status_200_decodes_healthy() {
        let block = encode_response_headers(&[(b":status", b"200")]);
        let buf = frame_with_header(0x01, FLAG_END_HEADERS, 1, &block);
        let cfg = h2c_config(0);
        assert_eq!(try_parse_h2c_status(&buf, &cfg), Some(true));
    }

    #[test]
    fn h2c_response_with_status_500_fails_default_2xx_check() {
        let block = encode_response_headers(&[(b":status", b"500")]);
        let buf = frame_with_header(0x01, FLAG_END_HEADERS, 1, &block);
        let cfg = h2c_config(0);
        assert_eq!(try_parse_h2c_status(&buf, &cfg), Some(false));
    }

    #[test]
    fn h2c_response_with_status_503_matches_expected_503() {
        let block =
            encode_response_headers(&[(b":status", b"503"), (b"content-type", b"text/plain")]);
        let buf = frame_with_header(0x01, FLAG_END_HEADERS, 1, &block);
        let cfg = h2c_config(503);
        assert_eq!(try_parse_h2c_status(&buf, &cfg), Some(true));
    }

    #[test]
    fn h2c_response_with_continuation_decodes_status_200_healthy() {
        // Build one HPACK block, then split it across HEADERS (no
        // END_HEADERS) + CONTINUATION (END_HEADERS). The hand-rolled
        // walker that this commit replaces would have refused to assemble
        // the block and reported the probe as unhealthy.
        let block = encode_response_headers(&[
            (b":status", b"200"),
            (b"x-trace-id", b"abc-123"),
            (b"server", b"sozu-test"),
        ]);
        assert!(block.len() >= 4, "HPACK block needs to be splittable");
        let split = block.len() / 2;
        let (head, tail) = block.split_at(split);

        // HEADERS with no END_HEADERS (flags = 0) — block continues.
        let mut buf = frame_with_header(0x01, 0, 1, head);
        // CONTINUATION (frame type 0x09) carrying the rest, END_HEADERS set.
        buf.extend_from_slice(&frame_with_header(0x09, FLAG_END_HEADERS, 1, tail));

        let cfg = h2c_config(0);
        assert_eq!(try_parse_h2c_status(&buf, &cfg), Some(true));
    }

    #[test]
    fn h2c_response_with_padded_priority_headers_decodes_status_200() {
        // Build a HEADERS frame with both PADDED and PRIORITY flags so the
        // parser must strip 1 + 5 = 6 bytes before handing the block to
        // the HPACK decoder.
        let block = encode_response_headers(&[(b":status", b"200")]);
        let pad_len: u8 = 3;

        let mut payload = Vec::new();
        payload.push(pad_len); // PADDED: 1-byte pad length
        payload.extend_from_slice(&[0u8, 0, 0, 0, 16]); // PRIORITY: stream-dep + weight
        payload.extend_from_slice(&block);
        payload.extend_from_slice(&[0u8; 3]); // padding bytes

        let flags = FLAG_PADDED | FLAG_PRIORITY | FLAG_END_HEADERS;
        let buf = frame_with_header(0x01, flags, 1, &payload);
        let cfg = h2c_config(0);
        assert_eq!(try_parse_h2c_status(&buf, &cfg), Some(true));
    }

    #[test]
    fn h2c_response_after_unrelated_settings_frame_decodes_healthy() {
        // The probe parser must skip over the server's SETTINGS frame
        // and any other connection-scoped frames before locating the
        // HEADERS on stream 1.
        let mut buf = frame_with_header(0x04, 0, 0, &[]); // SETTINGS, empty
        buf.extend_from_slice(&frame_with_header(0x04, 0x01, 0, &[])); // SETTINGS-ACK
        let block = encode_response_headers(&[(b":status", b"200")]);
        buf.extend_from_slice(&frame_with_header(0x01, FLAG_END_HEADERS, 1, &block));

        let cfg = h2c_config(0);
        assert_eq!(try_parse_h2c_status(&buf, &cfg), Some(true));
    }

    #[test]
    fn h2c_goaway_returns_unhealthy() {
        // GOAWAY: 8-byte payload (last-stream-id + error code).
        let buf = frame_with_header(0x07, 0, 0, &[0u8; 8]);
        let cfg = h2c_config(0);
        assert_eq!(try_parse_h2c_status(&buf, &cfg), Some(false));
    }

    #[test]
    fn h2c_truncated_frame_returns_none() {
        // Frame header claims a 10-byte payload but only 5 are present.
        let mut buf: Vec<u8> = vec![
            0,                // length high
            0,                // length mid
            10,               // length low = 10
            0x01,             // HEADERS
            FLAG_END_HEADERS, // flags
        ];
        buf.extend_from_slice(&1u32.to_be_bytes()); // stream id = 1
        buf.extend_from_slice(&[0u8; 5]); // partial payload
        let cfg = h2c_config(0);
        assert_eq!(try_parse_h2c_status(&buf, &cfg), None);
    }

    #[test]
    fn h2c_partial_frame_header_returns_none() {
        // Fewer than 9 bytes: the frame header has not even fully arrived
        // yet. The probe loop should report `None` so the caller keeps
        // reading rather than recording the backend as unhealthy.
        let cfg = h2c_config(0);
        for partial_len in 0usize..FRAME_HEADER_SIZE {
            let buf = vec![0u8; partial_len];
            assert_eq!(
                try_parse_h2c_status(&buf, &cfg),
                None,
                "partial buffer of {partial_len} byte(s) should be 'keep reading'"
            );
        }
    }

    #[test]
    fn h2c_continuation_without_preceding_headers_returns_unhealthy() {
        // CONTINUATION without a HEADERS predecessor is a protocol
        // error per RFC 9113 §6.10.
        let block = encode_response_headers(&[(b":status", b"200")]);
        let buf = frame_with_header(0x09, FLAG_END_HEADERS, 1, &block);
        let cfg = h2c_config(0);
        assert_eq!(try_parse_h2c_status(&buf, &cfg), Some(false));
    }
}
