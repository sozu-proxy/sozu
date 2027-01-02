//! event loop management
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    io::Error as IoError,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::fd::RawFd,
    rc::Rc,
    str::FromStr,
    sync::LazyLock,
    time::{Duration, Instant},
};

use slab::Slab;
use sozu_command::{
    ObjectKind,
    channel::{Channel, ChannelError, ChannelStream},
    config::MetricDetailLevel,
    listener_key::ListenerKey,
    logging,
    proto::command::{
        ActivateListener, AddBackend, Capabilities, CertificatesWithFingerprints, ClosedSessions,
        Cluster, ClusterHashes, ClusterInformations, DeactivateListener, Event, EventKind,
        HttpListenerConfig, HttpsListenerConfig, InitialState, ListenerHandoff, ListenerType,
        LoadBalancingAlgorithms, LoadMetric, MetricDetail, MetricsConfiguration,
        ProtectedHealthCheckPhase, RemoveBackend, Request, ResponseContent, ResponseStatus,
        ServerConfig, TcpListenerConfig as CommandTcpListener,
        UdpListenerConfig as CommandUdpListener, UpdateHttpListenerConfig,
        UpdateHttpsListenerConfig, UpdateTcpListenerConfig, UpdateUdpListenerConfig, WorkerRequest,
        WorkerResponse, request::RequestType, response_content::ContentType,
    },
    ready::Ready,
    scm_socket::{Listeners, ScmSocketError},
    state::{ConfigState, StateError, Undo},
};

pub use crate::admission::{
    BUFFERS_PER_SESSION, ListenToken, SessionManager, SessionToken, subnet_key,
};
use crate::metrics::names;
use crate::{
    AcceptError, DrainedSession, Protocol, ProxyConfiguration, ProxySession, SessionIsToBeClosed,
    SessionTarget, SoftStopDrain, Token,
    admission::{
        Admission, BUFFERS_PER_REQUEST, Connection, Evictions, IdleGrace, Step, WorkerFacts,
    },
    backends::{Backend, BackendMap, BackendStatus, PassiveDetection},
    clock,
    features::FEATURES,
    health_check::HealthChecker,
    http, https,
    load_balancing::ShuffleSharding,
    metrics::METRICS,
    pool::Pool,
    protected_health_check::ProtectedWorker,
    protocol::mux::idle_backends::IdleBackends,
    runtime::{Handoff, Runtime, WorkerNetwork},
    system_roots, tcp,
    timer::Timer,
    transport::{Named, Network},
    turn::{self, AfterRun, AfterTurn, SessionQueue, SharedSession},
    udp::{self, UdpProbeNetwork},
};

#[cfg(test)]
pub use crate::kernel::server::{Mio, ProxyChannel, Server};

/// Number of bounded buckets for the per-source connect-rate counter.
///
/// `incr!` requires a `&'static str`, so per-IP labelling would either need
/// runtime `Box::leak` per unique source (unbounded under SYN flood — direct
/// OWASP A05 / NIST SP 800-92 cardinality-blow-up risk) or a fixed bucket
/// table. We pick the bucket table: 256 static labels precomputed at startup,
/// each masked subnet hashes into one of them.
///
/// Bucket-noise vs per-IP fidelity is a deliberate trade. Operators wanting
/// per-IP attribution should pair these counters with structured access logs
/// or a downstream rate-limiter; the metric here is for "is some /24 spamming
/// us right now?", not "which IP exactly". 256 buckets keep the memory + UDP
/// statsd cost flat regardless of attacker effort.
pub const PER_SOURCE_BUCKETS: usize = 256;

/// Pre-leaked `&'static str` table for per-source bucket counters.
/// `incr!` requires `&'static str`; we leak once at first access (LazyLock)
/// for `PER_SOURCE_BUCKETS` keys, totalling ~10 KB heap. The leak is bounded
/// by `PER_SOURCE_BUCKETS` and never grows with traffic.
static PER_SOURCE_BUCKET_KEYS: LazyLock<[&'static str; PER_SOURCE_BUCKETS]> = LazyLock::new(|| {
    let mut keys: [&'static str; PER_SOURCE_BUCKETS] = [""; PER_SOURCE_BUCKETS];
    for (i, slot) in keys.iter_mut().enumerate() {
        // e.g. "client.connect.per_source.bucket_042"
        let owned = format!("client.connect.per_source.bucket_{i:03}");
        *slot = Box::leak(owned.into_boxed_str());
    }
    keys
});

/// Mask an IP address to its bounded prefix (/24 for IPv4, /48 for IPv6) and
/// hash it into one of `PER_SOURCE_BUCKETS` slots. The hash is `DefaultHasher`,
/// which is deterministic within a process but salted across runs — fine for
/// telemetry, not suitable for cross-host correlation.
fn per_source_bucket(peer: &SocketAddr) -> &'static str {
    let mut hasher = DefaultHasher::new();
    match peer.ip() {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            // /24 mask: keep first three octets, zero the host portion.
            let masked = Ipv4Addr::new(octets[0], octets[1], octets[2], 0);
            masked.hash(&mut hasher);
        }
        IpAddr::V6(v6) => {
            let octets = v6.octets();
            // /48 mask: keep first 6 bytes, zero the rest.
            let mut masked_octets = [0u8; 16];
            masked_octets[..6].copy_from_slice(&octets[..6]);
            Ipv6Addr::from(masked_octets).hash(&mut hasher);
        }
    }
    let idx = (hasher.finish() as usize) % PER_SOURCE_BUCKETS;
    PER_SOURCE_BUCKET_KEYS[idx]
}

/// Period between two `accept_queue.saturated_seconds` ticks. The counter is
/// incremented once per period while [`SessionManager::can_accept`] is `false`,
/// distinguishing "queue spent N seconds at max" from "queue briefly hit max"
/// — the binary `accept_queue.backpressure` gauge collapses that duration.
const ACCEPT_SATURATION_TICK: Duration = Duration::from_secs(1);

/// How long a soft stop waits for the first request of the clients whose connection is
/// opening (`Worker::first_request_by`), both since the order and since it last heard of
/// them. This request comes one round trip behind the connection with TLS 1.3 and two
/// with TLS 1.2, so the slowest of them have one second for each.
const FIRST_REQUEST_GRACE: Duration = Duration::from_secs(2);

/// How long a soft stop waits for the first bytes of a client, since its session began.
/// They leave right behind its connection: one that is silent for longer, as the spare
/// connection of a browser is, asks for nothing.
const FIRST_BYTES_GRACE: Duration = Duration::from_millis(50);

/// The channel of a worker to the main process, over the socket `S`.
pub type WorkerChannel<S> = Channel<WorkerResponse, WorkerRequest, S>;

/// A connection on the network of the runtime `R`.
type StreamOf<R> = <<R as Runtime>::Network as Network>::Stream;

/// A listening socket on the network of the runtime `R`.
type ListenerOf<R> = <<R as Runtime>::Network as Network>::Listener;

thread_local! {
  pub static QUEUE: RefCell<VecDeque<WorkerResponse>> = const { RefCell::new(VecDeque::new()) };
}

thread_local! {
  pub static TIMER: RefCell<Timer<Token>> = RefCell::new(Timer::default());
}

pub fn push_queue(message: WorkerResponse) {
    QUEUE.with(|queue| {
        (*queue.borrow_mut()).push_back(message);
    });
}

pub fn push_event(event: Event) {
    QUEUE.with(|queue| {
        (*queue.borrow_mut()).push_back(WorkerResponse {
            id: "EVENT".to_string(),
            message: String::new(),
            status: ResponseStatus::Processing.into(),
            content: Some(ContentType::Event(event).into()),
        });
    });
}

/// Whether `request` removes a frontend, of any protocol.
fn is_frontend_removal(request: &Request) -> bool {
    matches!(
        request.request_type,
        Some(
            RequestType::RemoveHttpFrontend(_)
                | RequestType::RemoveHttpFrontendWithHeaderPredicates(_)
                | RequestType::RemoveHttpsFrontend(_)
                | RequestType::RemoveHttpsFrontendWithHeaderPredicates(_)
                | RequestType::RemoveTcpFrontend(_)
                | RequestType::RemoveUdpFrontend(_)
        )
    )
}

/// Whether an addition that the state refused with `error` must not reach the
/// proxies. They would take it, answer ok, and hold something that the state
/// does not: a second listener on the key of the first, of which an order then
/// finds either one; a second rule for one route, or a listener that routes to
/// another cluster, that the removal the state knows of leaves behind. A TCP or
/// UDP frontend that is there already goes through: the proxies are left as
/// they are, and ok is the right answer. For one of another cluster, TCP has
/// its own refusal (`TcpListener::validate_new_tcp_front`,
/// `crates/proto/src/tcp.rs`).
fn is_refused_addition(request: &Request, error: &StateError) -> bool {
    // Several orders add an HTTP or HTTPS frontend, by what it carries
    // (`RequestType::add_http_frontend`). The error names the frontend for all of them.
    if let StateError::Exists {
        kind: ObjectKind::HttpFrontend | ObjectKind::HttpsFrontend,
        ..
    } = error
    {
        return true;
    }
    match request.request_type {
        Some(
            RequestType::AddHttpListener(_)
            | RequestType::AddHttpsListener(_)
            | RequestType::AddHttpsListenerWithClientAuth(_)
            | RequestType::AddTcpListener(_)
            | RequestType::AddUdpListener(_),
        ) => true,
        Some(RequestType::AddUdpFrontend(_)) => {
            matches!(error, StateError::UdpFrontendAddressTaken { .. })
        }
        _ => false,
    }
}

/// Build the `WorkerMetricDetailStatus` content payload returned in
/// every successful `SetMetricDetail` worker response. The master
/// collects these across the fan-out and assembles them into
/// `MetricDetailStatus.workers[<worker_id>]` so the TUI sees each
/// worker's actual aggregator state instead of the master's view.
fn worker_metric_detail_status_content(
    configured: MetricDetailLevel,
    effective: MetricDetailLevel,
    previous_effective: MetricDetailLevel,
    active_lease_count: u32,
) -> ResponseContent {
    use sozu_command::proto::command::WorkerMetricDetailStatus;
    ContentType::WorkerMetricDetailStatus(WorkerMetricDetailStatus {
        configured: MetricDetail::from(configured) as i32,
        effective: MetricDetail::from(effective) as i32,
        previous_effective: MetricDetail::from(previous_effective) as i32,
        active_lease_count,
    })
    .into()
}

/// Build a `METRIC_DETAIL_CHANGED` event carrying the worker-local
/// transition payload (previous/effective levels + transition kind).
/// `client_id` is `Some(_)` for explicit apply/clear, `None` for the
/// polled janitor's bulk expiry. The master folds this Event into the
/// audit log alongside operator-initiated transitions emitted at the
/// dispatch site in `crates/bin/src/command/requests.rs::worker_request`.
fn push_metric_detail_transition(
    previous: MetricDetailLevel,
    effective: MetricDetailLevel,
    transition_kind: &'static str,
    client_id: Option<String>,
) {
    use sozu_command::proto::command::MetricDetailTransition;
    // No-op when nothing actually changed. Defence-in-depth — every
    // caller already gates on `previous != effective`, but
    // double-checking here means future call sites can't accidentally
    // emit a "ghost" transition.
    if previous == effective {
        return;
    }
    push_event(Event {
        kind: EventKind::MetricDetailChanged as i32,
        cluster_id: None,
        backend_id: None,
        address: None,
        metric_detail: Some(MetricDetailTransition {
            previous_effective: MetricDetail::from(previous) as i32,
            effective: MetricDetail::from(effective) as i32,
            transition_kind: transition_kind.to_owned(),
            client_id,
        }),
        worker_id: None,
    });
}

/// Polled lease-expiry janitor: `SetMetricDetail` leases self-expire after
/// their TTL so a crashed `sozu top` cannot permanently elevate metrics
/// cardinality. Called once per event-loop iteration from [`Worker::turn`],
/// which wakes at least once per `poll_timeout` (1 s) even with no traffic
/// and no command, and from [`Worker::notify`]. `lease_tick_due` gates the
/// HashMap walk to once per `LEASE_TICK_INTERVAL` (5 s), so an abandoned
/// lease is retired within TTL + 5 s + one poll timeout (#1831).
fn tick_metric_detail_leases(now: Instant) {
    // Capture (previous, effective) before releasing the borrow so we can
    // emit an Event afterwards. Holding `METRICS.borrow_mut` across
    // `push_event` would re-enter the same thread-local from inside
    // `QUEUE.with` (safe but conceptually noisy); the two-step split keeps
    // the borrow scopes minimal. Single-threaded worker, so `borrow_mut` is
    // safe here.
    let lease_tick_transition = METRICS.with(|metrics| {
        let mut m = metrics.borrow_mut();
        if !m.lease_tick_due(now) {
            return None;
        }
        let previous = m.lease_tick(now)?;
        let effective = m.detail_effective();
        Some((previous, effective))
    });
    if let Some((previous, effective)) = lease_tick_transition {
        // The janitor retired one or more leases AND the effective level
        // moved. Surface the worker-local transition as an Event so the
        // master folds it into the audit log. `client_id` is `None` because
        // the janitor may have retired multiple leases at once.
        push_metric_detail_transition(previous, effective, "lease_tick_expired", None);
    }
}

#[derive(thiserror::Error, Debug)]
pub enum ServerError {
    #[error("could not create event loop with MIO poll: {0}")]
    CreatePoll(IoError),
    #[error("could not clone the MIO registry: {0}")]
    CloneRegistry(IoError),
    #[error("could not register the channel: {0}")]
    RegisterChannel(IoError),
    #[error("{msg}:{scm_err}")]
    ScmSocket {
        msg: String,
        scm_err: ScmSocketError,
    },
    #[error("could not apply initial request {request_id}: {message}")]
    InitialStateReplay { request_id: String, message: String },
    #[error("could not read the initial message of the main process: {0}")]
    ReadInitialMessage(ChannelError),
    #[error("could not answer the initial message of the main process: {0}")]
    WriteInitialAnswer(ChannelError),
}

/// How long a worker that gives up waits for the first order of the main process, which
/// comes right after the launch. It comes later only when the main process is still handing
/// listening sockets over: past this wait, the worker leaves without a word.
const REFUSAL_WAIT: Duration = Duration::from_secs(1);

/// Answer the first order of the main process, on `channel`, with the reason for which
/// this worker does not start. The worker exits next. The main process would only see
/// its channel close: it logs the reason, and gives it to `sozu status`.
pub fn refuse_to_start<S: ChannelStream>(
    channel: &mut WorkerChannel<S>,
    reason: &dyn std::error::Error,
) -> Result<(), ChannelError> {
    channel.blocking()?;
    let order = channel.read_message_blocking_timeout(Some(REFUSAL_WAIT))?;
    channel.write_message(&WorkerResponse::error(order.id, reason))
}

/// Where the blocking handshake before `Server::run` stands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BootstrapStage {
    /// Nothing received: a direct `Status` or the capability query.
    Start,
    /// The capability is confirmed: a `Prepare`, or the closing `Status`.
    Ready,
    /// A version is staged: its `Commit` or `Abort`.
    Prepared { cluster: String, version: u64 },
    /// A version is applied: its `Release` or `Abort`.
    Committed { cluster: String, version: u64 },
}

/// What a worker answers to the one request the handshake expects next, and
/// the stage an exact answer leads to.
struct BootstrapStep {
    phase: ProtectedHealthCheckPhase,
    cluster: String,
    version: u64,
    next: BootstrapStage,
}

impl BootstrapStage {
    /// The step `request` is, when this stage accepts it. `Status` is not a
    /// step: `Worker::await_initial_status` ends the handshake with it.
    fn step(&self, request: &RequestType) -> Option<BootstrapStep> {
        use ProtectedHealthCheckPhase as Phase;
        match request {
            RequestType::QueryProtectedHealthCheckSupport(_) if *self == Self::Start => {
                Some(BootstrapStep {
                    phase: Phase::ProtectedHealthCheckCapability,
                    cluster: String::new(),
                    version: 0,
                    next: Self::Ready,
                })
            }
            RequestType::ProtectedHealthCheckOrder(order) => {
                let phase = Phase::try_from(order.phase).ok()?;
                let (cluster, version) = (order.cluster_id.to_owned(), order.version);
                let outstanding = match self {
                    Self::Prepared {
                        cluster: held,
                        version: staged,
                    }
                    | Self::Committed {
                        cluster: held,
                        version: staged,
                    } => *held == cluster && *staged == version,
                    _ => false,
                };
                let next = match (self, phase) {
                    (Self::Ready, Phase::ProtectedHealthCheckPrepare) => Self::Prepared {
                        cluster: cluster.to_owned(),
                        version,
                    },
                    (Self::Prepared { .. }, Phase::ProtectedHealthCheckCommit) if outstanding => {
                        Self::Committed {
                            cluster: cluster.to_owned(),
                            version,
                        }
                    }
                    (Self::Committed { .. }, Phase::ProtectedHealthCheckRelease) if outstanding => {
                        Self::Ready
                    }
                    (
                        Self::Prepared { .. } | Self::Committed { .. },
                        Phase::ProtectedHealthCheckAbort,
                    ) if outstanding => Self::Ready,
                    _ => return None,
                };
                Some(BootstrapStep {
                    phase,
                    cluster,
                    version,
                    next,
                })
            }
            _ => None,
        }
    }

    /// Whether the headerless `Status` may end the handshake: nothing is
    /// prepared, committed or left to release.
    fn accepts_status(&self) -> bool {
        matches!(self, Self::Start | Self::Ready)
    }
}

impl BootstrapStep {
    /// Whether `response` is the positive typed reply to this very step.
    fn is_answered_by(&self, response: &WorkerResponse) -> bool {
        response.status == ResponseStatus::Ok as i32
            && matches!(
                response
                    .content
                    .as_ref()
                    .and_then(|content| content.content_type.as_ref()),
                Some(ContentType::ProtectedHealthCheckReply(reply))
                    if reply.phase == self.phase as i32
                        && reply.cluster_id == self.cluster
                        && reply.version == self.version
            )
    }
}

/// `Worker` handles what an event loop is for, whatever waits for the events: the
/// listeners, the sessions and communication with the configuration channel.
///
/// A listener wraps a listen socket, the associated proxying protocols
/// (HTTP, HTTPS and TCP) and the routing configuration for clusters.
/// Listeners handle creating sessions from accepted sockets.
///
/// A session manages a "front" socket for a connected client, and all
/// of the associated data (back socket, protocol state machine, buffers,
/// metrics...).
///
/// `Worker` gets configuration updates from the channel (domIN/path routes,
/// backend server address...).
///
/// Listeners and sessions are all stored in a slab structure to index them
/// by a [Token], they all have to implement the [ProxySession] trait.
///
/// What a [`Runtime`] has to do around it is at the head of `crates/proto/src/runtime.rs`.
pub struct Worker<R: Runtime> {
    /// The connections that wait for a session, the listeners that wait for the
    /// accept gate, and what becomes of both.
    admission: Admission<StreamOf<R>>,
    backends: Rc<RefCell<BackendMap>>,
    base_sessions_count: usize,
    channel: WorkerChannel<R::Channel>,
    config_state: ConfigState,
    /// Whether the runtime was given the default certificates to generate
    /// (`Worker::prepare_default_certificates`).
    default_certificates_prepared: bool,
    health_checker: HealthChecker<R::Network>,
    http: Rc<RefCell<http::HttpProxy<R::Network>>>,
    https: Rc<RefCell<https::HttpsProxy<R::Network>>>,
    /// The backend connections that no session holds.
    idle_backends: Rc<RefCell<IdleBackends<Named<R::Network>>>>,
    last_sessions_len: usize,
    last_shutting_down_message: Option<Instant>,
    last_zombie_check: Instant,
    loop_start: Instant,
    /// Wall-clock anchor for the `process.uptime_seconds` gauge. Captured once
    /// in [`Worker::new`]; never reset on hot upgrades (the new worker that
    /// inherits FDs is a fresh process and starts its own counter).
    started_at: Instant,
    /// Last time the 1Hz `accept_queue.saturated_seconds` ticker fired. The
    /// counter is incremented once per [`ACCEPT_SATURATION_TICK`] while
    /// `SessionManager::can_accept` is `false`, so dashboards can plot the
    /// time spent saturated rather than just whether saturation occurred.
    last_saturation_tick: Instant,
    /// Shared reference to the buffer pool the protocol stacks check buffers
    /// in and out of. Held here so the run loop can sample
    /// `buffer.in_use` / `buffer.capacity` / `buffer.usage_percent` once per
    /// iteration without requiring each protocol module to expose its own
    /// snapshot.
    pool: Rc<RefCell<Pool>>,
    network: R::Network,
    /// Protected health-check headers staged, applied or kept for an abort.
    protected_health_check: ProtectedWorker,
    poll_timeout: Option<Duration>, // TODO: make this configurable? this defaults to 1000 milliseconds for now
    /// Immutable listener snapshot and the next SCM frame expected by a
    /// correlated, multi-frame hot-upgrade handoff. The snapshot borrows no
    /// descriptors: until commit, every original listener stays registered
    /// in its proxy and continues serving.
    listener_handoff: Option<ListenerHandoffTransfer>,
    /// A committed source or bootstrapping replacement retains its sockets
    /// and poll registrations, but does not read listener ingress.
    paused_listener_transfer: Option<String>,
    rearm_udp_ingress: bool,
    scm_listeners: Option<Listeners>,
    scm: R::Handoff,
    sessions: Rc<RefCell<SessionManager>>,
    should_poll_at: Option<Instant>,
    /// Up to when it has heard its peers, which it judges their deadlines by.
    heard: turn::Heard,
    shutting_down: Option<String>,
    /// When the worker received its `SoftStop`. Every drain deadline counts
    /// from it (`SoftStopDrain::for_pipe`, `crates/proto/src/lib.rs`), whichever pass
    /// first sees the session.
    soft_stop_at: Option<Instant>,
    /// Whether the time of a client is over by the clock, and the worker has yet to hear
    /// what it sent by then (`Worker::first_request_by`). The next wait only asks for that.
    hears_before_it_leaves: bool,
    /// Whether `Worker::shut_down_sessions` logged the start of the TCP and
    /// WebSocket drain, which it does once, on the first pass that finds a
    /// session draining.
    drain_announced: bool,
    /// Sessions a `CloseSessions` request ordered to close that are still
    /// finishing their in-flight HTTP work. `Worker::drive_closing_sessions` asks
    /// them again.
    closing_sessions: SessionQueue,
    /// Sessions whose last `ready` pass yielded at its iteration budget while
    /// forwarding bytes (`ProxySession::yielded`).
    /// `Worker::resume_yielded_sessions` runs them again after the next poll.
    yielded_sessions: SessionQueue,
    /// Sessions that got an event when the pool had fewer buffers left than
    /// serving their client may take, keyed by frontend token.
    /// `Worker::run_starved_sessions` runs them once every event of the same poll
    /// has been delivered.
    starved_sessions: SessionQueue,
    tcp: Rc<RefCell<tcp::TcpProxy<R::Network>>>,
    udp: Rc<RefCell<udp::UdpProxy<R::Network>>>,
    zombie_check_interval: Duration,
}

struct ListenerHandoffTransfer {
    transfer_id: String,
    reversible: bool,
    /// Canonically ordered `(ListenerKey, RawFd)` tables. Including the raw
    /// descriptor detects a same-key socket replacement; invalidating the
    /// transfer on every listener order closes the descriptor-reuse ABA gap.
    snapshot: Listeners,
    batches: Vec<Listeners>,
    next_batch: usize,
    sentinel_sent: bool,
}

impl<R: Runtime> Worker<R> {
    /// A worker that has what `config` and `initial_state` say. `channel` leads to the
    /// main process, and `scm` gives it the listening sockets of the worker it replaces.
    pub fn try_new_from_config(
        network: R::Network,
        channel: WorkerChannel<R::Channel>,
        scm: R::Handoff,
        config: ServerConfig,
        initial_state: InitialState,
        expects_initial_status: bool,
    ) -> Result<Self, ServerError> {
        // Commit the operator-configured Basic-auth credential cap (or
        // keep the built-in default) once per worker process. The
        // `OnceLock` rejects any later attempt to change the value, so
        // calling here — before any L7 listener has accepted a request
        // — guarantees the cap is in force the first time `mux::auth`
        // runs.
        if let Some(cap) = config.basic_auth_max_credential_bytes {
            crate::protocol::mux::auth::set_max_decoded_credential_bytes(cap as usize);
        }
        let pool = Rc::new(RefCell::new(Pool::with_capacity(
            config.min_buffers as usize,
            config.max_buffers as usize,
            config.buffer_size as usize,
        )));
        let backends = Rc::new(RefCell::new(BackendMap::new()));

        // Note: slab_capacity uses 4x multiplier (up from 2x) to account for H2
        // multiplexing where each session can have multiple backend connections.
        // Newer `optional` proto fields fall through to the
        // command-lib defaults when an older worker manager omits them.
        let sessions: Rc<RefCell<SessionManager>> = SessionManager::new(
            Slab::with_capacity(config.slab_capacity() as usize),
            config.max_connections as usize,
            config
                .max_connections_per_ip
                .unwrap_or(sozu_command::config::DEFAULT_MAX_CONNECTIONS_PER_IP),
            config
                .retry_after
                .unwrap_or(sozu_command::config::DEFAULT_RETRY_AFTER),
            config
                .max_connections_per_subnet
                .unwrap_or(sozu_command::config::DEFAULT_MAX_CONNECTIONS_PER_SUBNET),
            config
                .subnet_ipv4_prefix
                .unwrap_or(sozu_command::config::DEFAULT_SUBNET_IPV4_PREFIX),
            config
                .subnet_ipv6_prefix
                .unwrap_or(sozu_command::config::DEFAULT_SUBNET_IPV6_PREFIX),
        );
        // Newer field, so an older main may omit it. The main validates it at
        // config load; a value that still breaks the bounds keeps the default
        // rather than disabling retries or overflowing the attempt counters.
        sessions.borrow_mut().max_connection_attempts = match config.max_connection_attempts {
            Some(attempts)
                if sozu_command::config::validate_max_connection_attempts(attempts).is_ok() =>
            {
                attempts
            }
            Some(attempts) => {
                error!(
                    "max_connection_attempts = {} is out of 1..=255, keeping {}",
                    attempts,
                    sozu_command::config::DEFAULT_MAX_CONNECTION_ATTEMPTS
                );
                sozu_command::config::DEFAULT_MAX_CONNECTION_ATTEMPTS
            }
            None => sozu_command::config::DEFAULT_MAX_CONNECTION_ATTEMPTS,
        };
        {
            let mut s = sessions.borrow_mut();
            let entry = s.slab.vacant_entry();
            trace!("taking token {:?} for channel", SessionToken(entry.key()));
            entry.insert(Rc::new(RefCell::new(ListenSession {
                protocol: Protocol::Channel,
            })));
        }
        {
            let mut s = sessions.borrow_mut();
            let entry = s.slab.vacant_entry();
            trace!("taking token {:?} for metrics", SessionToken(entry.key()));
            entry.insert(Rc::new(RefCell::new(ListenSession {
                protocol: Protocol::Timer,
            })));
        }
        {
            let mut s = sessions.borrow_mut();
            let entry = s.slab.vacant_entry();
            trace!("taking token {:?} for metrics", SessionToken(entry.key()));
            entry.insert(Rc::new(RefCell::new(ListenSession {
                protocol: Protocol::Metrics,
            })));
        }

        Worker::new(
            network,
            channel,
            scm,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            config,
            Some(initial_state),
            expects_initial_status,
        )
    }

    /// A worker over these parts. `http`, `https` and `tcp` are its proxies, made here when
    /// they are not given.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mut network: R::Network,
        channel: WorkerChannel<R::Channel>,
        scm: R::Handoff,
        sessions: Rc<RefCell<SessionManager>>,
        pool: Rc<RefCell<Pool>>,
        backends: Rc<RefCell<BackendMap>>,
        http: Option<http::HttpProxy<R::Network>>,
        https: Option<https::HttpsProxy<R::Network>>,
        tcp: Option<tcp::TcpProxy<R::Network>>,
        server_config: ServerConfig,
        initial_state: Option<InitialState>,
        expects_initial_status: bool,
    ) -> Result<Self, ServerError> {
        FEATURES.with(|_features| {
            // initializing feature flags
        });

        let base_sessions_count = sessions.borrow().slab.len();
        let idle_backends = IdleBackends::new(sessions.clone(), Rc::downgrade(&pool), clock::now());
        let idle_backends = Rc::new(RefCell::new(idle_backends));
        // Every proxy below gets a clone of this network. The pool does not outlive the
        // worker for it: the sessions that it knows hold those proxies.
        let pool_of_the_worker = Rc::downgrade(&idle_backends);
        network.make_room_with(Rc::new(move || {
            (pool_of_the_worker.upgrade()).is_some_and(|pool| IdleBackends::make_room(&pool))
        }));

        let http = Rc::new(RefCell::new(match http {
            Some(http) => http,
            None => http::HttpProxy::new(
                clone_network(&network)?,
                sessions.clone(),
                pool.clone(),
                backends.clone(),
            ),
        }));

        let https = Rc::new(RefCell::new(match https {
            Some(https) => https,
            None => https::HttpsProxy::new(
                clone_network(&network)?,
                sessions.clone(),
                pool.clone(),
                backends.clone(),
            ),
        }));

        // Also those that were made elsewhere.
        http.borrow_mut().share_backends(Rc::clone(&idle_backends));
        https.borrow_mut().share_backends(Rc::clone(&idle_backends));

        let tcp = Rc::new(RefCell::new(match tcp {
            Some(tcp) => tcp,
            None => tcp::TcpProxy::new(
                clone_network(&network)?,
                sessions.clone(),
                pool.clone(),
                backends.clone(),
            ),
        }));

        // UDP proxy is constructed internally (no constructor parameter) so the
        // public `Server::new` / `try_new_from_config` signatures stay
        // unchanged — crates/bin/ is not forced to change for construction.
        let udp = Rc::new(RefCell::new(udp::UdpProxy::new(
            clone_network(&network)?,
            sessions.clone(),
            pool.clone(),
            backends.clone(),
            server_config.max_connections as usize,
            server_config.buffer_size as usize,
        )));

        let mut worker: Self = Worker {
            admission: Admission::new(
                Duration::from_secs(u64::from(server_config.accept_queue_timeout)),
                server_config.evict_on_queue_full.unwrap_or(false),
            ),
            backends,
            base_sessions_count,
            channel,
            config_state: ConfigState::new(),
            default_certificates_prepared: false,
            health_checker: HealthChecker::new(clock::tls_time(), system_roots::shared()),
            http,
            https,
            idle_backends,
            last_sessions_len: 0, // to be reset by `Worker::start`
            last_shutting_down_message: None,
            last_zombie_check: clock::now(), // to be reset by `Worker::start`
            loop_start: clock::now(),        // to be reset by `Worker::start`
            started_at: clock::now(),        // captured once, never reset
            last_saturation_tick: clock::now(), // 1Hz saturation ticker anchor
            pool,
            network,
            poll_timeout: Some(Duration::from_millis(1000)), // TODO: make it configurable?
            listener_handoff: None,
            paused_listener_transfer: server_config.paused_listener_transfer.to_owned(),
            rearm_udp_ingress: false,
            scm_listeners: None,
            scm,
            sessions,
            should_poll_at: None,
            heard: turn::Heard::default(),
            shutting_down: None,
            soft_stop_at: None,
            hears_before_it_leaves: false,
            drain_announced: false,
            closing_sessions: SessionQueue::default(),
            yielded_sessions: SessionQueue::default(),
            starved_sessions: SessionQueue::default(),
            protected_health_check: ProtectedWorker::default(),
            tcp,
            udp,
            zombie_check_interval: Duration::from_secs(u64::from(
                server_config.zombie_check_interval,
            )),
        };

        if worker.https.borrow().has_listener() {
            worker.prepare_default_certificates();
        }

        let listener_scm_batches = server_config.listener_scm_batches();
        let applied = worker.apply_initial_state(initial_state, listener_scm_batches);
        if let Err(error) = applied {
            if expects_initial_status
                && let Err(untold) = refuse_to_start(&mut worker.channel, &error)
            {
                error!("the main process is not told that {}: {}", error, untold);
            }
            return Err(error);
        }

        if expects_initial_status {
            // the main process sends a Status message, so we can notify it
            // when the initial state is loaded; a protected health check
            // bootstrap may come first, see `Worker::await_initial_status`
            worker.block_channel();
            worker.await_initial_status()?;
            worker.unblock_channel();
        }

        Ok(worker)
    }

    /// Take the listening sockets that come with this worker, then the state that it
    /// starts from.
    fn apply_initial_state(
        &mut self,
        initial_state: Option<InitialState>,
        listener_scm_batches: bool,
    ) -> Result<(), ServerError> {
        // Take the retiring worker's listening sockets BEFORE applying the
        // initial state, because that state is what adopts them.
        //
        // The supervisor delivers the descriptors over SCM before it sends
        // the initial `Status` request. `fork_main_into_worker`
        // (`crates/bin/src/worker.rs`) sends the single frame. For batched upgrades,
        // `CommandHub::advance_listener_forwards` (`crates/bin/src/command/server/workers.rs`)
        // sends the frames and terminator while the command FIFO is parked.
        // `ConfigState::produce_initial_state` carries one `ActivateListener`
        // per active listener. Receiving them afterwards left `scm_listeners`
        // empty for the whole initial state, so every `ActivateListener` took
        // the `server_bind` / `udp_bind` branch (which succeeds only because
        // of `SO_REUSEPORT`), the listener came up `active`, and the inherited
        // descriptor was then dropped unused by the next, short-circuiting
        // activation — discarding the accept backlog (TCP/HTTP/HTTPS) and
        // the receive buffer (UDP) the hand-off exists to preserve (sozu#1342).
        //
        // This read blocks the starting worker only. A cold worker receives
        // one empty manifest and binds each configured listener during
        // activation.
        info!("will try to receive listeners");
        self.scm
            .set_blocking(true)
            .map_err(|scm_err| ServerError::ScmSocket {
                msg: "Could not set the scm socket to blocking".to_string(),
                scm_err,
            })?;
        let received = if listener_scm_batches {
            self.scm.receive_listener_batches()
        } else {
            self.scm.receive_listeners()
        };
        let listeners = received.map_err(|scm_err| ServerError::ScmSocket {
            msg: "could not receive listeners from the scm socket".to_string(),
            scm_err,
        })?;
        self.scm
            .set_blocking(false)
            .map_err(|scm_err| ServerError::ScmSocket {
                msg: "Could not set the scm socket to unblocking".to_string(),
                scm_err,
            })?;
        info!("received listeners: {:?}", listeners);
        self.scm_listeners = Some(listeners);

        if let Some(state) = initial_state
            && let Err(error) = self.replay_initial_state(state)
        {
            if let Some(listeners) = self.scm_listeners.take() {
                self.close_inherited_sockets(listeners);
            }
            return Err(error);
        }

        self.report_unclaimed_inherited_sockets();
        Ok(())
    }

    /// Have the health checks trust these authorities instead of the ones the system
    /// has. To be called before [`Self::start`].
    #[cfg(any(test, feature = "e2e-hooks"))]
    pub fn replace_system_roots(&mut self, roots: std::sync::Arc<rustls::RootCertStore>) {
        self.health_checker.replace_system_roots(roots);
    }

    /// The configuration that it applied, for who compares it with the one of the main
    /// process.
    pub fn config_state(&self) -> &ConfigState {
        &self.config_state
    }

    /// The sessions of its clients and of its listeners, for who looks at them from outside.
    pub fn sessions(&self) -> &Rc<RefCell<SessionManager>> {
        &self.sessions
    }

    /// The backend connections that no session of this worker holds.
    pub fn idle_backends(&self) -> &Rc<RefCell<IdleBackends<Named<R::Network>>>> {
        &self.idle_backends
    }

    fn replay_initial_state(&mut self, state: InitialState) -> Result<(), ServerError> {
        // The queue belongs to the thread and can hold replies from a previous server.
        QUEUE.with(|queue| queue.borrow_mut().clear());

        for request in state.requests {
            trace!("generating initial config request: {:#?}", request);
            let dispatch = self.notify_proxys_inner(request, true);
            // Initial orders are internal. Consume their replies here, before
            // any other order or the readiness handshake can run.
            let failure = QUEUE.with(|queue| {
                queue
                    .borrow_mut()
                    .drain(..)
                    .find(WorkerResponse::is_failure)
            });
            dispatch?;
            if let Some(response) = failure {
                return Err(ServerError::InitialStateReplay {
                    request_id: response.id,
                    message: response.message,
                });
            }
        }
        Ok(())
    }

    /// Answer the main process on the blocking channel until its `Status`
    /// ends the handshake, before `Server::run` can start any probe.
    ///
    /// A worker that is sent protected health checks first gets the capability
    /// query, then any number of prepare, commit and release cycles (or an
    /// abort), each answered by `ProtectedWorker::handle` straight on the
    /// channel. `BootstrapStage` admits one request at a time and moves on
    /// only when the handler returned the exact typed reply; anything else
    /// gets a static refusal and the loop keeps waiting. There is no timer
    /// here: the loop ends with a valid `Status` or a channel error, and the
    /// main process owns the deadline.
    fn await_initial_status(&mut self) -> Result<(), ServerError> {
        let mut stage = BootstrapStage::Start;
        loop {
            let WorkerRequest { id, mut content } = self
                .channel
                .read_message()
                .map_err(ServerError::ReadInitialMessage)?;
            // the request is never logged: a prepare order carries clear values
            debug!("got initial message {}", id);

            let Some(request_type) = content.request_type.as_mut() else {
                self.answer_initial(worker_response_error(id, REFUSED_INITIAL_REQUEST))?;
                continue;
            };

            if matches!(request_type, RequestType::Status(_)) {
                if !stage.accepts_status() {
                    self.answer_initial(worker_response_error(id, REFUSED_INITIAL_REQUEST))?;
                    continue;
                }
                self.answer_initial(WorkerResponse::ok(id))?;
                return Ok(());
            }

            let Some(step) = stage.step(request_type) else {
                self.answer_initial(worker_response_error(id, REFUSED_INITIAL_REQUEST))?;
                continue;
            };
            let response = self.handle_protected_health_check(&id, request_type);
            match response {
                Some(response) if step.is_answered_by(&response) => {
                    stage = step.next;
                    self.answer_initial(response)?;
                }
                // a refusal of the handler is forwarded as it is
                Some(response) if response.status != ResponseStatus::Ok as i32 => {
                    self.answer_initial(response)?;
                }
                _ => {
                    self.answer_initial(worker_response_error(id, REFUSED_INITIAL_REQUEST))?;
                }
            }
        }
    }

    fn answer_initial(&mut self, response: WorkerResponse) -> Result<(), ServerError> {
        self.channel
            .write_message(&response)
            .map_err(ServerError::WriteInitialAnswer)
    }

    /// Start the clocks of the loop. To be called once, before the first
    /// [`Self::before_wait`].
    pub fn start(&mut self) {
        self.last_sessions_len = self.sessions.borrow().slots_besides_idle();

        self.last_zombie_check = clock::now();
        self.loop_start = clock::now();
    }

    /// How many sockets can have an event, at most.
    fn sockets(&self) -> usize {
        self.sessions.borrow().slab.len()
            + self.health_checker.in_flight_len()
            + self.udp.borrow().health_in_flight_len()
    }

    /// Serve what happened during the wait, then do the rest of the work of one
    /// iteration of the loop: the sessions that have work left, the deadlines that
    /// elapsed, the connections that wait, the health checks, the metrics.
    ///
    /// `events` has what the sockets reported since the last turn, by the token of their
    /// registration. The runtime that waited makes it, and gives an empty one when the
    /// wait only ran out. They are read twice: the backend connections at rest hear theirs
    /// before any session takes one of them.
    pub fn turn(
        &mut self,
        events: impl IntoIterator<Item = (Token, Ready), IntoIter: Clone>,
    ) -> AfterTurn {
        let after = self.take_turn(events);
        if after == AfterTurn::Stop {
            // However the worker stops, before its last metrics leave.
            self.idle_backends.borrow_mut().close_all();
        }
        after
    }

    fn take_turn(
        &mut self,
        events: impl IntoIterator<Item = (Token, Ready), IntoIter: Clone>,
    ) -> AfterTurn {
        let events = events.into_iter();
        // Before anything can open a socket, see
        // `Worker::ready_if_same_socket`.
        self.sessions.borrow_mut().slab.begin_turn();

        // Taken before this turn's events are dispatched, so a session
        // that yields while serving them waits for the next poll instead
        // of running another budget before any other descriptor is read.
        let yielded = std::mem::take(&mut self.yielded_sessions);

        let after_epoll = clock::now();
        time!(
            names::event_loop::EPOLL_TIME,
            (after_epoll - self.loop_start).as_millis()
        );
        self.loop_start = after_epoll;

        // Before `send_queue`, so an expiry event leaves on this turn.
        tick_metric_detail_leases(after_epoll);

        // Nothing opened a socket in this turn yet, so each event is that of the socket
        // which has its token. The walk below gives those of a connection that stays at
        // rest again, and nothing is left to read then.
        self.idle_backends
            .borrow_mut()
            .begin_turn(after_epoll, events.clone());

        self.send_queue();

        let sockets = self.sockets();
        let mut told = 0;
        for (token, ready) in events {
            told += 1;
            match token {
                // this is the command channel
                Token(0) => {
                    // An error is a close too: the main process resets
                    // the channel when it closes its end with our
                    // answer still unread. The channel is registered
                    // edge-triggered, so no later event would come and
                    // nothing could drive the worker any more.
                    if ready.is_error() {
                        error!(
                            "error on command channel, the main process can no longer reach this worker"
                        );
                        return AfterTurn::Stop;
                    }
                    if ready.is_hup() {
                        error!("command channel was closed");
                        return AfterTurn::Stop;
                    }
                    self.channel.handle_events(ready);

                    // loop here because iterations has borrow issues
                    loop {
                        QUEUE.with(|queue| {
                            if !(*queue.borrow()).is_empty() {
                                self.channel.interest.insert(Ready::WRITABLE);
                            }
                        });

                        //trace!("WORKER[{}] channel readiness={:?}, interest={:?}, queue={} elements",
                        //  line!(), self.channel.readiness, self.channel.interest, self.queue.len());
                        if self.channel.readiness() == Ready::EMPTY {
                            break;
                        }

                        // exit the big loop on a HardStop, or on a frame
                        // that ends the reading of orders
                        if self.read_channel_messages_and_notify() {
                            return AfterTurn::Stop;
                        }

                        QUEUE.with(|queue| {
                            if !(*queue.borrow()).is_empty() {
                                self.channel.interest.insert(Ready::WRITABLE);
                            }
                        });

                        self.send_queue();
                    }
                }
                // timer tick
                Token(1) => {
                    while let Some(t) = TIMER.with(|timer| timer.borrow_mut().poll()) {
                        self.timeout(t);
                    }
                }
                // metrics socket is writable
                Token(2) => METRICS.with(|metrics| {
                    (*metrics.borrow_mut()).writable();
                }),
                // ListenToken: 1 listener <=> 1 token
                // ProtocolToken (HTTP/HTTPS/TCP): 1 connection <=> 1 token
                token if self.health_checker.owns_token(token) => {
                    self.health_checker.ready(token);
                }
                token if self.udp.borrow().health_owns_token(token) => {
                    self.udp.borrow_mut().health_ready(token);
                }
                token => self.ready_if_same_socket(token, ready),
            }
        }
        self.run_starved_sessions();
        self.resume_yielded_sessions(yielded);

        let heard_until = self.heard.serve(after_epoll, clock::now(), told, sockets);
        if let Some(deadline) = self.should_poll_at
            && let Some(heard_until) = heard_until
            && deadline <= heard_until
        {
            while let Some(t) = TIMER.with(|timer| timer.borrow_mut().poll_at(heard_until)) {
                //info!("polled for timeout: {:?}", t);
                self.timeout(t);
            }
        }
        self.handle_remaining_readiness();
        self.create_sessions();
        // Behind everything that opens a connection in this turn, but the probes.
        self.tend_idle_backends();

        self.should_poll_at = TIMER.with(|timer| timer.borrow().next_poll_date());

        self.zombie_check();
        // The clock is read only for a worker that has a health check.
        if !self.health_checker.is_idle(&self.backends) {
            self.health_checker
                .poll(&self.backends, &self.network, clock::now());
        }
        // Drive the UDP endpoint health prober (TCP-probe + hysteresis +
        // fail-open). Non-blocking; no-op when no UDP cluster has health
        // configured.
        self.udp.borrow_mut().health_poll();

        // Frontend session gauges. `client.connections` keeps the
        // per-event signal from `SessionManager::incr/decr`; the rest
        // follow the once-per-iteration batching contract this run loop
        // uses for `process.uptime_seconds` / `server.live`.
        //
        // Both percentages chart the session slots, those of listeners and
        // UDP flows left out (`SessionManager::session_slots`): neither is a
        // connection, so a worker holding thousands of listeners and no
        // connection reads close to 0. `slab.usage_percent` charts them
        // against the capacity sized for connections
        // (`SessionManager::session_capacity`);
        // `slab.accept_threshold_percent` against the `at_capacity()`
        // accept gate (`10 + 2 * max_connections`, see
        // `SessionManager::accept_slab_threshold`). The capacity sized for
        // connections can be larger than that gate
        // (`slab_entries_per_connection` > 2), so the two gauges are kept
        // independent on purpose.
        {
            let sessions = self.sessions.borrow();
            let nb_connections = sessions.nb_connections;
            let max_connections = sessions.max_connections;
            let slab_len = sessions.slab.len();
            let slab_capacity = sessions.slab.capacity();
            let listener_slots = sessions.listener_slots();
            let session_slots = sessions.session_slots();
            let session_capacity = sessions.session_capacity();
            let accept_threshold = sessions.accept_slab_threshold();

            gauge!(names::client::CONNECTIONS, nb_connections);
            gauge!(names::client::CONNECTIONS_MAX, max_connections);
            if let Some(percent) = (nb_connections * 100).checked_div(max_connections) {
                gauge!(names::client::CONNECTIONS_PERCENT, percent);
            }

            gauge!(names::slab::ENTRIES, slab_len);
            gauge!(names::slab::LISTENER_ENTRIES, listener_slots);
            gauge!(names::slab::CAPACITY, slab_capacity);
            if let Some(percent) = (session_slots * 100).checked_div(session_capacity) {
                gauge!(names::slab::USAGE_PERCENT, percent);
            }
            if let Some(percent) = (session_slots * 100).checked_div(accept_threshold) {
                gauge!(names::slab::ACCEPT_THRESHOLD_PERCENT, percent);
            }
        }
        self.idle_backends.borrow_mut().publish();
        // Buffer pool gauges. `buffer.in_use` replaces the older
        // `buffer.number` (renamed in `crates/proto/src/pool.rs` for naming
        // consistency with the surrounding `buffer.*` keys).
        // `buffer.usage_percent` is computed against the configured
        // `buffer.capacity` so dashboards can chart pool pressure.
        {
            let pool = self.pool.borrow();
            let used = pool.inner.used();
            let capacity = pool.inner.capacity();
            gauge!(names::buffer::IN_USE, used);
            gauge!(names::buffer::CAPACITY, capacity);
            if let Some(percent) = (used * 100).checked_div(capacity) {
                gauge!(names::buffer::USAGE_PERCENT, percent);
            }
        }
        // 1Hz tick for `accept_queue.saturated_seconds`. Increments once
        // per `ACCEPT_SATURATION_TICK` while `SessionManager::can_accept`
        // is `false`. Distinguishes "queue spent N seconds at max" from
        // "queue briefly hit max" — the binary `accept_queue.backpressure`
        // gauge collapses that duration. Sampled here rather than via a
        // dedicated mio timer because the run loop ticks at least once
        // per `poll_timeout` (1s by default), which is granular enough.
        let now = clock::now();
        if now.duration_since(self.last_saturation_tick) >= ACCEPT_SATURATION_TICK {
            if !self.sessions.borrow().can_accept {
                incr!(names::accept_queue::SATURATED_SECONDS);
            }
            self.last_saturation_tick = now;
        }
        // Process / runtime gauges sampled once per loop iteration. Same
        // batch as `client.connections` so dashboards see them update in
        // lock-step.
        gauge!(
            names::process::UPTIME_SECONDS,
            (clock::now() - self.started_at).as_secs() as usize
        );
        // `server.live` flips to 0 once a graceful shutdown is requested,
        // matching Envoy's `server.live` semantics. L4 health checks
        // (HAProxy / cloud LBs) can poll this gauge to drain a worker
        // before the OS-level termination signal lands.
        gauge!(
            names::server::LIVE,
            if self.shutting_down.is_some() { 0 } else { 1 }
        );
        METRICS.with(|metrics| {
            (*metrics.borrow_mut()).send_data();
        });

        if self.shutting_down.is_some() && self.shut_down_sessions() {
            return AfterTurn::Stop;
        }
        if !self.closing_sessions.is_empty() {
            self.drive_closing_sessions();
        }
        // Behind all that makes events: the next turn may come only when the wait runs out.
        self.send_queue();
        AfterTurn::Wait
    }

    /// End an iteration of the loop, and say how long to wait for the next event at
    /// most. `None` waits for as long as it takes. To be called before every wait, even
    /// after one that failed.
    pub fn before_wait(&mut self) -> Option<Duration> {
        self.reset_loop_time_and_get_timeout()
    }

    fn reset_loop_time_and_get_timeout(&mut self) -> Option<Duration> {
        let now = clock::now();
        time!(
            names::event_loop::EVENT_LOOP_TIME,
            (now - self.loop_start).as_millis()
        );

        // A health probe is judged at its deadline, and has no timer to say so.
        let probes = [
            self.health_checker.next_deadline(),
            self.udp.borrow().next_health_deadline(),
        ];
        let probes = probes.into_iter().flatten().min();
        let probes = probes.map(|deadline| deadline.saturating_duration_since(now));
        let mut timeout = turn::wait(
            now,
            self.should_poll_at,
            self.poll_timeout.into_iter().chain(probes).min(),
            self.shutting_down.is_some() || !self.closing_sessions.is_empty(),
            !self.yielded_sessions.is_empty()
                || self.health_checker.has_launches_left()
                || self.hears_before_it_leaves,
        );
        // A connection that waits for room may need the next turn sooner than
        // any event comes.
        let accepting = self.shutting_down.is_none() && self.paused_listener_transfer.is_none();
        let next_turn = self
            .admission
            .poll_timeout(now, accepting, &self.sessions.borrow());
        if let Some(next_turn) = next_turn {
            timeout = Some(timeout.map_or(next_turn, |current| current.min(next_turn)));
        }

        self.loop_start = now;
        self.heard.ask(now);
        timeout
    }

    /// Returns true if the worker must leave its event loop: on a `HardStop`, or
    /// on a frame longer than the channel can take, behind which no order can be
    /// read any more.
    fn read_channel_messages_and_notify(&mut self) -> bool {
        if !self.channel.readiness().is_readable() {
            return false;
        }

        if let Err(e) = self.channel.readable() {
            error!("error reading from channel: {:?}", e);
        }

        loop {
            let unread = self.channel.front_buf.available_data();
            let request = self.channel.read_message();
            debug!("Received request {:?}", request);
            match request {
                Ok(request) => match request.content.request_type {
                    Some(RequestType::HardStop(_)) => {
                        let req_id = request.id.clone();
                        self.notify(request);
                        if let Err(e) = self.channel.write_message(&WorkerResponse::ok(req_id)) {
                            error!("Could not send ok response to the main process: {}", e);
                        }
                        if let Err(e) = self.channel.run() {
                            error!("Error while running the server channel: {}", e);
                        }
                        return true;
                    }
                    Some(RequestType::SoftStop(_)) => {
                        self.cancel_listener_handoff("SoftStop order");
                        // A repeated `SoftStop` does not push the drain
                        // deadlines back: they count from the first one.
                        self.soft_stop_at.get_or_insert_with(clock::now);
                        self.shutting_down = Some(request.id.clone());
                        self.last_sessions_len = self.sessions.borrow().slots_besides_idle();
                        self.notify(request);
                    }
                    Some(RequestType::ListenerHandoff(ref handoff)) => {
                        let response = self.handle_listener_handoff(&request.id, handoff);
                        push_queue(response);
                    }
                    Some(RequestType::ReturnListenSockets(_)) => {
                        info!("received ReturnListenSockets order");
                        match self.return_listen_sockets() {
                            Ok(_) => push_queue(WorkerResponse::ok(request.id)),
                            Err(error) => push_queue(worker_response_error(
                                request.id,
                                format!("Could not send listeners on scm socket: {error:?}"),
                            )),
                        }
                    }
                    _ => self.notify(request),
                },
                // The channel does not consume this frame, so it stays at the head
                // of the buffer. A worker that nothing can command any more leaves,
                // and the main process replaces it. Its connections are cut, as
                // when the command channel closes.
                Err(ChannelError::MessageTooLarge {
                    message_len, max, ..
                }) => {
                    error!(
                        "the main process sent an order of {} bytes, over the {} bytes that \
                         max_command_buffer_size allows on this side: this worker can read no \
                         further order and stops, its connections are closed",
                        message_len, max
                    );
                    // The orders ahead of it are applied: their answers leave as
                    // far as the socket has room for them.
                    self.send_queue();
                    return true;
                }
                // There is no whole message in the buffer, or the frame at its head
                // was refused.
                Err(_) => {
                    // if the message was too large, we grow the buffer and retry to read if possible
                    if (self.channel.interest & self.channel.readiness).is_readable() {
                        if let Err(e) = self.channel.readable() {
                            error!("error reading from channel: {:?}", e);
                        }
                        continue;
                    }
                    // A refused frame that was consumed can have a whole one behind
                    // it, already out of the socket: no event will come for it. Each
                    // such turn consumes bytes, so the loop ends.
                    if self.channel.front_buf.available_data() < unread {
                        continue;
                    }
                    break;
                }
            }
        }
        false
    }

    /// Scans all sessions that have been inactive for longer than the configured interval
    fn zombie_check(&mut self) {
        let now = clock::now();
        if now - self.last_zombie_check < self.zombie_check_interval {
            return;
        }
        info!("zombie check");
        // `now` is sampled this iteration and we only get here past the
        // interval gate, so the check timestamp advances monotonically.
        debug_assert!(
            now >= self.last_zombie_check,
            "zombie-check timestamp must never move backwards"
        );
        self.last_zombie_check = now;

        let mut zombie_tokens = HashSet::new();

        // find the zombie sessions
        for (_index, session) in self
            .sessions
            .borrow()
            .slab
            .iter()
            .filter(|(_, c)| now - c.borrow().last_event() > self.zombie_check_interval)
        {
            let session_token = session.borrow().frontend_token();
            if !zombie_tokens.contains(&session_token) {
                session.borrow().print_session();
                zombie_tokens.insert(session_token);
            }
        }

        // Listen/system sessions report the current time as their last event,
        // so `now - last_event` is ~0 and never exceeds the interval: a
        // listener can never be collected as a zombie. Assert the set is free
        // of listen protocols before we reap it.
        debug_assert!(
            !self.sessions.borrow().slab.iter().any(|(_, session)| {
                let s = session.borrow();
                zombie_tokens.contains(&s.frontend_token())
                    && matches!(
                        s.protocol(),
                        Protocol::HTTPListen | Protocol::HTTPSListen | Protocol::TCPListen
                    )
            }),
            "zombie reaping must never target a listener session"
        );

        let zombie_count = zombie_tokens.len() as i64;
        count!(names::misc::ZOMBIES, zombie_count);

        let remaining_count = self.shut_down_sessions_by_frontend_tokens(zombie_tokens);
        info!(
            "removing {} zombies ({} remaining entries after close)",
            zombie_count, remaining_count
        );
    }

    /// Calls close on targeted sessions, yields the number of entries in the slab
    /// that were not properly removed
    fn shut_down_sessions_by_frontend_tokens(&self, tokens: HashSet<Token>) -> usize {
        turn::close(&self.sessions, &tokens)
    }

    /// By when the client of `session` has to send its first request, for a soft stop ordered
    /// at `soft_stop_at` to wait for it. It connected before the order, and no other worker
    /// can serve it: this one has its connection. `None` if it had one already, or if its
    /// time is over.
    ///
    /// Its time is over once the worker has heard all that was sent by then
    /// ([`turn::Heard`]), as for any other deadline: its bytes may have come while the
    /// worker was held up. However little time a silent client has, the worker hears it once:
    /// its session may have begun in this very turn, behind a wait in the accept queue, with
    /// its request in its socket.
    fn first_request_by(
        &self,
        session: &dyn ProxySession,
        soft_stop_at: Instant,
    ) -> Option<Instant> {
        if !session.awaits_first_request() {
            return None;
        }
        let free_buffers = self.pool.borrow().available();
        let silent_since = session.silent_since();
        let deadline = match silent_since {
            // It does not keep the buffers that a request may wait for.
            Some(since) if self.admission.buffers_to_lend(free_buffers) < BUFFERS_PER_REQUEST => {
                since
            }
            Some(since) => since + FIRST_BYTES_GRACE,
            None => session.last_event() + FIRST_REQUEST_GRACE,
        };
        let deadline = deadline.min(soft_stop_at + FIRST_REQUEST_GRACE);
        let is_over = self.heard.until().is_some_and(|heard_until| {
            let is_heard = silent_since.is_none_or(|since| since < heard_until);
            is_heard && deadline <= heard_until
        });
        (!is_over).then_some(deadline)
    }

    /// Order sessions to shut down, check that they are all down.
    ///
    /// A session whose client is still opening its connection goes on as if
    /// nothing had been ordered (`Worker::first_request_by`). Each other one answers
    /// `ProxySession::soft_stop_drain`: it closes now,
    /// keeps finishing its HTTP work, or, for a TCP session or a WebSocket
    /// pipe whose listener sets `drain_timeout_seconds`, keeps forwarding
    /// until that deadline. An HTTP/1.1 connection between two requests waits
    /// for the next one as long, or five seconds when it is not set. The pass
    /// sets the `server.drain.*_sessions` gauges to the sessions still
    /// draining, logs the start of the drain once, and logs every pass whose
    /// deadline closes sessions.
    ///
    /// The backend connections at rest wait for the sessions, which may still need
    /// them, and the worker does not wait for them: they close with the last session.
    fn shut_down_sessions(&mut self) -> bool {
        // PRE: only a soft stop drains, and its request is what the last pass
        // answers.
        debug_assert!(
            self.shutting_down.is_some(),
            "shut_down_sessions runs only during a soft stop"
        );
        let now = clock::now();
        // Set when the `SoftStop` arrived; a pass driven without one (a unit
        // test) starts the clock here.
        let soft_stop_at = *self.soft_stop_at.get_or_insert(now);
        let sessions_count = self.sessions.borrow().slots_besides_idle();
        let mut sessions_to_shut_down = HashSet::new();
        // A session holds one slab entry per token and is asked once per
        // entry, as before the drain existed; it is counted once, under its
        // frontend token.
        let mut counted = HashSet::new();
        let mut draining = HashSet::new();
        let mut tally = DrainTally::default();
        let mut idle = Vec::new();
        let mut idle_buffers = 0;
        let mut hears_first = false;

        for (_key, session) in self.sessions.borrow().slab.iter() {
            let mut session = session.borrow_mut();
            let token = session.frontend_token();
            if let Some(deadline) = self.first_request_by(&*session, soft_stop_at) {
                hears_first |= deadline <= now;
                continue;
            }
            let mut verdict = session.soft_stop_drain(soft_stop_at, now);
            if session.is_kept_idle()
                && self.admission.idle_grace() == IdleGrace::Over
                && session.shutting_down()
            {
                verdict = SoftStopDrain::Close;
            }
            if verdict.closes() {
                debug!(
                    "Server killing session from shutting_down: token={:?}, protocol={:?}, verdict={:?}",
                    token,
                    session.protocol(),
                    verdict
                );
                sessions_to_shut_down.insert(Token(token.0));
            }
            if counted.insert(token) {
                tally.record(verdict);
                if session.is_kept_idle() && !verdict.closes() {
                    idle.push(token);
                    idle_buffers += session.pool_buffers();
                }
                if matches!(verdict, SoftStopDrain::Draining { .. }) {
                    draining.insert(token);
                }
            }
        }

        self.hears_before_it_leaves = hears_first;
        self.admission.left_idle(idle_buffers);
        // They leave the limits of their addresses to others. A next request counts again.
        for token in idle {
            self.sessions.borrow_mut().untrack_all_cluster_ip(token);
        }
        self.pool.borrow_mut().can_be_refilled =
            matches!(self.admission.idle_grace(), IdleGrace::Holds(_));

        // POST: a session whose deadline elapsed is closed on this pass, and
        // one still draining is not.
        debug_assert!(
            tally.expired() <= sessions_to_shut_down.len(),
            "every session whose drain deadline elapsed must be closed on this pass"
        );
        debug_assert!(
            draining.is_disjoint(&sessions_to_shut_down) && draining.len() == tally.draining(),
            "a session still draining must be kept, and counted once"
        );

        if !self.drain_announced && tally.draining() > 0 {
            self.drain_announced = true;
            info!(
                "soft stop: draining {} TCP, {} WebSocket and {} idle HTTP/1.1 sessions under \
                 their listener's drain_timeout_seconds, the last deadline in {:.1}s",
                tally.draining_tcp,
                tally.draining_websocket,
                tally.draining_http1,
                tally.longest_remaining.as_secs_f64()
            );
        }
        if tally.expired() > 0 {
            info!(
                "soft stop: drain deadline elapsed, closing {} TCP, {} WebSocket and {} idle \
                 HTTP/1.1 sessions still open ({} still draining)",
                tally.expired_tcp,
                tally.expired_websocket,
                tally.expired_http1,
                tally.draining()
            );
        }
        // Counted afresh on every pass, never decremented: a gauge set this
        // way cannot underflow, and reads 0 once the last one is gone.
        gauge!(names::server::DRAIN_TCP_SESSIONS, tally.draining_tcp);
        gauge!(
            names::server::DRAIN_WEBSOCKET_SESSIONS,
            tally.draining_websocket
        );
        gauge!(names::server::DRAIN_HTTP1_SESSIONS, tally.draining_http1);
        let at_rest = self.idle_backends.borrow().len();
        let _ = self.shut_down_sessions_by_frontend_tokens(sessions_to_shut_down);
        debug_assert!(
            self.idle_backends.borrow().len() <= at_rest,
            "a session that was ordered to end closes its connections to the backends"
        );

        let new_sessions_count = self.sessions.borrow().slots_besides_idle();

        if new_sessions_count < sessions_count {
            let now = clock::now();
            if let Some(last) = self.last_shutting_down_message
                && (now - last) > Duration::from_secs(5)
            {
                info!(
                    "closed {} sessions, {} sessions left, base_sessions_count = {}",
                    sessions_count - new_sessions_count,
                    new_sessions_count,
                    self.base_sessions_count
                );
            }
            self.last_shutting_down_message = Some(now);
        }

        // A connection that waits for its session gets it on a later turn.
        if new_sessions_count <= self.base_sessions_count && self.admission.queued() == 0 {
            info!("last session stopped, shutting down!");
            self.idle_backends.borrow_mut().close_all();
            // The run loop sends the metrics at the top of its next turn,
            // which this worker will not take: send the last values now, so
            // that `server.live` and the drain gauges do not stay at their
            // previous ones.
            METRICS.with(|metrics| {
                (*metrics.borrow_mut()).send_and_flush_last();
            });
            if let Err(e) = self.channel.run() {
                error!("Error while running the server channel: {}", e);
            }
            // self.block_channel();
            let id = self
                .shutting_down
                .take()
                .expect("should have shut down correctly"); // panicking here makes sense actually

            debug!("Responding OK to main process for request {}", id);

            let proxy_response = WorkerResponse::ok(id);
            if let Err(e) = self.channel.write_message(&proxy_response) {
                error!("Could not write response to the main process: {}", e);
            }
            if let Err(e) = self.channel.run() {
                error!("Error while running the server channel: {}", e);
            }
            return true;
        }

        if new_sessions_count < self.last_sessions_len {
            info!(
                "shutting down, {} slab elements remaining (base: {})",
                new_sessions_count - self.base_sessions_count,
                self.base_sessions_count
            );
            self.last_sessions_len = new_sessions_count;
        }

        false
    }

    /// Order every session `target` selects to close, the way a soft stop
    /// orders all of them: `ProxySession::shutting_down` closes it now when it
    /// is idle (or TCP, or WebSocket), and otherwise lets it finish its
    /// in-flight HTTP work, which `Worker::drive_closing_sessions` then
    /// watches.
    fn close_sessions(&mut self, target: &SessionTarget) -> ClosedSessions {
        // One slab entry per token: a session appears under its frontend
        // token and under each backend token, so deduplicate by frontend.
        let mut targeted: BTreeMap<Token, Rc<RefCell<dyn ProxySession>>> = BTreeMap::new();
        for (_key, session) in self.sessions.borrow().slab.iter() {
            let borrowed = session.borrow();
            if borrowed.targets(target) {
                targeted
                    .entry(borrowed.frontend_token())
                    .or_insert_with(|| session.clone());
            }
        }

        let mut to_close = HashSet::new();
        let mut draining = 0u64;
        for (token, session) in targeted {
            if session.borrow_mut().shutting_down() {
                to_close.insert(token);
            } else {
                draining += 1;
                self.closing_sessions.push(&session);
            }
        }
        let closed = to_close.len() as u64;
        let at_rest = self.idle_backends.borrow().len();
        self.shut_down_sessions_by_frontend_tokens(to_close);
        debug_assert!(
            self.idle_backends.borrow().len() <= at_rest,
            "a session that was ordered to end closes its connections to the backends"
        );
        // No client loses anything with these, so they are not in the count.
        self.idle_backends.borrow_mut().close_targets(target);

        // Post: every session left draining is tracked for the next ticks.
        debug_assert!(
            self.closing_sessions.len() as u64 >= draining,
            "every draining session must be watched by drive_closing_sessions"
        );
        ClosedSessions { closed, draining }
    }

    /// Re-ask every session a `CloseSessions` request left draining whether it
    /// can close now, and close those that can. Run once per loop tick while
    /// any is left.
    fn drive_closing_sessions(&mut self) {
        let mut to_close = HashSet::new();
        self.closing_sessions
            .retain_open(&self.sessions, |token, session| {
                let done = session.borrow_mut().shutting_down();
                if done {
                    to_close.insert(token);
                }
                !done
            });
        // Post: a session is either closed now or still watched, never both.
        debug_assert!(
            self.closing_sessions
                .tokens()
                .all(|token| !to_close.contains(&token)),
            "a session closed this tick must not stay watched"
        );
        self.shut_down_sessions_by_frontend_tokens(to_close);
    }

    /// Do what a session that just ran wants: see [`AfterRun`].
    fn settle(&mut self, session: SharedSession, after: AfterRun) {
        // One that runs again is asked behind that run, and one that closes is not.
        let stays = matches!(after, AfterRun::Wait | AfterRun::Resume);
        if self.shutting_down.is_some() && stays && session.borrow().is_kept_idle() {
            self.admission.left_idle_by_a_run();
        }
        match after {
            AfterRun::Wait => {}
            AfterRun::Run => self.serve(session),
            AfterRun::Resume => self.yielded_sessions.push(&session),
            AfterRun::Close => {
                debug!(
                    "Server killing session: token={:?}, protocol={:?}",
                    session.borrow().frontend_token(),
                    session.borrow().protocol()
                );
                self.kill_session(session);
            }
        }
    }

    /// Run `ready` again for the sessions that yielded before this turn's
    /// poll (`pending`, taken from `yielded_sessions` right after it), with
    /// the readiness they kept: no new event is merged in. A session that
    /// closed since is skipped ([`SessionQueue::still_open`]), and one that yields
    /// again is queued for the next turn (sozu-proxy/sozu#1906).
    fn resume_yielded_sessions(&mut self, pending: SessionQueue) {
        self.resume(pending);
    }

    fn kill_session(&self, session: Rc<RefCell<dyn ProxySession>>) {
        let token = session.borrow().frontend_token();
        let _ = self.shut_down_sessions_by_frontend_tokens(HashSet::from([token]));
    }

    /// Deals with a response whose frame exceeds the command channel's ceiling
    /// (`max_command_buffer_size`) and can therefore never be written: the
    /// operator is told and the response is dropped. If it was a terminal
    /// answer, the request it answered is given a short `Failure` in its place.
    ///
    /// The main process counts a terminal answer per worker and finishes a
    /// request only once every worker has given one, so dropping the answer
    /// without a stand-in would leave that request waiting for a frame that
    /// cannot arrive. A response that is not terminal (a `Processing` progress
    /// report, or an event) owes the main process nothing: the real answer is
    /// still to come, a `Failure` now would end the request early, and an event
    /// answers no request at all.
    ///
    /// The stand-in is queued again only when it fits under the ceiling but not
    /// in the room a backlog leaves, the transient case `send_queue` already
    /// handles for any response. When even it exceeds the ceiling it is dropped,
    /// so no stand-in is ever replaced by another.
    fn refuse_oversized_response(
        &mut self,
        resp: &WorkerResponse,
        message_len: usize,
        max: usize,
        queue: &mut VecDeque<WorkerResponse>,
    ) {
        error!(
            "Dropping response {}: its {} bytes exceed the {} bytes the command channel can \
             carry (max_command_buffer_size)",
            resp.id, message_len, max
        );

        if !matches!(
            ResponseStatus::try_from(resp.status),
            Ok(ResponseStatus::Ok | ResponseStatus::Failure)
        ) {
            return;
        }

        let stand_in = WorkerResponse::error(
            &resp.id,
            format!(
                "the worker response of {message_len} bytes exceeds the {max} bytes the command \
                 channel can carry (max_command_buffer_size)"
            ),
        );
        match self.channel.write_message(&stand_in) {
            Ok(()) => {}
            Err(ChannelError::MessageTooLarge {
                message_len, max, ..
            }) if message_len <= max => queue.push_front(stand_in),
            Err(e) => error!(
                "Could not write the failure standing in for response {} on the channel: {}",
                resp.id, e
            ),
        }
    }

    fn send_queue(&mut self) {
        if self.channel.readiness.is_writable() {
            QUEUE.with(|q| {
                let mut queue = q.borrow_mut();
                loop {
                    if let Some(resp) = queue.pop_front() {
                        debug!("Sending response {:?}", resp);
                        match self.channel.write_message(&resp) {
                            Ok(()) => {}
                            // The framed response is bigger than the channel's
                            // ceiling (`max_command_buffer_size`). Unlike a
                            // frame that only misses the room left in a
                            // backlogged buffer, no drain ever admits it, so
                            // keeping it at the head of the queue would make
                            // this loop retry it for good, with the worker's
                            // only thread never back in `epoll_wait`.
                            Err(ChannelError::MessageTooLarge {
                                message_len, max, ..
                            }) if message_len > max => {
                                self.refuse_oversized_response(&resp, message_len, max, &mut queue);
                            }
                            Err(e) => {
                                error!("Could not write message {} on the channel: {}", resp, e);
                                queue.push_front(resp);
                            }
                        }
                    }

                    if self.channel.back_buf.available_data() > 0
                        && let Err(e) = self.channel.writable()
                    {
                        error!("error writing to channel: {:?}", e);
                    }

                    if !self.channel.readiness.is_writable() {
                        break;
                    }

                    if self.channel.back_buf.available_data() == 0 && queue.is_empty() {
                        break;
                    }
                }
            });
        }
    }

    fn notify(&mut self, message: WorkerRequest) {
        // Run the lease janitor here too, not only from the run loop: the
        // same `now` reading is threaded into `lease_apply` below
        // (`SetMetricDetail` arm) so the whole lease lifecycle for this
        // `notify` call is anchored to one clock read, and a query never
        // reports a lease the janitor is already due to retire.
        let now = clock::now();
        tick_metric_detail_leases(now);
        match &message.content.request_type {
            Some(RequestType::ConfigureMetrics(configuration)) => {
                match MetricsConfiguration::try_from(*configuration) {
                    Ok(metrics_config) => {
                        METRICS.with(|metrics| {
                            (*metrics.borrow_mut()).configure(&metrics_config);
                            push_queue(WorkerResponse::ok(message.id));
                        });
                        self.idle_backends.borrow_mut().forget_published();
                    }
                    Err(e) => {
                        error!("Error configuring metrics: {}", e);
                        push_queue(WorkerResponse::error(message.id, e));
                    }
                }
                return;
            }
            Some(RequestType::QueryMetrics(query_metrics_options)) => {
                METRICS.with(|metrics| {
                    match (*metrics.borrow_mut()).query(query_metrics_options) {
                        Ok(c) => push_queue(WorkerResponse::ok_with_content(message.id, c)),
                        Err(e) => {
                            error!("Error querying metrics: {}", e);
                            push_queue(WorkerResponse::error(message.id, e))
                        }
                    }
                });
                return;
            }
            // Runtime cardinality lease verb — apply, renew, or clear a lease
            // on this worker's `Aggregator`. The lease bumps `effective` to
            // `max(configured, max(active leases))`; expiry runs on the polled
            // janitor, `tick_metric_detail_leases`. Master-side aggregation
            // into `MetricDetailStatus` lands in a follow-up; for now the
            // worker acks with a bare OK so the existing `worker_request`
            // fan-out path can collect.
            Some(RequestType::SetMetricDetail(req)) => {
                // Master populates the peer binding from the connecting
                // `ClientSession` before fan-out (`crates/bin/src/command/
                // requests.rs::worker_request`). A pre-binding caller or a
                // platform without `SO_PEERCRED` yields `PeerBinding::default()`
                // — clears against that lease are accepted from anyone, per
                // the proto contract on `SetMetricDetail.peer_pid`.
                let presented_binding = crate::metrics::PeerBinding {
                    pid: req.peer_pid,
                    // Master sends Crockford-base32 ULIDs (`Ulid::to_string`);
                    // accept those, with a fallback hex parse for callers that
                    // happen to send `0x…` form. A failed parse degrades to
                    // `None` — the lease store treats that as "binding
                    // unknown" per the proto contract.
                    session_ulid: req.peer_session_ulid.as_deref().and_then(|s| {
                        rusty_ulid::Ulid::from_str(s)
                            .map(u128::from)
                            .ok()
                            .or_else(|| u128::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                    }),
                };
                if req.clear.unwrap_or(false) {
                    // Defense-in-depth: the master pre-validates `client_id`
                    // length at the dispatch site, but worker IPC is not
                    // master-only — fuzz harnesses, serial_test-flagged
                    // integration tests, and future internal callers can
                    // issue an oversized clear directly. Mirror the apply
                    // path's `ClientIdTooLong` arm so an unbounded HashMap
                    // lookup is never driven by an operator-supplied string
                    // here either. The reason string echoes the byte length
                    // but not the operator bytes themselves (symmetric with
                    // the audit-column-smuggling guard on the apply path).
                    if req.client_id.len() > crate::metrics::LEASE_CLIENT_ID_MAX_BYTES {
                        let msg = format!(
                            "SetMetricDetail: clear client_id length {} exceeds {} bytes",
                            req.client_id.len(),
                            crate::metrics::LEASE_CLIENT_ID_MAX_BYTES,
                        );
                        error!("{}", msg);
                        push_queue(WorkerResponse::error(message.id.clone(), msg));
                        return;
                    }
                    // Capture transition fields + post-clear snapshot
                    // before releasing the borrow so we can emit an
                    // Event after AND build the WorkerMetricDetailStatus
                    // payload that the master folds into
                    // `MetricDetailStatus.workers[<worker_id>]`. Without
                    // this payload the master used its own view as a
                    // stand-in for the worker's per-aggregator state.
                    let (outcome, effective_after, configured_after, lease_count_after) = METRICS
                        .with(|metrics| {
                            let mut m = metrics.borrow_mut();
                            let outcome = m.lease_clear(&req.client_id, presented_binding);
                            (
                                outcome,
                                m.detail_effective(),
                                m.detail_configured(),
                                m.lease_count(),
                            )
                        });
                    match outcome {
                        crate::metrics::LeaseClearOutcome::Cleared { previous_effective } => {
                            push_metric_detail_transition(
                                previous_effective,
                                effective_after,
                                "lease_clear",
                                Some(req.client_id.clone()),
                            );
                            push_queue(WorkerResponse::ok_with_content(
                                message.id.clone(),
                                worker_metric_detail_status_content(
                                    configured_after,
                                    effective_after,
                                    previous_effective,
                                    lease_count_after,
                                ),
                            ));
                        }
                        crate::metrics::LeaseClearOutcome::NotFound => {
                            // Silent no-op: no lease existed for that
                            // id. The worker's state is unchanged so
                            // previous_effective == effective.
                            push_queue(WorkerResponse::ok_with_content(
                                message.id.clone(),
                                worker_metric_detail_status_content(
                                    configured_after,
                                    effective_after,
                                    effective_after,
                                    lease_count_after,
                                ),
                            ));
                        }
                        crate::metrics::LeaseClearOutcome::Unauthorized => {
                            // Do NOT echo `req.client_id` here: the operator-
                            // supplied bytes flow back through the master's
                            // worker→reason aggregation into the audit line's
                            // `reason=` column, which is sanitised for control
                            // bytes only. The dedicated `lease_id=` audit
                            // column already carries the operator string
                            // through `sanitize_for_audit_kv`, so re-embedding
                            // it here would let a value containing `,` or `=`
                            // forge a sibling KV pair against SIEM consumers
                            // that split on `, key=value`.
                            let msg = "SetMetricDetail: clear refused (peer \
                                 binding does not match the apply-time owner)"
                                .to_owned();
                            error!("{}", msg);
                            push_queue(WorkerResponse::error(message.id.clone(), msg));
                        }
                    }
                    return;
                }
                let detail_proto = match req.detail {
                    Some(d) => d,
                    None => {
                        // Operator-supplied `client_id` is intentionally
                        // omitted from the reason string: the dedicated
                        // `lease_id=` audit column carries it through the
                        // strict KV sanitiser. See the matching comment on
                        // the `Unauthorized` arm above for the column-
                        // smuggling rationale.
                        let msg = "SetMetricDetail without `detail` and without `clear`".to_owned();
                        error!("{}", msg);
                        push_queue(WorkerResponse::error(message.id.clone(), msg));
                        return;
                    }
                };
                let detail_enum = match MetricDetail::try_from(detail_proto) {
                    Ok(d) => d,
                    Err(e) => {
                        let msg =
                            format!("SetMetricDetail: invalid MetricDetail variant {detail_proto}");
                        error!("{}: {}", msg, e);
                        push_queue(WorkerResponse::error(message.id.clone(), msg));
                        return;
                    }
                };
                let level = MetricDetailLevel::from(detail_enum);
                // Bound the worst case BEFORE we touch the aggregator: the
                // proto contract on `SetMetricDetail.ttl_seconds` says the
                // worker rejects values larger than `LEASE_TTL_MAX` so a
                // stuck operator-side renewer (or a buggy third-party client)
                // cannot lock the worker into elevated cardinality.
                // `Aggregator::lease_apply` refuses them too, for code paths
                // that bypass this dispatch (proto fuzzing, future internal
                // callers).
                if let Some(t) = req.ttl_seconds
                    && u64::from(t) > crate::metrics::LEASE_TTL_MAX.as_secs()
                {
                    let msg = format!(
                        "SetMetricDetail: ttl_seconds={t} exceeds LEASE_TTL_MAX={}",
                        crate::metrics::LEASE_TTL_MAX.as_secs()
                    );
                    error!("{}", msg);
                    push_queue(WorkerResponse::error(message.id.clone(), msg));
                    return;
                }
                let ttl_seconds = req.ttl_seconds.filter(|&t| t > 0).unwrap_or_else(|| {
                    // The default fits in a u32 by construction
                    // (LEASE_TTL_DEFAULT = 60 s); the lossy `as u32` cast
                    // is replaced with a checked conversion so any
                    // future tweak past `u32::MAX` seconds (≈ 136 years)
                    // can't silently truncate. Falls through to 60 s on
                    // the theoretical overflow path.
                    u32::try_from(crate::metrics::LEASE_TTL_DEFAULT.as_secs()).unwrap_or(60)
                });
                let ttl = std::time::Duration::from_secs(ttl_seconds.into());
                let (outcome, configured_after, lease_count_after) = METRICS.with(|metrics| {
                    let mut m = metrics.borrow_mut();
                    let outcome =
                        m.lease_apply(req.client_id.clone(), level, ttl, presented_binding, now);
                    (outcome, m.detail_configured(), m.lease_count())
                });
                match outcome {
                    crate::metrics::LeaseApplyOutcome::Applied {
                        previous_effective,
                        new_effective,
                    } => {
                        push_metric_detail_transition(
                            previous_effective,
                            new_effective,
                            "lease_apply",
                            Some(req.client_id.clone()),
                        );
                        push_queue(WorkerResponse::ok_with_content(
                            message.id.clone(),
                            worker_metric_detail_status_content(
                                configured_after,
                                new_effective,
                                previous_effective,
                                lease_count_after,
                            ),
                        ));
                    }
                    crate::metrics::LeaseApplyOutcome::ClientIdTooLong => {
                        let msg = format!(
                            "SetMetricDetail: client_id length {} exceeds {} bytes",
                            req.client_id.len(),
                            crate::metrics::LEASE_CLIENT_ID_MAX_BYTES,
                        );
                        error!("{}", msg);
                        push_queue(WorkerResponse::error(message.id.clone(), msg));
                    }
                    crate::metrics::LeaseApplyOutcome::TableFull => {
                        // Same audit-column-smuggling guard as the
                        // `Unauthorized` and missing-detail arms: the
                        // operator-supplied `client_id` is already rendered
                        // safely through the strict KV sanitiser in the
                        // audit envelope's `lease_id=` column, so we keep
                        // it out of the reason string.
                        let msg = format!(
                            "SetMetricDetail: lease table at capacity ({} entries); reject new \
                             apply — operators must retry after an active lease expires or is \
                             cleared",
                            crate::metrics::LEASE_TABLE_CAP,
                        );
                        error!("{}", msg);
                        push_queue(WorkerResponse::error(message.id.clone(), msg));
                    }
                    crate::metrics::LeaseApplyOutcome::TtlOutOfRange => {
                        // Unreachable in the normal flow: the dispatch-time
                        // gate above already rejected ttl > LEASE_TTL_MAX.
                        // Surface explicitly so any future bypass (proto
                        // fuzzing, internal callers) fails loud rather
                        // than silently capping the lessor's intent.
                        let msg = format!(
                            "SetMetricDetail: ttl exceeds LEASE_TTL_MAX={} (internal contract \
                             violation: dispatch gate should have rejected)",
                            crate::metrics::LEASE_TTL_MAX.as_secs(),
                        );
                        error!("{}", msg);
                        push_queue(WorkerResponse::error(message.id.clone(), msg));
                    }
                    crate::metrics::LeaseApplyOutcome::Unauthorized => {
                        // A renewal arrived against an existing lease whose
                        // apply-time peer binding does not match the
                        // presented one. The `client_id` is intentionally
                        // omitted from the error string — the audit-log
                        // row already carries it in the dedicated
                        // `lease_id` column, and echoing it here would
                        // route operator-controlled bytes through the
                        // freeform reason field.
                        let msg = "SetMetricDetail: renewal refused (peer binding does not \
                                   match the apply-time owner)"
                            .to_owned();
                        error!("{}", msg);
                        push_queue(WorkerResponse::error(message.id.clone(), msg));
                    }
                }
                return;
            }
            Some(RequestType::Logging(logging_filter)) => {
                info!(
                    "{} changing logging filter to {}",
                    message.id, logging_filter
                );
                // there should not be any errors as it was already parsed by the main process
                let (directives, _errors) = logging::parse_logging_spec(logging_filter);
                logging::LOGGER.with(|logger| {
                    logger.borrow_mut().set_directives(directives);
                });
                push_queue(WorkerResponse::ok(message.id));
                return;
            }
            Some(RequestType::QueryCapabilities(_)) => {
                push_queue(WorkerResponse::ok_with_content(
                    message.id,
                    ContentType::Capabilities(Capabilities::of_this_build()).into(),
                ));
                return;
            }
            Some(RequestType::QueryClustersHashes(_)) => {
                push_queue(WorkerResponse::ok_with_content(
                    message.id.clone(),
                    ContentType::ClusterHashes(ClusterHashes {
                        map: self
                            .config_state
                            .hash_state()
                            .into_iter()
                            .map(|(cluster_id, hash)| (cluster_id.to_string(), hash))
                            .collect(),
                    })
                    .into(),
                ));
                return;
            }
            Some(RequestType::QueryClusterById(cluster_id)) => {
                push_queue(WorkerResponse::ok_with_content(
                    message.id.clone(),
                    ContentType::Clusters(ClusterInformations {
                        vec: self
                            .config_state
                            .cluster_state(cluster_id)
                            .map_or(vec![], |ci| vec![ci]),
                    })
                    .into(),
                ));
            }
            Some(RequestType::SetMaxConnectionsPerIp(limit)) => {
                let mut sessions = self.sessions.borrow_mut();
                let previous = sessions.max_connections_per_ip;
                sessions.max_connections_per_ip = *limit;
                // The counters stay whatever the limit: a cluster with a limit of
                // its own still reads them, and each session gives its slot back
                // when it closes.
                info!(
                    "{} updated global max_connections_per_ip from {} to {}",
                    message.id, previous, limit
                );
                push_queue(WorkerResponse::ok(message.id));
                return;
            }
            Some(RequestType::QueryMaxConnectionsPerIp(_)) => {
                let limit = self.sessions.borrow().max_connections_per_ip;
                push_queue(WorkerResponse::ok_with_content(
                    message.id,
                    ContentType::MaxConnectionsPerIpLimit(
                        sozu_command::proto::command::MaxConnectionsPerIpLimit { limit },
                    )
                    .into(),
                ));
                return;
            }
            Some(RequestType::SetMaxConnectionsPerSubnet(limit)) => {
                let mut sessions = self.sessions.borrow_mut();
                let previous = sessions.max_connections_per_subnet;
                sessions.max_connections_per_subnet = *limit;
                // The counters stay, for the same reasons as those of the per-IP limit.
                info!(
                    "{} updated global max_connections_per_subnet from {} to {}",
                    message.id, previous, limit
                );
                push_queue(WorkerResponse::ok(message.id));
                return;
            }
            Some(RequestType::SetMaxConnectionAttempts(attempts)) => {
                if let Err(reason) =
                    sozu_command::config::validate_max_connection_attempts(*attempts)
                {
                    push_queue(WorkerResponse::error(message.id, reason));
                    return;
                }
                let mut sessions = self.sessions.borrow_mut();
                let previous = sessions.max_connection_attempts;
                sessions.max_connection_attempts = *attempts;
                info!(
                    "{} updated global max_connection_attempts from {} to {}",
                    message.id, previous, attempts
                );
                push_queue(WorkerResponse::ok(message.id));
                return;
            }
            Some(RequestType::CloseSessions(request)) => {
                let target = SessionTarget::from(request);
                let closed = self.close_sessions(&target);
                info!(
                    "{} CloseSessions on {:?}: {} sessions closed, {} draining",
                    message.id, target, closed.closed, closed.draining
                );
                push_queue(WorkerResponse::ok_with_content(
                    message.id,
                    ContentType::ClosedSessions(closed).into(),
                ));
                return;
            }
            Some(RequestType::QueryMaxConnectionsPerSubnet(_)) => {
                let sessions = self.sessions.borrow();
                let limit = sessions.max_connections_per_subnet;
                // The prefixes ride along because they are boot-time
                // only: this reply is the sole runtime surface that can
                // tell an operator what the live cap is a cap ON.
                let ipv4_prefix = sessions.subnet_ipv4_prefix;
                let ipv6_prefix = sessions.subnet_ipv6_prefix;
                drop(sessions);
                push_queue(WorkerResponse::ok_with_content(
                    message.id,
                    ContentType::MaxConnectionsPerSubnetLimit(
                        sozu_command::proto::command::MaxConnectionsPerSubnetLimit {
                            limit,
                            ipv4_prefix,
                            ipv6_prefix,
                        },
                    )
                    .into(),
                ));
                return;
            }
            Some(RequestType::QueryClustersByDomain(domain)) => {
                let cluster_ids = self
                    .config_state
                    .get_cluster_ids_by_domain(domain.hostname.clone(), domain.path.clone());
                let vec = cluster_ids
                    .iter()
                    .filter_map(|cluster_id| self.config_state.cluster_state(cluster_id))
                    .collect();

                push_queue(WorkerResponse::ok_with_content(
                    message.id.clone(),
                    ContentType::Clusters(ClusterInformations { vec }).into(),
                ));
                return;
            }
            // A filter carrying a fingerprint is answered from this worker's
            // own `ConfigState` rather than from its resolver. Note that
            // `get_certificates` tests its domain arm FIRST, so a request
            // carrying BOTH filters is answered by exact SAN equality on the
            // domain and the fingerprint is ignored — the one path where
            // `--domain` is not the trie lookup `query_certificate_for_domain`
            // and `bin`'s `certificates_serving_domain` both perform
            // (sozu#1383). `QueryCertificatesFilters` documents that the two
            // filters do not compound; `doc/configure_cli.md` says to pass one
            // at a time.
            Some(RequestType::QueryCertificatesFromWorkers(filters))
                if filters.fingerprint.is_some() =>
            {
                let certs = self.config_state.get_certificates(filters.clone());
                let response = if !certs.is_empty() {
                    WorkerResponse::ok_with_content(
                        message.id.clone(),
                        ContentType::CertificatesWithFingerprints(CertificatesWithFingerprints {
                            certs,
                            by_address: Vec::new(),
                        })
                        .into(),
                    )
                } else {
                    worker_response_error(
                        message.id.clone(),
                        "Could not find certificate for this fingerprint",
                    )
                };
                push_queue(response);
                return;
            }
            // if all certificates are queried, or filtered by domain name,
            // the request will be handled by the https proxy
            _other_request => {}
        }
        self.notify_proxys(message);
    }

    pub fn notify_proxys(&mut self, request: WorkerRequest) {
        // Dispatch errors only propagate during initial replay.
        let _ = self.notify_proxys_inner(request, false);
    }

    fn notify_proxys_inner(
        &mut self,
        mut request: WorkerRequest,
        initial_replay: bool,
    ) -> Result<(), ServerError> {
        if matches!(
            request.content.request_type.as_ref(),
            Some(
                RequestType::AddHttpListener(_)
                    | RequestType::AddHttpsListener(_)
                    | RequestType::AddHttpsListenerWithClientAuth(_)
                    | RequestType::AddTcpListener(_)
                    | RequestType::AddUdpListener(_)
                    | RequestType::RemoveListener(_)
                    | RequestType::ActivateListener(_)
                    | RequestType::DeactivateListener(_)
                    | RequestType::SoftStop(_)
            )
        ) {
            // An order is enough to make an already split snapshot stale: a
            // refused or idempotent order is cheap to recover from with a new
            // prepare, while retaining a transfer across a descriptor reuse
            // would create an undetectable same-key/same-fd ABA at commit.
            self.cancel_listener_handoff("listener mutation order");
        }

        // The public protected verb carries the clear values to the main
        // process only. A worker never applies it as one step: the main
        // process drives the prepare, commit, abort and release orders below.
        if matches!(
            request.content.request_type,
            Some(RequestType::SetProtectedHealthCheck(_))
        ) {
            push_queue(worker_response_error(
                request.id,
                "SetProtectedHealthCheck is not a worker order",
            ));
            return Ok(());
        }
        if let Some(request_type) = request.content.request_type.as_mut()
            && let Some(response) = self.handle_protected_health_check(&request.id, request_type)
        {
            push_queue(response);
            return Ok(());
        }

        // A health check `port` and a `unix_path` backend never share a
        // cluster. The state refuses the pair, but a refusal other than
        // `ClusterNotFound` does not stop the worker below, so ask first and
        // leave the state, the `BackendMap` and the `HealthChecker` as they
        // are.
        if let Some(reason) = request
            .content
            .request_type
            .as_ref()
            .and_then(|request_type| {
                self.config_state
                    .health_check_port_unix_conflict(request_type)
            })
        {
            push_queue(worker_response_error(request.id, reason));
            return Ok(());
        }

        // Read before the dispatch below: `ConfigState::remove_cluster`
        // (`crates/command/src/state.rs`) removes these objects from the state, and
        // the `RemoveCluster` arm removes them from the proxies.
        let cluster_objects = match &request.content.request_type {
            Some(RequestType::RemoveCluster(cluster_id)) => {
                self.config_state.cluster_removal_requests(cluster_id)
            }
            _ => Vec::new(),
        };

        // Snapshot a compensating request before dispatch: removal requests
        // carry only an identity selector, while the stored frontend carries
        // the metadata an exact re-add needs.
        let rollback_candidate = request
            .content
            .request_type
            .as_ref()
            .and_then(|request_type| self.config_state.undo_for(request_type));
        let mut rollback = None;
        if let Err(e) = self.config_state.dispatch(&request.content) {
            if initial_replay {
                return Err(ServerError::InitialStateReplay {
                    request_id: request.id,
                    message: e.to_string(),
                });
            }
            if self
                .config_state
                .removed_with_its_cluster(&request.content, &e)
            {
                // The object went with its cluster (`RemoveCluster` cascades),
                // for instance when a main process that predates the cascade
                // follows its `RemoveCluster` with the removal of each object.
                // There is nothing left to remove: answer ok rather than fail
                // on a missing route.
                debug!("{} already removed with its cluster: {}", request.id, e);
                push_queue(WorkerResponse::ok(request.id));
                return Ok(());
            }
            if is_frontend_removal(&request.content)
                && matches!(e, StateError::NotFound { .. } | StateError::NoChange)
            {
                // The state holds no frontend of the named cluster under
                // this identity: `NotFound` when it holds none of that
                // cluster at all (or the route key is another cluster's),
                // `NoChange` when the TCP or UDP frontends it holds for that
                // cluster do not include this one. The proxies look a
                // frontend up by address, hostname and path, or by listener,
                // whatever cluster owns it: applying the removal to them
                // could evict another cluster's route or listener mapping.
                // Refuse it without touching them.
                push_queue(WorkerResponse::error(
                    request.id,
                    format!("Could not execute order on config state: {e}"),
                ));
                return Ok(());
            }
            if is_refused_addition(&request.content, &e) {
                push_queue(WorkerResponse::error(
                    request.id,
                    format!("Could not execute order on config state: {e}"),
                ));
                return Ok(());
            }
            if matches!(
                request.content.request_type,
                Some(
                    RequestType::ReplaceHttpFrontend(_)
                        | RequestType::ReplaceHttpFrontendWithWeightedClusters(_)
                        | RequestType::ReplaceHttpsFrontend(_)
                        | RequestType::ReplaceHttpsFrontendWithWeightedClusters(_)
                )
            ) {
                // The proxies look the rule up by its route alone: they would
                // replace the one of another cluster, and no undo would follow.
                push_queue(WorkerResponse::error(
                    request.id,
                    format!("Could not execute order on config state: {e}"),
                ));
                return Ok(());
            }
            if matches!(e, StateError::ClusterSharesFrontends { .. }) {
                // Frontends still give this cluster a share of their requests: it
                // stays, in the proxies as in the state (sozu-proxy/sozu#2009).
                push_queue(WorkerResponse::error(
                    request.id,
                    format!("Could not execute order on config state: {e}"),
                ));
                return Ok(());
            }
            if matches!(e, StateError::ClusterNotFound { .. }) {
                // A backend belongs to its cluster
                // (`ConfigState::add_backend`, `crates/command/src/state.rs`): the
                // state refused one of a cluster it does not hold, never
                // added or already removed. Refuse it without adding it to
                // the `BackendMap`, where it would outlive its cluster.
                push_queue(WorkerResponse::error(
                    request.id,
                    format!("Could not execute order on config state: {e}"),
                ));
                return Ok(());
            }
            error!("Could not execute order on config state: {}", e);
        } else {
            // The frontends and the certificates of a listener that was removed are in the
            // state only, until it comes back: the order is over. Sent to the proxies, it
            // would fail on the listener they do not have, the main process would take it
            // back, and nothing could remove them.
            if let Some(request_type) = &request.content.request_type
                && self
                    .config_state
                    .changes_what_waits_for_its_listener(request_type)
            {
                debug!("{} changes what waits for its listener", request.id);
                push_queue(WorkerResponse::ok(request.id));
                return Ok(());
            }
            rollback = rollback_candidate;
        }

        // The main process keeps the frontends and the certificates of a listener that
        // was removed. This worker holds them like the others, until it comes back.
        if initial_replay
            && let Some(request_type) = &request.content.request_type
            && self.config_state.waits_for_its_listener(request_type)
        {
            debug!("{} waits for its listener", request.id);
            return Ok(());
        }

        let req_id = request.id.clone();

        match request.content.request_type {
            Some(RequestType::AddCluster(ref cluster)) => {
                // Mirror the master-side ConfigState::add_cluster check so
                // off-channel paths (TOML reload, SaveState/LoadState, direct
                // API) that smuggle a malformed `cluster.health_check` cannot
                // arm the worker's BackendList::set_health_check_config with
                // a CRLF/NUL/C0 URI or zero thresholds. The SetHealthCheck
                // handler below already runs the same validation; this is the
                // AddCluster mirror.
                if let Some(hc) = cluster.health_check.as_ref()
                    && let Err(reason) = sozu_command::config::validate_health_check_config(hc)
                {
                    push_queue(worker_response_error(req_id, reason));
                    return Ok(());
                }
                // Same mirror for the shuffle-sharding knobs (#524): a worker
                // never arms a shard the master would have refused.
                if let Err(reason) = sozu_command::config::validate_shuffle_sharding(
                    cluster.shard_percent,
                    cluster.shard_min_backends,
                    cluster.shard_mode,
                ) {
                    push_queue(worker_response_error(req_id, reason));
                    return Ok(());
                }
                if let Some(Err(reason)) = cluster
                    .max_connection_attempts
                    .map(sozu_command::config::validate_max_connection_attempts)
                {
                    push_queue(worker_response_error(req_id, reason));
                    return Ok(());
                }
                // And for passive failure detection (#1985): an out-of-range
                // `error_limit`, an unknown enum value, or `mark_down`
                // without the health check that alone reinstates a marked
                // backend.
                if let Err(reason) = sozu_command::config::validate_passive_detection(
                    cluster.error_limit,
                    cluster.on_error,
                    cluster.observe,
                    cluster.health_check.is_some(),
                ) {
                    push_queue(worker_response_error(req_id, reason));
                    return Ok(());
                }
                self.protected_health_check
                    .forget_cluster(&cluster.cluster_id);
                self.add_cluster(cluster);
                // An upsert without a health check clears it like
                // `RemoveHealthCheck`: `add_cluster` already reset the
                // backends, drop the probes still in flight too (#1811).
                if cluster.health_check.is_none() {
                    self.health_checker.remove_cluster(&cluster.cluster_id);
                }
                // Re-arm the metric drain tombstone in case this cluster id
                // was previously removed — without this the drain would
                // continue dropping every emission for the resurrected
                // cluster. Idempotent on a fresh id.
                METRICS.with(|metrics| {
                    (*metrics.borrow_mut()).add_cluster(&cluster.cluster_id);
                });
                //not returning because the message must still be handled by each proxy
            }
            Some(RequestType::RemoveCluster(ref cluster_id)) => {
                self.protected_health_check.forget_cluster(cluster_id);
                self.remove_cluster_objects(&req_id, cluster_id, cluster_objects);
                self.remove_health_check_state(cluster_id);
                METRICS.with(|metrics| {
                    (*metrics.borrow_mut()).remove_cluster(cluster_id);
                });
                //not returning because the message must still be handled by each proxy
            }
            Some(RequestType::SetHealthCheck(ref set)) => {
                if let Err(reason) = sozu_command::config::validate_health_check_config(&set.config)
                {
                    push_queue(worker_response_error(req_id, reason));
                    return Ok(());
                }
                self.protected_health_check.forget_cluster(&set.cluster_id);
                self.backends
                    .borrow_mut()
                    .set_health_check_config(&set.cluster_id, Some(set.config.to_owned()));
                push_queue(WorkerResponse::ok(req_id));
                return Ok(());
            }
            Some(RequestType::RemoveHealthCheck(ref cluster_id)) => {
                self.remove_health_check_state(cluster_id);
                push_queue(WorkerResponse::ok(req_id));
                return Ok(());
            }
            Some(RequestType::AddBackend(ref backend))
            | Some(RequestType::AddUnixBackend(ref backend)) => {
                push_queue(self.add_backend(&req_id, backend));
                return Ok(());
            }
            Some(RequestType::RemoveBackend(ref remove_backend)) => {
                push_queue(self.remove_backend(&req_id, remove_backend));
                return Ok(());
            }
            _ => {}
        };

        let proxy_destinations = request.content.get_destinations();
        let mut notify_response = None;
        if proxy_destinations.to_http_proxy {
            notify_response = Some(self.http.borrow_mut().notify(request.clone()));
        }
        if proxy_destinations.to_https_proxy {
            let http_proxy_response = self.https.borrow_mut().notify(request.clone());
            if http_proxy_response.is_failure() || notify_response.is_none() {
                notify_response = Some(http_proxy_response);
            }
        }
        if proxy_destinations.to_tcp_proxy {
            let tcp_proxy_response = self.tcp.borrow_mut().notify(request.clone());
            if tcp_proxy_response.is_failure() || notify_response.is_none() {
                notify_response = Some(tcp_proxy_response);
            }
        }
        if proxy_destinations.to_udp_proxy {
            let udp_proxy_response = self.udp.borrow_mut().notify(request.clone());
            if udp_proxy_response.is_failure() || notify_response.is_none() {
                notify_response = Some(udp_proxy_response);
            }
        }
        if let Some(response) = notify_response {
            self.finish_proxy_order(&mut rollback, response);
        }

        match request.content.request_type {
            // special case for adding listeners, because we need to register a listener
            Some(RequestType::AddHttpListener(listener)) => {
                let response = self.notify_add_http_listener(&req_id, listener);
                self.finish_proxy_order(&mut rollback, response);
            }
            Some(
                RequestType::AddHttpsListener(listener)
                | RequestType::AddHttpsListenerWithClientAuth(listener),
            ) => {
                let response = self.notify_add_https_listener(&req_id, listener);
                self.finish_proxy_order(&mut rollback, response);
            }
            Some(RequestType::AddTcpListener(listener)) => {
                let response = self.notify_add_tcp_listener(&req_id, listener);
                self.finish_proxy_order(&mut rollback, response);
            }
            Some(RequestType::AddUdpListener(listener)) => {
                let response = self.notify_add_udp_listener(&req_id, listener);
                self.finish_proxy_order(&mut rollback, response);
            }
            Some(RequestType::UpdateHttpListener(patch)) => {
                let response = self.notify_update_http_listener(&req_id, patch);
                self.finish_proxy_order(&mut rollback, response);
            }
            Some(
                RequestType::UpdateHttpsListener(patch)
                | RequestType::UpdateHttpsListenerWithClientAuth(patch),
            ) => {
                let response = self.notify_update_https_listener(&req_id, patch);
                self.finish_proxy_order(&mut rollback, response);
            }
            Some(RequestType::UpdateTcpListener(patch)) => {
                let response = self.notify_update_tcp_listener(&req_id, patch);
                self.finish_proxy_order(&mut rollback, response);
            }
            Some(RequestType::UpdateUdpListener(patch)) => {
                let response = self.notify_update_udp_listener(&req_id, patch);
                self.finish_proxy_order(&mut rollback, response);
            }
            Some(RequestType::RemoveListener(ref remove)) => {
                debug!("{} remove {:?} listener {:?}", req_id, remove.proxy, remove);
                let listener_type = ListenerType::try_from(remove.proxy);
                // `RemoveListener` is the sole release point of the slab slot
                // `AddListener` reserved (see `reserve_listen_token`): no
                // proxy's `remove_listener` touches the session slab, so
                // without this the slot leaks one slab key per add/remove
                // cycle. Read the token BEFORE the proxy drops the listener
                // that holds it.
                //
                // `base_sessions_count` counts those reserved slots, so it is
                // lowered only where a slot is released, below. An address the
                // proxy does not hold has no slot to release: a listener this
                // worker refused to add, or one it removed already. Lowering
                // the count for it would put the count under the slots still in
                // the slab, and the soft-stop exit test
                // (`slab.len() <= base_sessions_count`) could never hold again.
                let address = remove.listener_key();
                let listen_token = listener_type
                    .ok()
                    .and_then(|proxy| self.listener_token(proxy, &address));
                let response = match listener_type {
                    Ok(ListenerType::Http) => self.http.borrow_mut().notify(request),
                    Ok(ListenerType::Https) => self.https.borrow_mut().notify(request),
                    Ok(ListenerType::Tcp) => self.tcp.borrow_mut().notify(request),
                    Ok(ListenerType::Udp) => self.udp.borrow_mut().notify(request),
                    Err(_) => WorkerResponse::error(req_id, "Wrong variant ListenerType"),
                };
                if let Some(token) = listen_token {
                    // A listener held by a proxy was counted when it was
                    // added, so the count is at least 1 — the subtraction
                    // cannot underflow.
                    debug_assert!(
                        self.base_sessions_count > 0,
                        "releasing a listener slot with base_sessions_count == 0 would underflow"
                    );
                    self.sessions.borrow_mut().remove_listener_slot(token);
                    self.base_sessions_count -= 1;
                    // Same rule as the deactivate arms: a listen token with no
                    // slab slot must not stay queued for a deferred accept, and
                    // neither must the connections that the listener accepted.
                    self.admission.listener_removed(ListenToken(token.0));
                    info!("released listen token {:?}", token);
                }
                self.finish_proxy_order(&mut rollback, response);
            }
            Some(RequestType::ActivateListener(ref activate)) => {
                let response = self.notify_activate_listener(&req_id, activate);
                self.finish_proxy_order(&mut rollback, response);
            }
            Some(RequestType::DeactivateListener(ref deactivate)) => {
                let response = self.notify_deactivate_listener(&req_id, deactivate);
                self.finish_proxy_order(&mut rollback, response);
            }
            _other_request => {}
        };
        Ok(())
    }

    /// Queue a proxy response and restore the worker's persisted view when a
    /// single-plane runtime order was refused after `ConfigState::dispatch`.
    fn finish_proxy_order(&mut self, rollback: &mut Option<Undo>, response: WorkerResponse) {
        if response.is_failure()
            && let Some(rollback) = rollback.take()
        {
            debug_assert!(
                rollback.request.request_type.is_some(),
                "a ConfigState rollback must carry one request"
            );
            if let Err(error) = self.config_state.undo(&rollback) {
                error!(
                    "Could not roll back worker config state after a proxy refused an order: {}",
                    error
                );
            }
            debug_assert!(
                rollback.request.request_type.is_some(),
                "dispatching a rollback must not consume its request type"
            );
        }

        push_queue(response);
    }

    fn add_cluster(&mut self, cluster: &Cluster) {
        let mut backends = self.backends.borrow_mut();
        backends.set_load_balancing_policy_for_cluster(
            &cluster.cluster_id,
            LoadBalancingAlgorithms::try_from(cluster.load_balancing).unwrap_or_default(),
            cluster
                .load_metric
                .and_then(|n| LoadMetric::try_from(n).ok()),
        );
        backends.set_shuffle_sharding_for_cluster(
            &cluster.cluster_id,
            ShuffleSharding::from_cluster(
                cluster.shard_percent,
                cluster.shard_min_backends,
                cluster.shard_mode,
            ),
        );
        // Every `AddCluster` sets it, so an upsert that drops `fail_open`
        // restores the default, and the state a new worker replays carries
        // it like any other cluster field (sozu-proxy/sozu#1986). A UDP
        // cluster reaches the same `BackendList` through
        // `BackendSource for BackendMap`, which is how the legacy
        // `udp.health.fail_open` the helper falls back on takes effect.
        backends.set_fail_open_for_cluster(&cluster.cluster_id, cluster.effective_fail_open());
        // Every `AddCluster` sets it, so an upsert without the field puts the
        // cluster's backends back to unlimited, as it resets the policy and
        // the sharding above (sozu-proxy/sozu#1984).
        backends.set_max_connections_per_backend_for_cluster(
            &cluster.cluster_id,
            cluster.max_connections_per_backend,
        );
        // The health of a UDP cluster usually lives in `udp.health` alone. It
        // may carry a `health_check` too; without one, every `AddCluster` it
        // receives clears the HTTP/TCP health check, and clearing it resets the
        // backends its probes marked DOWN, since no probe would ever mark them
        // UP again (#1811). That premise fails for a cluster whose UDP prober is
        // armed: the prober
        // keeps running across the upsert (`UdpProxy::apply_cluster` in
        // `crates/proto/src/udp.rs`) and writes the same `Backend.health`. Record it
        // first, so that the reset leaves that state, and its rise/fall
        // hysteresis, to the prober.
        backends.set_udp_health_prober(
            &cluster.cluster_id,
            crate::udp::udp_health_settings(cluster).is_some(),
        );
        // Before the health check: a cluster leaving `on_error = mark_down`
        // releases its marks here, and the health-check reset below then
        // finds none to release.
        backends.set_passive_detection_for_cluster(
            &cluster.cluster_id,
            PassiveDetection::from_cluster(cluster.error_limit, cluster.on_error, cluster.observe),
        );
        backends.set_health_check_config(&cluster.cluster_id, cluster.health_check.to_owned());
        backends.set_cluster_http2(&cluster.cluster_id, cluster.http2.unwrap_or(false));
        drop(backends);
        self.settle_idle_backends(&cluster.cluster_id, &[]);
    }

    fn add_backend(&mut self, req_id: &str, add_backend: &AddBackend) -> WorkerResponse {
        if let Some(Err(reason)) = add_backend
            .unix_path
            .as_deref()
            .map(sozu_command::config::parse_backend_unix_path)
        {
            return WorkerResponse::error(req_id, format!("invalid unix_path: {reason}"));
        }
        let new_backend = Backend::new(
            &add_backend.backend_id,
            add_backend.address.into(),
            add_backend.sticky_id.clone(),
            add_backend.load_balancing_parameters,
            add_backend.backup,
        )
        .with_unix_path(add_backend.unix_path.clone())
        .with_max_connections(add_backend.max_connections);
        self.backends
            .borrow_mut()
            .add_backend(&add_backend.cluster_id, new_backend);
        self.settle_idle_backends(&add_backend.cluster_id, &[]);

        WorkerResponse::ok(req_id)
    }

    /// Have the connections at rest follow an order that was applied to the `BackendMap`:
    /// a backend of `cluster_id` may have fewer connections than before, or be dialed
    /// another way, and those of `removed` may have none at rest
    /// ([`IdleBackends::settle`]).
    fn settle_idle_backends(&self, cluster_id: &str, removed: &[Rc<RefCell<Backend>>]) {
        // The orders of a reload come by the thousand, to a pool that may be empty.
        if self.idle_backends.borrow().is_empty() {
            return;
        }
        let backends = self.backends.borrow();
        let mut idle_backends = self.idle_backends.borrow_mut();
        for backend in removed {
            debug_assert!(
                backend.borrow().status != BackendStatus::Normal,
                "a removed backend takes no request"
            );
            idle_backends.settle(backend, None);
        }
        let Some(cluster) = backends.backends.get(cluster_id) else {
            return;
        };
        let default = cluster.max_connections_per_backend();
        for backend in &cluster.backends {
            let limit = backend.borrow().connection_limit(default);
            idle_backends.settle(backend, limit);
        }
    }

    /// Remove from the proxies and the `BackendMap` the frontends and backends
    /// of a cluster being removed, `requests` being the removal orders
    /// `ConfigState::cluster_removal_requests` (`crates/command/src/state.rs`)
    /// returned for it. Each object goes through the removal its own order
    /// takes, so the router, the tags, the TCP and UDP listener to cluster
    /// mappings and the per-backend metrics are cleaned the same way.
    ///
    /// A session already established keeps the backend connection it holds
    /// and drains on it; only new requests and connections stop routing. A
    /// failure is logged and does not stop the others: the `RemoveCluster`
    /// answer stays the single response the main process waits for.
    fn remove_cluster_objects(&mut self, req_id: &str, cluster_id: &str, requests: Vec<Request>) {
        for request in requests {
            let result = match request.request_type {
                Some(
                    RequestType::RemoveHttpFrontend(front)
                    | RequestType::RemoveHttpFrontendWithHeaderPredicates(front),
                ) => self.http.borrow_mut().remove_http_frontend(front),
                Some(
                    RequestType::RemoveHttpsFrontend(front)
                    | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front),
                ) => self
                    .https
                    .borrow_mut()
                    .remove_https_frontend(front)
                    .map(|_| ()),
                Some(RequestType::RemoveTcpFrontend(front)) => {
                    self.tcp.borrow_mut().remove_tcp_front(front)
                }
                Some(RequestType::RemoveUdpFrontend(front)) => {
                    self.udp.borrow_mut().remove_udp_front(front)
                }
                Some(RequestType::RemoveBackend(backend)) => {
                    let response = self.remove_backend(req_id, &backend);
                    debug_assert_eq!(
                        response.status,
                        ResponseStatus::Ok as i32,
                        "Server::remove_backend always answers ok"
                    );
                    Ok(())
                }
                other => {
                    debug_assert!(
                        false,
                        "cluster_removal_requests only returns frontend and backend removals, got {other:?}"
                    );
                    Ok(())
                }
            };
            if let Err(error) = result {
                warn!(
                    "{} removing cluster {}: could not remove one of its objects: {}",
                    req_id, cluster_id, error
                );
            }
        }
        // Those that the state did not have.
        let left = match self.backends.borrow().backends.get(cluster_id) {
            Some(cluster) => cluster.backends.to_owned(),
            None => Vec::new(),
        };
        self.backends.borrow_mut().remove_cluster(cluster_id);
        self.settle_idle_backends(cluster_id, &left);
        debug_assert!(
            !self.backends.borrow().backends.contains_key(cluster_id),
            "a removed cluster must leave no backend list behind"
        );
    }

    /// Answer a protected health-check order
    /// ([`HealthChecker::handle_protected_order`]).
    ///
    /// Both entry points of a protected order go through here: the blocking
    /// handshake of `await_initial_status`, where no probe can exist yet, and
    /// `notify_proxys`.
    fn handle_protected_health_check(
        &mut self,
        request_id: &str,
        request_type: &mut RequestType,
    ) -> Option<WorkerResponse> {
        self.health_checker.handle_protected_order(
            request_id,
            request_type,
            &mut self.protected_health_check,
            &mut self.config_state,
            &mut self.backends.borrow_mut(),
        )
    }

    /// Stop health checking `cluster_id` ([`HealthChecker::stop_checking`]).
    fn remove_health_check_state(&mut self, cluster_id: &str) {
        self.health_checker.stop_checking(
            cluster_id,
            &mut self.protected_health_check,
            &mut self.backends.borrow_mut(),
        );
    }

    fn remove_backend(&mut self, req_id: &str, backend: &RemoveBackend) -> WorkerResponse {
        let address = backend.address.into();
        // Runtime removal keys on `(backend_id, address)`, as `ConfigState`
        // does: another id at the same address stays (#1821). The metrics
        // layer is id-keyed, so one row aggregates every entry carrying the
        // id: it is dropped only once no entry of that id remains at any
        // address, and is still tidied when the backend was already gone,
        // clearing any orphan row.
        let (removed, id_still_live) = {
            let mut backends = self.backends.borrow_mut();
            let removed = backends.find_backend(&backend.cluster_id, &backend.backend_id, &address);
            backends.remove_backend(&backend.cluster_id, &backend.backend_id, &address);
            let id_still_live = backends.has_backend_id(&backend.cluster_id, &backend.backend_id);
            (removed, id_still_live)
        };
        // Before its metrics go: the connections at rest are counted there until they
        // close. The backend goes too, unless a session holds it, and says so.
        self.settle_idle_backends(&backend.cluster_id, removed.as_slice());
        drop(removed);
        if !id_still_live {
            METRICS.with(|metrics| {
                (*metrics.borrow_mut()).remove_backend(&backend.cluster_id, &backend.backend_id);
            });
        }

        WorkerResponse::ok(req_id)
    }

    fn notify_add_http_listener(
        &mut self,
        req_id: &str,
        listener: HttpListenerConfig,
    ) -> WorkerResponse {
        debug!("{} add http listener {:?}", req_id, listener);

        let address: SocketAddr = listener.address.into();
        // In the order the router got them, not in route-key order: which
        // `PRE` or `POST` rule of the address, which of two overlapping regex
        // hostnames, and which path rule of a hostname, answers depends on it.
        let retained_frontends = self
            .config_state
            .http_fronts_in_replay_order(Some(address))
            .cloned()
            .map(Into::into)
            .collect();

        // A listener slot is not charged to the accept gate, so connection load
        // never refuses a listener (`SessionManager::add_listener_slot`).
        let added = self
            .sessions
            .borrow_mut()
            .add_listener_slot(Protocol::HTTPListen, |token| {
                self.http.borrow_mut().add_listener_with_retained_frontends(
                    listener,
                    token,
                    retained_frontends,
                )
            });
        match added {
            Ok(_token) => {
                self.base_sessions_count += 1;
                WorkerResponse::ok(req_id)
            }
            Err(e) => worker_response_error(req_id, format!("Could not add HTTP listener: {e}")),
        }
    }

    fn notify_add_https_listener(
        &mut self,
        req_id: &str,
        listener: HttpsListenerConfig,
    ) -> WorkerResponse {
        debug!("{} add https listener {:?}", req_id, listener);

        let wire_address = listener.address;
        let address: SocketAddr = wire_address.into();
        // In the order the router got them, as in `Worker::notify_add_http_listener`.
        let retained_frontends = self
            .config_state
            .https_fronts_in_replay_order(Some(address))
            .cloned()
            .map(Into::into)
            .collect();
        let retained_certificates = self
            .config_state
            .certificate_add_requests_for_address(address);

        // A listener slot is not charged to the accept gate, so connection load
        // never refuses a listener (`SessionManager::add_listener_slot`).
        let added = self
            .sessions
            .borrow_mut()
            .add_listener_slot(Protocol::HTTPSListen, |token| {
                self.https.borrow_mut().add_listener_with_retained_state(
                    listener,
                    token,
                    retained_frontends,
                    retained_certificates,
                )
            });
        match added {
            Ok(_token) => {
                self.base_sessions_count += 1;
                self.prepare_default_certificates();
                WorkerResponse::ok(req_id)
            }
            Err(e) => worker_response_error(req_id, format!("Could not add HTTPS listener: {e}")),
        }
    }

    /// Have the runtime generate the certificates of a client that asks for a name no
    /// certificate covers, beside the event loop, once this worker has an HTTPS listener.
    ///
    /// They belong to the process, and generating them again does nothing: it is asked
    /// once, or again with the next listener if the runtime could not. Without them, such a
    /// client gets the ECDSA one, generated when the first one asks, and never the RSA one.
    fn prepare_default_certificates(&mut self) {
        if self.default_certificates_prepared {
            return;
        }
        let generation = R::run_aside("default-certs", || {
            crate::tls::prepare_default_certificate();
        });
        match generation {
            Ok(()) => self.default_certificates_prepared = true,
            Err(error) => error!(
                "could not start generating the default certificates, a name no certificate covers will fail its handshake if it needs an RSA one: {}",
                error
            ),
        }
    }

    fn notify_add_tcp_listener(
        &mut self,
        req_id: &str,
        listener: CommandTcpListener,
    ) -> WorkerResponse {
        debug!("{} add tcp listener {:?}", req_id, listener);

        let address: SocketAddr = listener.address.into();
        let retained_frontends = self
            .config_state
            .tcp_fronts
            .values()
            .flatten()
            .filter(|frontend| frontend.address == address)
            .cloned()
            .map(Into::into)
            .collect();

        // A listener slot is not charged to the accept gate, so connection load
        // never refuses a listener (`SessionManager::add_listener_slot`).
        let added = self
            .sessions
            .borrow_mut()
            .add_listener_slot(Protocol::TCPListen, |token| {
                self.tcp.borrow_mut().add_listener_with_retained_frontends(
                    listener,
                    token,
                    retained_frontends,
                )
            });
        match added {
            Ok(_token) => {
                self.base_sessions_count += 1;
                WorkerResponse::ok(req_id)
            }
            Err(e) => worker_response_error(req_id, format!("Could not add TCP listener: {e}")),
        }
    }

    fn notify_add_udp_listener(
        &mut self,
        req_id: &str,
        listener: CommandUdpListener,
    ) -> WorkerResponse {
        debug!("{} add udp listener {:?}", req_id, listener);

        let address: SocketAddr = listener.address.into();
        let retained_frontends = self
            .config_state
            .udp_fronts
            .values()
            .flatten()
            .filter(|frontend| frontend.address == address)
            .cloned()
            .map(Into::into)
            .collect();

        // A listener slot is not charged to the accept gate, so connection load
        // never refuses a listener (`SessionManager::add_listener_slot`).
        let added = self
            .sessions
            .borrow_mut()
            .add_listener_slot(Protocol::UDPListen, |token| {
                self.udp.borrow_mut().add_listener_with_retained_frontends(
                    listener,
                    token,
                    retained_frontends,
                )
            });
        match added {
            Ok(_token) => {
                self.base_sessions_count += 1;
                WorkerResponse::ok(req_id)
            }
            Err(e) => worker_response_error(req_id, format!("Could not add UDP listener: {e}")),
        }
    }

    fn notify_update_udp_listener(
        &mut self,
        req_id: &str,
        patch: UpdateUdpListenerConfig,
    ) -> WorkerResponse {
        debug!("{} update udp listener {:?}", req_id, patch.address);
        match self.udp.borrow_mut().update_listener(patch) {
            Ok(()) => WorkerResponse::ok(req_id),
            Err(e) => worker_response_error(req_id, format!("Could not update UDP listener: {e}")),
        }
    }

    fn notify_update_http_listener(
        &mut self,
        req_id: &str,
        patch: UpdateHttpListenerConfig,
    ) -> WorkerResponse {
        debug!("{} update http listener {:?}", req_id, patch.address);
        match self.http.borrow_mut().update_listener(patch) {
            Ok(()) => WorkerResponse::ok(req_id),
            Err(e) => worker_response_error(req_id, format!("Could not update HTTP listener: {e}")),
        }
    }

    fn notify_update_https_listener(
        &mut self,
        req_id: &str,
        patch: UpdateHttpsListenerConfig,
    ) -> WorkerResponse {
        debug!("{} update https listener {:?}", req_id, patch.address);
        match self.https.borrow_mut().update_listener(patch) {
            Ok(()) => WorkerResponse::ok(req_id),
            Err(e) => {
                worker_response_error(req_id, format!("Could not update HTTPS listener: {e}"))
            }
        }
    }

    fn notify_update_tcp_listener(
        &mut self,
        req_id: &str,
        patch: UpdateTcpListenerConfig,
    ) -> WorkerResponse {
        debug!("{} update tcp listener {:?}", req_id, patch.address);
        match self.tcp.borrow_mut().update_listener(patch) {
            Ok(()) => WorkerResponse::ok(req_id),
            Err(e) => worker_response_error(req_id, format!("Could not update TCP listener: {e}")),
        }
    }

    /// Re-arm a deactivated listener's slab slot with the inert
    /// [`ListenSession`] placeholder that `AddListener` first installed there.
    ///
    /// DESIGN (2026-09-18) — a listener owns exactly one slab slot for its
    /// whole `AddListener` -> `RemoveListener` lifetime, activated or not.
    /// The alternative was to stop retaining the token across a deactivate and
    /// allocate a fresh slab key on every activate; it was rejected because
    /// the token is the *identity* of a listener in all four proxies — their
    /// `listeners` maps (plus UDP's `managers`, `cluster_for_listener` and
    /// `listener_sessions`) are keyed by it, `give_back_listener` hands the
    /// same token back and `activate_listener` returns it again — so a fresh key
    /// would mean rekeying five maps across four proxies on every activate,
    /// far more machinery than the defect warrants.
    ///
    /// Reserving the slot is what makes the retained token honest, and it
    /// closes both halves of the defect at once:
    ///
    /// * the slot is never vacant, so `Worker::ready` keeps dispatching the
    ///   listen token after a deactivate/activate cycle. Freeing it left the
    ///   socket re-registered under a token with no slab entry — `ready()`
    ///   silently drops the event, and the reactivated listener was deaf
    ///   while `ActivateListener` had reported success;
    /// * the slab can never hand that key to another session, so the UDP
    ///   activate path can no longer overwrite a live session with its
    ///   listener session. Mode 2 is gone by construction, not by check.
    ///
    /// `RemoveListener` is the sole release point (see `notify_proxys`). No
    /// proxy's `remove_listener` touches the session slab, so before this
    /// change the deactivate arms were the ONLY code that ever freed a
    /// listener's slot — removing a listener that had not been deactivated
    /// first already stranded its slab key (and, for UDP, the last
    /// `UdpListenerSession` reference, hence the listener's open `UdpSocket`).
    /// Reserving the slot here makes that release mandatory rather than
    /// incidental.
    fn reserve_listen_token(&mut self, token: Token, protocol: Protocol) {
        let reserved = self
            .sessions
            .borrow_mut()
            .slab
            .replace(token.0, Rc::new(RefCell::new(ListenSession { protocol })));
        if reserved {
            info!("reserved listen token {:?} for {:?}", token, protocol);
        } else {
            // Unreachable while the lifetime above holds: `AddListener`
            // inserted the slot and only `RemoveListener` frees it. Loud
            // rather than silent, because the listener is deaf if it happens.
            error!(
                "listen token {:?} ({:?}) has no slab slot to reserve; the listener would not be reachable if reactivated",
                token, protocol
            );
        }
    }

    /// Say what the initial state left unclaimed in the SCM table.
    ///
    /// A descriptor is kept whenever no listener exists at its address yet,
    /// because an `AddListener` + `ActivateListener` pair can still arrive and
    /// adopt it — `UpgradeWorkerTask` (`crates/bin/src/command/upgrade.rs`) scatters
    /// `generate_activate_requests()` only after `Server::new` has returned, so
    /// there is no point during startup at which a leftover is provably
    /// unclaimable. Retention is therefore open-ended, and the one thing this
    /// worker can do is make it visible.
    ///
    /// An address that already has a listener is the expected shape (an initial
    /// state carrying the listeners inactive, activated straight afterwards) and
    /// is reported at `info`. An address with no listener at all is the one an
    /// operator needs to see: nothing in this worker's state mentions it, so the
    /// descriptor is the retiring worker's listening socket, still bound with
    /// `SO_REUSEPORT` and registered with no event loop, which is expected to
    /// keep taking a share of new connections that nothing accepts. (That
    /// expectation follows from `SO_REUSEPORT` load-balancing semantics; nothing
    /// here measures it.) That is reported at `warn`.
    fn report_unclaimed_inherited_sockets(&self) {
        let Some(scm_listeners) = self.scm_listeners.as_ref() else {
            return;
        };
        let leftovers: [(&str, &Vec<(ListenerKey, RawFd)>); 4] = [
            ("HTTP", &scm_listeners.http),
            ("HTTPS", &scm_listeners.tls),
            ("TCP", &scm_listeners.tcp),
            ("UDP", &scm_listeners.udp),
        ];
        for (label, table) in leftovers {
            for (address, fd) in table {
                let has_listener = match label {
                    "HTTP" => self.http.borrow().listener_token(address).is_some(),
                    "HTTPS" => self.https.borrow().listener_token(address).is_some(),
                    "TCP" => self.tcp.borrow().listener_token(address).is_some(),
                    _ => self.udp.borrow().listener_token(address).is_some(),
                };
                if has_listener {
                    info!(
                        "inherited {} listening socket for {} (fd {}) is held for an \
                         ActivateListener this worker has not processed yet",
                        label, address, fd
                    );
                } else {
                    warn!(
                        "inherited {} listening socket for {} (fd {}) is held with no listener \
                         at that address: until an AddListener plus ActivateListener for {} \
                         adopts it, it is expected to keep taking a share of new connections \
                         that nothing accepts (inferred from SO_REUSEPORT semantics, not \
                         measured here)",
                        label, address, fd, address
                    );
                }
            }
        }
    }

    /// The listening socket that the retiring worker handed over for `address`, out of
    /// the table that `take` looks into. It keeps its queue, and the flags that belong
    /// to its open file description: `O_NONBLOCK` and `SO_REUSE*`.
    fn take_inherited_listener(
        &mut self,
        address: &ListenerKey,
        take: fn(&mut Listeners, &ListenerKey) -> Option<RawFd>,
    ) -> Option<ListenerOf<R>> {
        let fd = take(self.scm_listeners.as_mut()?, address)?;
        // SAFETY: `fd` was received through the hand-off and nothing else owns it: `take`
        // removed it from the only table that had it.
        Some(unsafe { self.network.listener_from_fd(fd) })
    }

    /// [`Self::take_inherited_listener`], for the socket of a UDP listener.
    fn take_inherited_datagram(
        &mut self,
        address: &ListenerKey,
    ) -> Option<<R::Network as UdpProbeNetwork>::Datagram> {
        let fd = self.scm_listeners.as_mut()?.get_udp(address)?;
        // SAFETY: as in `take_inherited_listener`, `get_udp` removed it from the table.
        Some(unsafe { self.network.datagram_from_fd(fd) })
    }

    /// Close every socket of `listeners`: nothing will take them.
    fn close_inherited_sockets(&self, listeners: Listeners) {
        let Listeners {
            http,
            tls,
            tcp,
            udp,
        } = listeners;
        for (_, fd) in http.into_iter().chain(tls).chain(tcp) {
            // SAFETY: `listeners` owned it, and it is consumed here.
            drop(unsafe { self.network.listener_from_fd(fd) });
        }
        for (_, fd) in udp {
            // SAFETY: as above.
            drop(unsafe { self.network.datagram_from_fd(fd) });
        }
    }

    fn notify_activate_listener(
        &mut self,
        req_id: &str,
        activate: &ActivateListener,
    ) -> WorkerResponse {
        use crate::InheritedSocketFate;

        debug!(
            "{} activate {:?} listener {:?}",
            req_id, activate.proxy, activate
        );

        let address = activate.listener_key();

        // A soft stop is terminal: the worker leaves once its last session is
        // gone. Until then it keeps its listeners and accepts new ones.
        // Activating one would bind a fresh `SO_REUSEPORT` socket: the kernel
        // would hand this worker a share of the address's new connections and
        // the same turn's `shut_down_sessions` would close each one before a
        // byte is read. Refuse before anything is bound or taken from the SCM
        // table; the address stays served by the workers that are not draining.
        // The listener stays inactive in its slab slot, which
        // `base_sessions_count` already counts, so the drain still ends.
        if self.shutting_down.is_some() {
            return worker_response_error(
                req_id,
                format!(
                    "Could not activate listener {address}: the worker is shutting down and \
                     takes no new listener"
                ),
            );
        }

        match ListenerType::try_from(activate.proxy) {
            Ok(ListenerType::Http) => {
                let fate = self.http.borrow().inherited_socket_fate(&address);
                let listener = match fate {
                    InheritedSocketFate::Adopted => {
                        self.take_inherited_listener(&address, Listeners::get_http)
                    }
                    InheritedSocketFate::Refused => {
                        discard_inherited_socket(
                            self.take_inherited_listener(&address, Listeners::get_http),
                            &address,
                            "HTTP",
                        );
                        return WorkerResponse::ok(req_id);
                    }
                    // Left in the SCM table on purpose: a later `AddListener` +
                    // `ActivateListener` for this address can still adopt it.
                    InheritedSocketFate::Unclaimed => None,
                };

                let activated_token = self.http.borrow_mut().activate_listener(&address, listener);
                match activated_token {
                    Ok(token) => {
                        self.ready(token, Ready::READABLE);
                        WorkerResponse::ok(req_id)
                    }
                    Err(activate_error) => worker_response_error(
                        req_id,
                        format!("Could not activate HTTP listener: {activate_error}"),
                    ),
                }
            }
            Ok(ListenerType::Https) => {
                let fate = self.https.borrow().inherited_socket_fate(&address);
                let listener = match fate {
                    InheritedSocketFate::Adopted => {
                        self.take_inherited_listener(&address, Listeners::get_https)
                    }
                    InheritedSocketFate::Refused => {
                        discard_inherited_socket(
                            self.take_inherited_listener(&address, Listeners::get_https),
                            &address,
                            "HTTPS",
                        );
                        return WorkerResponse::ok(req_id);
                    }
                    // Left in the SCM table on purpose: a later `AddListener` +
                    // `ActivateListener` for this address can still adopt it.
                    InheritedSocketFate::Unclaimed => None,
                };

                let activated_token = self
                    .https
                    .borrow_mut()
                    .activate_listener(&address, listener);
                match activated_token {
                    Ok(token) => {
                        self.ready(token, Ready::READABLE);
                        WorkerResponse::ok(req_id)
                    }
                    Err(activate_error) => worker_response_error(
                        req_id,
                        format!("Could not activate HTTPS listener: {activate_error}"),
                    ),
                }
            }
            Ok(ListenerType::Tcp) => {
                let fate = self.tcp.borrow().inherited_socket_fate(&address);
                let listener = match fate {
                    InheritedSocketFate::Adopted => {
                        self.take_inherited_listener(&address, Listeners::get_tcp)
                    }
                    InheritedSocketFate::Refused => {
                        discard_inherited_socket(
                            self.take_inherited_listener(&address, Listeners::get_tcp),
                            &address,
                            "TCP",
                        );
                        return WorkerResponse::ok(req_id);
                    }
                    // Left in the SCM table on purpose: a later `AddListener` +
                    // `ActivateListener` for this address can still adopt it.
                    InheritedSocketFate::Unclaimed => None,
                };

                let listener_token = self.tcp.borrow_mut().activate_listener(&address, listener);
                match listener_token {
                    Ok(token) => {
                        self.ready(token, Ready::READABLE);
                        WorkerResponse::ok(req_id)
                    }
                    Err(activate_error) => worker_response_error(
                        req_id,
                        format!("Could not activate TCP listener: {activate_error}"),
                    ),
                }
            }
            Ok(ListenerType::Udp) => {
                let fate = self.udp.borrow().inherited_socket_fate(&address);
                let socket = match fate {
                    InheritedSocketFate::Adopted => self.take_inherited_datagram(&address),
                    InheritedSocketFate::Refused => {
                        discard_inherited_socket(
                            self.take_inherited_datagram(&address),
                            &address,
                            "UDP",
                        );
                        None
                    }
                    // Left in the SCM table on purpose: a later `AddListener` +
                    // `ActivateListener` for this address can still adopt it.
                    InheritedSocketFate::Unclaimed => None,
                };

                let activated_token = self.udp.borrow_mut().activate_listener(&address, socket);
                match activated_token {
                    Ok(token) => {
                        // UDP never uses accept()/create_session: replace the
                        // `ListenSession` placeholder at the listener token with
                        // the real `UdpListenerSession` so the READABLE
                        // registration drives `Worker::ready`'s generic path
                        // into `UdpListenerSession::update_readiness`.
                        //
                        // Install it once per ACTIVATION, not once per request.
                        // `Ok(token)` does not mean this call activated
                        // anything: `UdpListener::activate` short-circuits on
                        // its own `active` flag and answers `Ok(self.token)` for
                        // a listener that is already up. Nothing upstream
                        // filters that repeat out either —
                        // `ConfigState::activate_listener` sets `active = true`
                        // and answers `Ok(())` however often it is asked, so the
                        // main process forwards a second
                        // `sozu listener udp activate`, and
                        // `ConfigState::generate_requests` re-emits
                        // `ActivateListener` for every active listener on each
                        // state replay.
                        //
                        // Rebuilding on a repeat would therefore overwrite a
                        // LIVE session: the proxy keeps the shared `UdpManager`
                        // and its flow table, but the replacement session starts
                        // with empty `upstream_sockets` / `upstream_to_flow` /
                        // `flow_to_upstream`, so every in-flight flow stops
                        // forwarding and its upstream slab slot can never be
                        // released (`on_close_flow` reaches it only through
                        // `flow_to_upstream`). `close()` is a `ProxySession`
                        // method and not `Drop`, so dropping the displaced
                        // session runs no teardown on the way out.
                        //
                        // `has_listener_session` is the precise "already
                        // installed" test — `build_session` is its only
                        // producer, and deactivate / remove / soft+hard stop are
                        // its only consumers — paired with the reserved slab
                        // slot still being present, so a slot that vanished
                        // still falls through to the invariant-break report
                        // below. It deliberately tracks the INSTALLED session
                        // and not the listener's `active` flag: the SCM
                        // hand-off's `give_back_listeners` clears `active` and
                        // takes the socket without removing the session, and
                        // skipping the rebuild there is right — the retained
                        // session reaches the freshly bound socket through the
                        // shared `Rc<RefCell<UdpListener>>`, so its flows
                        // survive the re-exec instead of being orphaned. A repeat then answers `ok` having touched
                        // nothing: the listener is active and its session is in
                        // the slab, which is exactly what the caller asked for,
                        // and it matches what the HTTP/HTTPS/TCP arms already
                        // answer for their own repeats.
                        let session_installed = self.udp.borrow().has_listener_session(token)
                            && self.sessions.borrow().slab.contains(token.0);
                        if !session_installed {
                            // The slot is reserved for the listener's whole
                            // lifetime (`reserve_listen_token`), so the second
                            // failure below is an invariant break; report both
                            // instead of returning `ok` for a listener whose
                            // socket is registered under a token `Worker::ready`
                            // would ignore.
                            //
                            // Reporting is not enough: `activate_listener` has
                            // already bound and registered the socket, and the
                            // answer tells the control plane the activation
                            // FAILED, so the worker's own state is rolled back to
                            // inactive (`finish_proxy_order`) and nothing would
                            // ever deactivate the proxy's listener. Left active it
                            // would keep a registered socket that no session
                            // reads, queuing datagrams in the kernel until a
                            // retried activation, which nothing forces, rebuilt
                            // the session. The first failure is real:
                            // `build_session` clones the epoll descriptor
                            // (`Registry::try_clone`), which answers `EMFILE`
                            // once the worker is out of descriptors.
                            // `abandon_activation` takes the socket back out of
                            // service: closed when this activation bound it,
                            // which is the state before the request, and parked
                            // when the supervisor handed it over, which is not
                            // this worker's to lose (sozu#1342).
                            let built = self.udp.borrow_mut().build_session(token);
                            let session = match built {
                                Some(session) => session,
                                None => {
                                    return self.abandon_udp_activation(
                                        req_id,
                                        &address,
                                        format!(
                                            "Could not build the UDP listener session for {address}"
                                        ),
                                    );
                                }
                            };
                            let installed =
                                self.sessions.borrow_mut().slab.replace(token.0, session);
                            if !installed {
                                return self.abandon_udp_activation(
                                    req_id,
                                    &address,
                                    format!(
                                        "UDP listener {address} has no session slot at {token:?}"
                                    ),
                                );
                            }
                        }
                        WorkerResponse::ok(req_id)
                    }
                    Err(activate_error) => worker_response_error(
                        req_id,
                        format!("Could not activate UDP listener: {activate_error}"),
                    ),
                }
            }
            Err(_) => worker_response_error(req_id, "Wrong variant for ListenerType on request"),
        }
    }

    /// Answer a UDP `ActivateListener` that bound and registered its socket
    /// but could not install the listener's session, after taking the
    /// activation back (`UdpProxy::abandon_activation`): a failed activation
    /// leaves the listener inactive, whichever step failed.
    fn abandon_udp_activation(
        &mut self,
        req_id: &str,
        address: &ListenerKey,
        reason: String,
    ) -> WorkerResponse {
        if let Err(error) = self.udp.borrow_mut().abandon_activation(address) {
            error!(
                "{} could not take back the activation of the UDP listener {}: {}",
                req_id, address, error
            );
        }
        worker_response_error(req_id, reason)
    }

    /// The token of the listener that the proxy of `proxy` holds at `address`.
    fn listener_token(&self, proxy: ListenerType, address: &ListenerKey) -> Option<Token> {
        match proxy {
            ListenerType::Http => self.http.borrow().listener_token(address),
            ListenerType::Https => self.https.borrow().listener_token(address),
            ListenerType::Tcp => self.tcp.borrow().listener_token(address),
            ListenerType::Udp => self.udp.borrow().listener_token(address),
        }
    }

    fn notify_deactivate_listener(
        &mut self,
        req_id: &str,
        deactivate: &DeactivateListener,
    ) -> WorkerResponse {
        debug!(
            "{} deactivate {:?} listener {:?}",
            req_id, deactivate.proxy, deactivate
        );

        let address = deactivate.listener_key();

        match ListenerType::try_from(deactivate.proxy) {
            Ok(ListenerType::Http) => {
                let (token, mut listener) =
                    match self.http.borrow_mut().give_back_listener(&address) {
                        Ok((token, listener)) => (token, listener),
                        Err(e) => {
                            return worker_response_error(
                                req_id,
                                format!("Couldn't deactivate HTTP listener at {address}: {e}"),
                            );
                        }
                    };

                if let Err(e) = self.network.deregister_listener(&mut listener) {
                    error!(
                        "error deregistering HTTP listen socket({:?}): {:?}",
                        deactivate, e
                    );
                }

                // The slot stays RESERVED for the deactivated listener — see
                // `reserve_listen_token`. It carries the same inert placeholder
                // `AddListener` installed, so a later `ActivateListener` finds
                // its token still valid and no other session can take the key.
                self.reserve_listen_token(token, Protocol::HTTPListen);
                // The listen token may still be queued for a deferred accept
                // (`ready()` enqueues it whenever the listener is readable but
                // `can_accept` is false). The listener has just given its
                // socket back, so `handle_remaining_readiness` must not call
                // `accept()` on it.
                self.admission.unpark(ListenToken(token.0));

                if deactivate.to_scm {
                    self.unblock_scm_socket();
                    let listeners = Listeners {
                        http: vec![(address.clone(), self.network.listener_fd(&listener))],
                        tls: vec![],
                        tcp: vec![],
                        udp: vec![],
                    };
                    info!("sending HTTP listener: {:?}", listeners);
                    let res = self.scm.send_listeners(&listeners);

                    self.block_scm_socket();

                    info!("sent HTTP listener: {:?}", res);
                }
                WorkerResponse::ok(req_id)
            }
            Ok(ListenerType::Https) => {
                let (token, mut listener) =
                    match self.https.borrow_mut().give_back_listener(&address) {
                        Ok((token, listener)) => (token, listener),
                        Err(e) => {
                            return worker_response_error(
                                req_id,
                                format!("Couldn't deactivate HTTPS listener at {address}: {e}",),
                            );
                        }
                    };
                if let Err(e) = self.network.deregister_listener(&mut listener) {
                    error!(
                        "error deregistering HTTPS listen socket({:?}): {:?}",
                        deactivate, e
                    );
                }
                // See the HTTP arm: the slot stays reserved, and a
                // socket-less listener must not stay queued for an accept.
                self.reserve_listen_token(token, Protocol::HTTPSListen);
                self.admission.unpark(ListenToken(token.0));

                if deactivate.to_scm {
                    self.unblock_scm_socket();
                    let listeners = Listeners {
                        http: vec![],
                        tls: vec![(address.clone(), self.network.listener_fd(&listener))],
                        tcp: vec![],
                        udp: vec![],
                    };
                    info!("sending HTTPS listener: {:?}", listeners);
                    let res = self.scm.send_listeners(&listeners);

                    self.block_scm_socket();

                    info!("sent HTTPS listener: {:?}", res);
                }
                WorkerResponse::ok(req_id)
            }
            Ok(ListenerType::Tcp) => {
                let (token, mut listener) = match self.tcp.borrow_mut().give_back_listener(&address)
                {
                    Ok((token, listener)) => (token, listener),
                    Err(e) => {
                        return worker_response_error(
                            req_id,
                            format!("Could not deactivate TCP listener at {address}: {e}"),
                        );
                    }
                };

                if let Err(e) = self.network.deregister_listener(&mut listener) {
                    error!(
                        "error deregistering TCP listen socket({:?}): {:?}",
                        deactivate, e
                    );
                }
                // See the HTTP arm: the slot stays reserved, and a
                // socket-less listener must not stay queued for an accept.
                self.reserve_listen_token(token, Protocol::TCPListen);
                self.admission.unpark(ListenToken(token.0));

                if deactivate.to_scm {
                    self.unblock_scm_socket();
                    let listeners = Listeners {
                        http: vec![],
                        tls: vec![],
                        tcp: vec![(address.clone(), self.network.listener_fd(&listener))],
                        udp: vec![],
                    };
                    info!("sending TCP listener: {:?}", listeners);
                    let res = self.scm.send_listeners(&listeners);

                    self.block_scm_socket();

                    info!("sent TCP listener: {:?}", res);
                }
                WorkerResponse::ok(req_id)
            }
            Ok(ListenerType::Udp) => {
                let (token, mut listener) = match self.udp.borrow_mut().give_back_listener(&address)
                {
                    Ok((token, listener)) => (token, listener),
                    Err(e) => {
                        return worker_response_error(
                            req_id,
                            format!("Could not deactivate UDP listener at {address}: {e}"),
                        );
                    }
                };

                if let Err(e) = self.network.deregister_datagram(&mut listener) {
                    error!(
                        "error deregistering UDP listen socket({:?}): {:?}",
                        deactivate, e
                    );
                }
                // See the HTTP arm. For UDP this ALSO drops the live
                // `UdpListenerSession` the activate path installed here,
                // putting the slot back to the placeholder — the flows it owned
                // were already torn down by `give_back_listener`.
                self.reserve_listen_token(token, Protocol::UDPListen);
                // A UDP listen token never reaches `accept_ready` (`ready()`
                // only enqueues the three accept-driven listen protocols), but
                // the removal keeps the rule uniform across the four arms.
                self.admission.unpark(ListenToken(token.0));

                if deactivate.to_scm {
                    self.unblock_scm_socket();
                    let listeners = Listeners {
                        http: vec![],
                        tls: vec![],
                        tcp: vec![],
                        udp: vec![(address.clone(), self.network.datagram_fd(&listener))],
                    };
                    info!("sending UDP listener: {:?}", listeners);
                    let res = self.scm.send_listeners(&listeners);

                    self.block_scm_socket();

                    info!("sent UDP listener: {:?}", res);
                }
                WorkerResponse::ok(req_id)
            }
            Err(_) => worker_response_error(req_id, "Wrong variant for ListenerType on request"),
        }
    }

    fn active_listener_fds(&self) -> Listeners {
        Listeners {
            http: self.http.borrow().listener_fds(),
            tls: self.https.borrow().listener_fds(),
            tcp: self.tcp.borrow().listener_fds(),
            udp: self.udp.borrow().listener_fds(),
        }
    }

    fn canonical_listener_fds(mut listeners: Listeners) -> Listeners {
        listeners.http.sort_unstable();
        listeners.tls.sort_unstable();
        listeners.tcp.sort_unstable();
        listeners.udp.sort_unstable();
        listeners
    }

    fn cancel_listener_handoff(&mut self, reason: &str) {
        if let Some(transfer) = self.listener_handoff.take() {
            info!(
                "cancelled listener handoff {}: {}",
                transfer.transfer_id, reason
            );
        }
    }

    fn handle_listener_handoff(
        &mut self,
        request_id: &str,
        handoff: &ListenerHandoff,
    ) -> WorkerResponse {
        let transfer_id = &handoff.transfer_id;
        let result = match (handoff.prepare, handoff.batch, handoff.resume()) {
            (Some(legacy), None, false) => self.prepare_listener_handoff(transfer_id, !legacy),
            (Some(false), None, true) => self.resume_listener_ingress(transfer_id),
            (None, Some(batch), false) => {
                self.send_listener_handoff_batch(transfer_id, batch as usize)
            }
            (None, None, false) => self.commit_listener_handoff(transfer_id),
            _ => Err("invalid listener handoff operation".to_owned()),
        };

        match result {
            Ok(()) => WorkerResponse::ok(request_id),
            Err(error) => worker_response_error(request_id, error),
        }
    }

    fn prepare_listener_handoff(
        &mut self,
        transfer_id: &str,
        reversible: bool,
    ) -> Result<(), String> {
        if self.paused_listener_transfer.is_some() || self.shutting_down.is_some() {
            return Err(
                "cannot prepare a handoff while listener ingress is paused or stopping".to_owned(),
            );
        }
        let listeners = self.active_listener_fds();
        let snapshot = Self::canonical_listener_fds(listeners.clone());
        let batches = listeners
            .into_batches()
            .map_err(|error| format!("Could not split listeners into SCM batches: {error:?}"))?;

        self.listener_handoff = Some(ListenerHandoffTransfer {
            transfer_id: transfer_id.to_owned(),
            reversible,
            snapshot,
            batches,
            next_batch: 0,
            sentinel_sent: false,
        });
        Ok(())
    }

    fn send_listener_handoff_batch(
        &mut self,
        transfer_id: &str,
        batch_index: usize,
    ) -> Result<(), String> {
        let (batch, sentinel) = {
            let transfer = self.listener_handoff.as_ref().ok_or_else(|| {
                "listener handoff batch received before a successful prepare".to_owned()
            })?;
            if transfer.transfer_id != transfer_id {
                return Err(format!(
                    "listener handoff transfer id mismatch: prepared {}, received {}",
                    transfer.transfer_id, transfer_id
                ));
            }
            if transfer.sentinel_sent {
                return Err("listener handoff already sent its terminal empty batch".to_owned());
            }
            if batch_index != transfer.next_batch {
                return Err(format!(
                    "listener handoff expected batch {}, received {}",
                    transfer.next_batch, batch_index
                ));
            }
            if batch_index < transfer.batches.len() {
                (transfer.batches[batch_index].clone(), false)
            } else if batch_index == transfer.batches.len() {
                (Listeners::default(), true)
            } else {
                return Err(format!(
                    "listener handoff batch {} is past terminal batch {}",
                    batch_index,
                    transfer.batches.len()
                ));
            }
        };

        let current = Self::canonical_listener_fds(self.active_listener_fds());
        if self
            .listener_handoff
            .as_ref()
            .is_some_and(|transfer| transfer.snapshot != current)
        {
            self.cancel_listener_handoff("active listeners changed after prepare");
            return Err("active listeners changed after listener handoff prepare".to_owned());
        }

        let sent = self
            .scm
            .set_blocking(false)
            .and_then(|()| self.scm.send_listeners(&batch));
        if let Err(error) = sent {
            // A send error can race the supervisor's timeout. Force a new
            // prepare so the peer first discards at most one stale SCM frame,
            // instead of retrying a batch that may already be queued.
            self.cancel_listener_handoff("SCM batch send failed");
            return Err(format!(
                "Could not send listener handoff batch on SCM socket: {error:?}"
            ));
        }

        let transfer = self
            .listener_handoff
            .as_mut()
            .expect("a successful send retains its prepared listener handoff");
        debug_assert_eq!(transfer.transfer_id, transfer_id);
        debug_assert_eq!(transfer.next_batch, batch_index);
        if sentinel {
            transfer.sentinel_sent = true;
        } else {
            transfer.next_batch += 1;
        }
        Ok(())
    }

    fn commit_listener_handoff(&mut self, transfer_id: &str) -> Result<(), String> {
        let transfer = self.listener_handoff.as_ref().ok_or_else(|| {
            "listener handoff commit received before a successful prepare".to_owned()
        })?;
        if transfer.transfer_id != transfer_id {
            return Err(format!(
                "listener handoff transfer id mismatch: prepared {}, received {}",
                transfer.transfer_id, transfer_id
            ));
        }
        if transfer.next_batch != transfer.batches.len() || !transfer.sentinel_sent {
            return Err(format!(
                "listener handoff is incomplete: sent {} of {} data batches, terminal batch sent={}",
                transfer.next_batch,
                transfer.batches.len(),
                transfer.sentinel_sent
            ));
        }
        let expected = transfer.snapshot.clone();
        let current = Self::canonical_listener_fds(self.active_listener_fds());
        if current != expected {
            return Err("active listeners changed after listener handoff prepare".to_owned());
        }

        // The single-threaded event loop pauses all listener ingress before
        // it can acknowledge commit. Socket identity, queues and UDP flows
        // stay in place until rollback or SoftStop.
        if transfer.reversible {
            self.paused_listener_transfer = Some(transfer_id.to_owned());
            self.udp.borrow_mut().pause_ingress();
        } else {
            self.detach_listener_sockets(&expected);
        }
        self.listener_handoff = None;
        Ok(())
    }

    fn resume_listener_ingress(&mut self, transfer_id: &str) -> Result<(), String> {
        if self.shutting_down.is_some() {
            return Err("cannot resume ingress on a stopping worker".to_owned());
        }
        if self
            .paused_listener_transfer
            .as_deref()
            .is_some_and(|id| id != transfer_id)
            || self
                .listener_handoff
                .as_ref()
                .is_some_and(|transfer| transfer.transfer_id != transfer_id)
        {
            return Err("listener handoff transfer id mismatch".to_owned());
        }
        // Also handles rollback when commit was rejected or never delivered,
        // and retry after the acknowledgement of a successful resume was lost.
        self.listener_handoff = None;
        if self.paused_listener_transfer.take().is_some() {
            self.rearm_udp_ingress = true;
        }
        Ok(())
    }

    fn detach_listener_sockets(&mut self, expected: &Listeners) {
        debug_assert_eq!(
            Self::canonical_listener_fds(self.active_listener_fds()),
            *expected,
            "the validated listener snapshot must still be current at detach"
        );

        let mut http_listeners = self.http.borrow_mut().give_back_listeners();
        for &mut (_, ref mut sock) in http_listeners.iter_mut() {
            if let Err(e) = self.network.deregister_listener(sock) {
                error!(
                    "error deregistering HTTP listen socket({:?}): {:?}",
                    sock, e
                );
            }
        }

        let mut https_listeners = self.https.borrow_mut().give_back_listeners();
        for &mut (_, ref mut sock) in https_listeners.iter_mut() {
            if let Err(e) = self.network.deregister_listener(sock) {
                error!(
                    "error deregistering HTTPS listen socket({:?}): {:?}",
                    sock, e
                );
            }
        }

        let mut tcp_listeners = self.tcp.borrow_mut().give_back_listeners();
        for &mut (_, ref mut sock) in tcp_listeners.iter_mut() {
            if let Err(e) = self.network.deregister_listener(sock) {
                error!("error deregistering TCP listen socket({:?}): {:?}", sock, e);
            }
        }

        let mut udp_listeners = self.udp.borrow_mut().give_back_listeners();
        for &mut (_, ref mut sock) in udp_listeners.iter_mut() {
            if let Err(e) = self.network.deregister_datagram(sock) {
                error!("error deregistering UDP listen socket({:?}): {:?}", sock, e);
            }
        }

        debug_assert_eq!(
            expected.http.len(),
            http_listeners.len(),
            "every HTTP listener must be collected exactly once"
        );
        debug_assert_eq!(
            expected.tls.len(),
            https_listeners.len(),
            "every HTTPS listener must be collected exactly once"
        );
        debug_assert_eq!(
            expected.tcp.len(),
            tcp_listeners.len(),
            "every TCP listener must be collected exactly once"
        );
        debug_assert_eq!(
            expected.udp.len(),
            udp_listeners.len(),
            "every UDP listener must be collected exactly once"
        );
        info!("returned listeners: {:?}", expected);
    }

    /// Send all socket addresses and file descriptors of all proxies, via the scm socket
    pub fn return_listen_sockets(&mut self) -> Result<(), ScmSocketError> {
        if self.paused_listener_transfer.is_some() {
            return Err(ScmSocketError::ListenerIngressPaused);
        }
        self.cancel_listener_handoff("legacy ReturnListenSockets order");
        // SCM_RIGHTS duplicates the descriptors. Keep the originals registered
        // until the transfer succeeds so a refusal leaves this worker serving.
        let listeners = self.active_listener_fds();
        self.scm.set_blocking(false)?;
        let sent = self.scm.send_listeners(&listeners);
        self.block_scm_socket();
        sent?;

        let expected = Self::canonical_listener_fds(listeners);
        self.detach_listener_sockets(&expected);
        Ok(())
    }

    fn block_scm_socket(&mut self) {
        if let Err(e) = self.scm.set_blocking(true) {
            error!("Could not block scm socket: {}", e);
        }
    }

    fn unblock_scm_socket(&mut self) {
        if let Err(e) = self.scm.set_blocking(false) {
            error!("Could not unblock scm socket: {}", e);
        }
    }

    pub fn to_session(&self, token: Token) -> SessionToken {
        SessionToken(token.0)
    }

    pub fn from_session(&self, token: SessionToken) -> Token {
        Token(token.0)
    }

    pub fn accept(&mut self, token: ListenToken, protocol: Protocol) {
        if self.paused_listener_transfer.is_some() {
            return;
        }
        // Per-protocol counter key. Keeping the namespace static (3 keys +
        // aggregate) is a deliberate cardinality cap: per-listener-address
        // labelling would require runtime `Box::leak` because `incr!` takes
        // `&'static str`, and listener addresses can be reconfigured at
        // runtime by the control plane. Operators wanting per-listener
        // attribution should correlate with the listener-protocol breakdown
        // below.
        //
        // Non-listen protocols reach this code only on an invariant break
        // upstream (`ready()` dispatched a non-listen `Protocol` to
        // `accept()`). Log and return rather than panicking — defense in
        // depth on the accept path, which is process-fatal if it aborts.
        let (proto_key, accepted_protocol) = match protocol {
            Protocol::TCPListen => ("listener.accepted.tcp", Protocol::TCPListen),
            Protocol::HTTPListen => ("listener.accepted.http", Protocol::HTTPListen),
            Protocol::HTTPSListen => ("listener.accepted.https", Protocol::HTTPSListen),
            other => {
                warn!(
                    "accept() called with non-listen protocol {:?} on token {:?}; skipping",
                    other, token
                );
                return;
            }
        };

        // Past the guard, `accepted_protocol` is one of the three listen
        // variants — the inner dispatch's `unreachable!` arm relies on this.
        debug_assert!(
            matches!(
                accepted_protocol,
                Protocol::TCPListen | Protocol::HTTPListen | Protocol::HTTPSListen
            ),
            "accept dispatch must run with a listen protocol only"
        );

        loop {
            let result = match accepted_protocol {
                Protocol::TCPListen => self.tcp.borrow_mut().accept(token),
                Protocol::HTTPListen => self.http.borrow_mut().accept(token),
                Protocol::HTTPSListen => self.https.borrow_mut().accept(token),
                // The outer match populates `accepted_protocol` only with the
                // three listen variants and returns early otherwise — this
                // arm is structurally unreachable.
                other => unreachable!(
                    "accept dispatch reached non-listen protocol {:?} after outer guard",
                    other
                ),
            };
            match result {
                Ok((sock, peer)) => {
                    // `peer` is the address `accept(2)` returned: the counter
                    // and the session below both use it, and neither costs a
                    // `getpeername(2)`.
                    incr!(names::listener::ACCEPTED_TOTAL);
                    incr!(proto_key);
                    incr!(per_source_bucket(&peer));
                    self.admission
                        .accepted(sock, token, accepted_protocol, clock::now(), peer);
                }
                Err(AcceptError::WouldBlock) => {
                    self.admission.unpark(token);
                    break;
                }
                Err(io_error @ AcceptError::IoError) => {
                    error!(
                        "error accepting {:?} sockets: {:?}",
                        accepted_protocol, io_error
                    );
                    self.admission.accept_failed(token, clock::now());
                    break;
                }
                Err(other) => {
                    // No socket to accept on (`AcceptError::NoListenSocket`):
                    // a retry changes nothing, so the token leaves the
                    // deferred pass for good.
                    error!(
                        "error accepting {:?} sockets: {:?}",
                        accepted_protocol, other
                    );
                    self.admission.unpark(token);
                    break;
                }
            }
        }

        gauge!(names::accept_queue::CONNECTIONS, self.admission.queued());
    }

    /// Close the backend connections whose time at rest is over, and those whose descriptor
    /// the worker needs for its sessions and for the accepted connections that wait for
    /// one.
    fn tend_idle_backends(&mut self) {
        if self.sessions.borrow().idle_slots() == 0 {
            debug_assert!(self.idle_backends.borrow().is_empty());
            return;
        }
        let waiting = self.admission.queued();
        self.idle_backends
            .borrow_mut()
            .tend(self.loop_start, waiting);
        debug_assert!(
            self.sessions.borrow().idle_slots_in_excess(waiting) == 0,
            "a connection at rest takes the descriptor of a client"
        );
    }

    /// Give a session to each queued connection, as far as there is room.
    /// [`Admission::next_step`] says what to do, one connection after the other:
    /// the sockets and the sessions are here.
    pub fn create_sessions(&mut self) {
        debug_assert!(
            self.starved_sessions.is_empty(),
            "a new connection must not take the buffers that sessions wait for"
        );
        self.admission.start_pass();
        while let Some(step) = self.next_admission_step() {
            let Connection {
                socket,
                peer,
                listener,
                protocol,
                wait,
                ..
            } = match step {
                // Dropping the socket closes the connection.
                Step::Expire(_) | Step::Refuse(_) => continue,
                // A stopping worker begins no TCP session, which could hold it open for
                // as long as its listener drains.
                Step::Create(connection)
                    if self.shutting_down.is_some()
                        && connection.protocol == Protocol::TCPListen =>
                {
                    continue;
                }
                Step::Evict(tokens) => {
                    self.shut_down_sessions_by_frontend_tokens(tokens);
                    continue;
                }
                Step::Create(connection) => connection,
            };

            //FIXME: check the timestamp
            //TODO: create_session should return the session and
            // the server should insert it in the the SessionManager
            // The accept path only ever enqueues listen protocols, so the
            // `_ => panic!` arm below is genuinely unreachable. Assert the set
            // here so a future enqueue regression trips in debug, not prod.
            debug_assert!(
                matches!(
                    protocol,
                    Protocol::TCPListen | Protocol::HTTPListen | Protocol::HTTPSListen
                ),
                "accept queue must only hold listen protocols, got {protocol:?}"
            );
            let created = match protocol {
                Protocol::TCPListen => {
                    let proxy = self.tcp.clone();
                    self.tcp
                        .borrow_mut()
                        .create_session(socket, peer, listener, wait, proxy)
                }
                Protocol::HTTPListen => {
                    let proxy = self.http.clone();
                    self.http
                        .borrow_mut()
                        .create_session(socket, peer, listener, wait, proxy)
                }
                Protocol::HTTPSListen => self.https.borrow_mut().create_session(
                    socket,
                    peer,
                    listener,
                    wait,
                    self.https.clone(),
                ),
                _ => panic!("should not call accept() on a HTTP, HTTPS or TCP session"),
            };
            let free_buffers = self.pool.borrow().available();
            self.admission
                .session_created(created, free_buffers, &mut self.sessions.borrow_mut());
        }

        gauge!(names::accept_queue::CONNECTIONS, self.admission.queued());
    }

    /// What to do next with the accept queue, given the time and the room left.
    fn next_admission_step(&mut self) -> Option<Step<StreamOf<R>>> {
        // Most turns have nothing queued: spare them the clock.
        if self.admission.pass_is_over() {
            return None;
        }
        let worker = self.worker_facts();
        self.admission
            .next_step(clock::now(), worker, &mut self.sessions.borrow_mut())
    }

    /// What the admission decisions depend on, and only this worker sees.
    fn worker_facts(&self) -> WorkerFacts {
        let pool = self.pool.borrow();
        WorkerFacts {
            turn_start: self.loop_start,
            free_buffers: pool.available(),
            pool_capacity: pool.ceiling(),
            http2_backends: !self.backends.borrow().cluster_http2.is_empty(),
            shutting_down: self.shutting_down.is_some(),
        }
    }

    /// Dispatch `events` through `Worker::ready` only if `token` still names
    /// the socket they are for, the one it named when `epoll_wait` returned.
    ///
    /// A session frees the slab slot of a socket as it closes it, and the slab
    /// hands the most recently freed key to the next allocation. While the
    /// loop walks one `epoll_wait` result, a token can therefore go from a
    /// closed socket to a new one, typically a backend that a session dials
    /// (`TcpSession::connect_to_backend` in `crates/proto/src/tcp.rs`, or the
    /// mux through `L7Proxy::add_session`, `crates/proto/src/lib.rs`), while the
    /// result still holds an event of the closed socket, typically a HUP.
    /// Delivered under the reused token, that event reads as the new backend
    /// hanging up. Two sessions can share the token that way
    /// (sozu-proxy/sozu#1877), and so can two backends of one session: an
    /// HTTP/2 client resets a request and sends another in one segment, and
    /// the mux closes the backend of the first and dials for the second.
    ///
    /// `SessionSlab::was_polled` (`crates/proto/src/session_slab.rs`) refuses
    /// every token given since `epoll_wait` returned, whoever it was given to:
    /// the socket behind it was not in the epoll set yet, so the event cannot
    /// be for it.
    fn ready_if_same_socket(&mut self, token: Token, events: Ready) {
        if !self.sessions.borrow().slab.was_polled(token) {
            trace!(
                "PROXY\t{:?} dropping events {:?} from a socket that closed earlier in this epoll result",
                token, events
            );
            return;
        }
        self.ready(token, events);
    }

    pub fn ready(&mut self, token: Token, mut events: Ready) {
        trace!("PROXY\t{:?} got events: {:?}", token, events);

        let session_token = token.0;
        if self.sessions.borrow().slab.contains(session_token) {
            //info!("sessions contains {:?}", session_token);
            let protocol = self.sessions.borrow().slab[session_token]
                .borrow()
                .protocol();
            // NOTE: `token` is NOT necessarily the session's frontend token. A
            // session is registered under BOTH its frontend and its backend slab
            // slots (the multi-token pattern: `connect_to_backend` inserts the
            // same session Rc under a second vacant key), so `ready()` is also
            // dispatched with the backend token, where `frontend_token() !=
            // session_token`. There is therefore no `token == frontend_token`
            // identity to assert here.
            //info!("protocol: {:?}", protocol);
            match protocol {
                Protocol::HTTPListen | Protocol::HTTPSListen | Protocol::TCPListen => {
                    //info!("PROTOCOL IS LISTEN");
                    if events.is_readable() {
                        let listener = ListenToken(token.0);
                        let accept_now = self
                            .admission
                            .listener_ready(listener, &self.sessions.borrow());
                        if accept_now {
                            self.accept(listener, protocol);
                        }
                        return;
                    }

                    if events.is_writable() {
                        error!(
                            "received writable for listener {:?}, this should not happen",
                            token
                        );
                        return;
                    }

                    if events.is_hup() {
                        error!("should not happen: server {:?} closed", token);
                        return;
                    }

                    unreachable!();
                }
                _ => {}
            }

            let session = self.sessions.borrow().slab[session_token].clone();
            if self.paused_listener_transfer.is_some()
                && protocol == Protocol::UDPListen
                && token == session.borrow().frontend_token()
            {
                // Keep UDP egress and upstream flow traffic running. Only
                // recv_from on the shared listener is forbidden.
                events.remove(Ready::READABLE);
            }
            session.borrow_mut().update_readiness(token, events);
            // Whatever this event is: one of its backend, or room to write, may
            // have the session read a client it had stopped reading.
            if self.may_lack_buffers(&*session.borrow()) {
                self.starved_sessions.push(&session);
                return;
            }
            let after = turn::run(&session);
            if self.stops_short_of_buffers(&session, after) {
                self.starved_sessions.push(&session);
                return;
            }
            self.settle(session, after);
        }
    }

    /// Whether `session` stopped for want of buffers, where a stopping worker can make
    /// room: at a request behind the first one that its client sent at once. The stop goes
    /// on by the end of this turn, and then refuses what an HTTP/2 client opens.
    fn stops_short_of_buffers(&self, session: &SharedSession, after: AfterRun) -> bool {
        debug_assert!(
            !self.pool.borrow().can_be_refilled
                || self.shutting_down.is_some()
                    && matches!(self.admission.idle_grace(), IdleGrace::Holds(_)),
            "a request waits for buffers only where a stop keeps idle connections"
        );
        after == AfterRun::Resume
            && self.shutting_down.is_some()
            && self.may_lack_buffers(&*session.borrow())
    }

    /// Whether serving `session`'s client may take buffers that the pool lacks,
    /// while sessions that may be closed for it hold some
    /// ([`Admission::may_lack_buffers`]).
    fn may_lack_buffers(&self, session: &dyn ProxySession) -> bool {
        // The first test is the cheap one, and with buffers left the only one.
        self.pool.borrow().available() < BUFFERS_PER_REQUEST
            && self
                .admission
                .may_lack_buffers(session, self.worker_facts())
    }

    /// Run the sessions that [`Self::ready`] held back.
    ///
    /// Called once every event of the poll has been delivered: a client whose
    /// first bytes came with that poll has spoken by then, and is not closed
    /// for its silence. And before a new connection is accepted, which would
    /// take these buffers.
    fn run_starved_sessions(&mut self) {
        let held_back = std::mem::take(&mut self.starved_sessions);
        self.resume(held_back);
        debug_assert!(
            self.starved_sessions.is_empty(),
            "a session run after the others must not wait again"
        );
    }

    /// Run the sessions of `queue` that did not close since they were queued.
    fn resume(&mut self, queue: SessionQueue) {
        let sessions = Rc::clone(&self.sessions);
        for (_, session) in queue.still_open(&sessions) {
            self.serve(session);
        }
    }

    /// Run `session` on the readiness it has, after closing the ones that hold
    /// the buffers its client may need ([`Admission::evictions_to_serve`]).
    ///
    /// Not while the events of a poll are being delivered: see
    /// [`Self::run_starved_sessions`].
    fn serve(&mut self, session: SharedSession) {
        // Asked again for one that was held back: the sessions run before it may
        // have closed, or left no one to close, and a stop may have been ordered.
        if self.may_lack_buffers(&*session.borrow()) {
            self.make_room_to_serve(&session);
        }
        let mut after = turn::run(&session);
        if self.stops_short_of_buffers(&session, after) {
            self.make_room_to_serve(&session);
            after = turn::run(&session);
        }
        self.settle(session, after);
    }

    /// Close sessions until the pool has the buffers that serving `session`'s
    /// client may take, or none is left to close for it.
    fn make_room_to_serve(&mut self, session: &SharedSession) {
        let mut evictions = Evictions::default();
        loop {
            let worker = self.worker_facts();
            let round = self.admission.evictions_to_serve(
                &*session.borrow(),
                worker,
                &self.sessions.borrow(),
            );
            let Some((tokens, round)) = round else {
                break;
            };
            self.shut_down_sessions_by_frontend_tokens(tokens);
            evictions += round;
        }
        // A stopping worker has closed all it can (`IdleGrace`): nobody waits any more.
        self.pool.borrow_mut().can_be_refilled = false;
        evictions.report("to make room for a request");
    }

    pub fn timeout(&mut self, token: Token) {
        trace!("PROXY\t{:?} got timeout", token);

        let session_token = token.0;
        if self.sessions.borrow().slab.contains(session_token) {
            let session = self.sessions.borrow_mut().slab[session_token].clone();
            let after = turn::expire(&session, token);
            self.settle(session, after);
        }
    }

    pub fn handle_remaining_readiness(&mut self) {
        if self.paused_listener_transfer.is_some() {
            return;
        }
        if std::mem::take(&mut self.rearm_udp_ingress) {
            // In edge-triggered mode a packet already queued while paused
            // may never generate a fresh READABLE event.
            let listeners = self.udp.borrow().listener_session_tokens();
            for token in listeners {
                self.ready(token, Ready::READABLE);
            }
        }
        // Room may have come back since the gate closed, and a listener parked
        // behind it can only be accepted from once it is open again.
        let free_buffers = self.pool.borrow().available();
        self.sessions.borrow_mut().reopen_accept_gate(free_buffers);
        // Most turns have no listener parked: spare them the clock.
        if !self.admission.has_parked_listeners() {
            return;
        }
        let now = clock::now();
        // A full worker whose sessions may be closed can serve who waits.
        self.admission.look_behind_the_gate(
            now,
            self.worker_facts(),
            &mut self.sessions.borrow_mut(),
        );
        let mut parked = self
            .admission
            .parked_listeners(now, &self.sessions.borrow());
        loop {
            let next = self
                .admission
                .next_parked_listener(&mut parked, &self.sessions.borrow());
            let Some((listener, protocol)) = next else {
                break;
            };
            self.accept(listener, protocol);
        }
    }
    fn block_channel(&mut self) {
        if let Err(e) = self.channel.blocking() {
            error!("Could not block channel: {}", e);
        }
    }
    fn unblock_channel(&mut self) {
        if let Err(e) = self.channel.nonblocking() {
            error!("Could not block channel: {}", e);
        }
    }
}

/// Close an inherited listening socket this worker is not going to use, and
/// say so.
///
/// Reached only for [`crate::InheritedSocketFate::Refused`]: a listener is
/// already up at `address` on a socket of its own, so its activation
/// short-circuits and nothing consumes this descriptor. That is a statement
/// about now, not about the lifetime — `DeactivateListener` then
/// `ActivateListener` would bring the address back to `Adopted`, and because
/// `scm_listeners` is filled once and never refilled, closing here means such a
/// reactivation binds a fresh socket. See [`crate::InheritedSocketFate::Refused`]
/// for why that trade is taken: a queued backlog decays, whereas an unaccepted
/// socket in the address's `SO_REUSEPORT` group is expected to go on taking a
/// share of new connections for as long as it stays open. That expectation
/// follows from `SO_REUSEPORT` load-balancing semantics; nothing here measures
/// it.
///
/// The close is explicit rather than a dropped wrapper falling out of scope: it
/// is the same syscall either way, but this one is deliberate, attributable and
/// logged, which is precisely what sozu#1342 was missing.
fn discard_inherited_socket<T>(socket: Option<T>, address: &ListenerKey, protocol: &str) {
    let Some(socket) = socket else {
        return;
    };
    warn!(
        "closing the inherited {} listening socket for {}: this worker already has an active \
         listener there, so nothing will adopt this descriptor unless that listener is \
         deactivated and reactivated, and until then it is expected to keep taking a share of \
         new connections that nothing accepts (inferred from SO_REUSEPORT semantics, not \
         measured here)",
        protocol, address
    );
    drop(socket);
}

/// One more hold on `network`, for a proxy.
fn clone_network<N: udp::UdpNetwork>(network: &N) -> Result<N, ServerError> {
    network.try_clone().map_err(ServerError::CloneRegistry)
}

/// The refusal of a request the initial handshake does not admit now.
const REFUSED_INITIAL_REQUEST: &str = "unexpected request before the initial status";

/// log the error together with the request id
/// create a WorkerResponse
fn worker_response_error<S: ToString, T: ToString>(request_id: S, error: T) -> WorkerResponse {
    error!(
        "error on request {}, {}",
        request_id.to_string(),
        error.to_string()
    );
    WorkerResponse::error(request_id, error)
}

/// What one pass of a soft stop's drain found (`Worker::shut_down_sessions`):
/// the TCP, WebSocket and idle HTTP/1.1 sessions still draining under their
/// listener's `drain_timeout_seconds`, and those whose deadline elapsed on
/// this pass, each session counted once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DrainTally {
    draining_tcp: usize,
    draining_websocket: usize,
    draining_http1: usize,
    expired_tcp: usize,
    expired_websocket: usize,
    expired_http1: usize,
    /// Time left until the last deadline of the sessions still draining.
    longest_remaining: Duration,
}

impl DrainTally {
    /// Count one session's answer. `Close` and `Busy` are not drains of
    /// their own and leave the tally as it is.
    fn record(&mut self, verdict: SoftStopDrain) {
        let before = self.draining() + self.expired();
        match verdict {
            SoftStopDrain::Draining { kind, remaining } => {
                match kind {
                    DrainedSession::Tcp => self.draining_tcp += 1,
                    DrainedSession::WebSocket => self.draining_websocket += 1,
                    DrainedSession::Http1 => self.draining_http1 += 1,
                }
                self.longest_remaining = self.longest_remaining.max(remaining);
            }
            SoftStopDrain::Expired(DrainedSession::Tcp) => self.expired_tcp += 1,
            SoftStopDrain::Expired(DrainedSession::WebSocket) => self.expired_websocket += 1,
            SoftStopDrain::Expired(DrainedSession::Http1) => self.expired_http1 += 1,
            SoftStopDrain::Close | SoftStopDrain::Busy => {}
        }
        // POST: a drain answer counts exactly one session, any other none.
        debug_assert_eq!(
            self.draining() + self.expired(),
            before
                + usize::from(matches!(
                    verdict,
                    SoftStopDrain::Draining { .. } | SoftStopDrain::Expired(_)
                )),
            "a drain answer counts one session, any other answer none"
        );
    }

    fn draining(&self) -> usize {
        self.draining_tcp + self.draining_websocket + self.draining_http1
    }

    fn expired(&self) -> usize {
        self.expired_tcp + self.expired_websocket + self.expired_http1
    }
}

pub struct ListenSession {
    pub protocol: Protocol,
}

impl ProxySession for ListenSession {
    fn last_event(&self) -> Instant {
        clock::now()
    }

    fn print_session(&self) {}

    fn frontend_token(&self) -> Token {
        Token(0)
    }

    fn protocol(&self) -> Protocol {
        self.protocol
    }

    fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
        false
    }

    fn shutting_down(&mut self) -> SessionIsToBeClosed {
        false
    }

    fn update_readiness(&mut self, _token: Token, _events: Ready) {}

    fn close(&mut self) {}

    fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
        error!(
            "called ProxySession::timeout(token={:?}, time) on ListenSession {{ protocol: {:?} }}",
            _token, self.protocol
        );
        false
    }
}

#[cfg(test)]
mod accept_telemetry_tests {
    use super::*;

    /// Two IPv4 addresses sharing the same /24 must hash to the same bucket;
    /// the masking logic guarantees this regardless of the host octet.
    #[test]
    fn per_source_bucket_collapses_ipv4_slash24() {
        let a: SocketAddr = "203.0.113.5:1234".parse().unwrap();
        let b: SocketAddr = "203.0.113.250:9999".parse().unwrap();
        assert_eq!(
            per_source_bucket(&a),
            per_source_bucket(&b),
            "addresses in the same /24 must land in the same bucket"
        );
    }

    /// Two IPv6 addresses sharing the same /48 must hash to the same bucket.
    #[test]
    fn per_source_bucket_collapses_ipv6_slash48() {
        let a: SocketAddr = "[2001:db8:1234::1]:443".parse().unwrap();
        let b: SocketAddr = "[2001:db8:1234:abcd::ffff]:8443".parse().unwrap();
        assert_eq!(
            per_source_bucket(&a),
            per_source_bucket(&b),
            "addresses in the same /48 must land in the same bucket"
        );
    }

    /// Every bucket label must be one of `PER_SOURCE_BUCKETS` precomputed
    /// statics — the cardinality cap is the load-bearing property.
    #[test]
    fn per_source_bucket_keys_are_bounded() {
        assert_eq!(PER_SOURCE_BUCKET_KEYS.len(), PER_SOURCE_BUCKETS);
        for (i, key) in PER_SOURCE_BUCKET_KEYS.iter().enumerate() {
            let expected = format!("client.connect.per_source.bucket_{i:03}");
            assert_eq!(*key, expected.as_str());
        }
    }

    /// A modest sample across distinct /24 prefixes should hit a healthy
    /// number of distinct buckets — guards against the hash collapsing.
    #[test]
    fn per_source_bucket_distributes_distinct_subnets() {
        let mut hits = std::collections::HashSet::new();
        for i in 0..200u8 {
            let addr: SocketAddr = format!("10.0.{i}.42:80").parse().unwrap();
            hits.insert(per_source_bucket(&addr));
        }
        // With 200 distinct /24 prefixes hashed into 256 buckets we expect
        // many distinct labels — assert a conservative lower bound that
        // tolerates birthday collisions.
        assert!(
            hits.len() >= 100,
            "expected at least 100 distinct buckets across 200 /24s, got {}",
            hits.len()
        );
    }
}

#[cfg(test)]
mod state_error_log_tests {
    use sozu_command::state::StateError;

    #[test]
    fn worker_state_dispatch_error_sink_bounds_the_reason() {
        const REASON_SECRET: &str = "WORKER_STATE_ERROR_REASON_SECRET_SENTINEL";

        let reason = format!("{REASON_SECRET}{}", "x".repeat(4096));
        let reason_len = reason.len();
        let output = crate::capture_test_logs(move || {
            let error = StateError::InvalidTcpFrontend {
                address: "127.0.0.1:443"
                    .parse()
                    .expect("test TCP frontend address must parse"),
                reason,
            };
            error!("Could not execute order on config state: {}", error);
        });

        assert!(
            !output.contains(REASON_SECRET),
            "worker state-error sink leaked the reason: {output}"
        );
        assert!(
            output.contains(&format!("reason_bytes={reason_len}")),
            "worker state-error sink omitted bounded reason metadata: {output}"
        );
        assert!(
            output.len() <= 512,
            "worker state-error sink is not bounded: {} bytes",
            output.len()
        );
    }
}

#[cfg(test)]
mod eviction_tests {
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    use crate::Token;

    /// `select_nth_unstable_by_key` partitions in O(n) so that the first
    /// `pivot + 1` entries are the `pivot + 1` smallest by key. This guards
    /// against a future refactor swapping the comparator orientation.
    #[test]
    fn select_nth_finds_oldest_sessions() {
        let now = Instant::now();
        let mut candidates = [
            (Token(1), now - Duration::from_secs(10)), // 10s old
            (Token(2), now - Duration::from_secs(50)), // 50s old (oldest)
            (Token(3), now - Duration::from_secs(5)),  // 5s old (newest)
            (Token(4), now - Duration::from_secs(30)), // 30s old
            (Token(5), now - Duration::from_secs(20)), // 20s old
        ];

        let count = 2;
        let pivot = count.min(candidates.len()) - 1;
        candidates.select_nth_unstable_by_key(pivot, |&(_, last_event)| last_event);

        let selected: HashSet<Token> = candidates[..=pivot]
            .iter()
            .map(|&(token, _)| token)
            .collect();

        assert_eq!(selected.len(), 2);
        assert!(
            selected.contains(&Token(2)),
            "should contain 50s-old session"
        );
        assert!(
            selected.contains(&Token(4)),
            "should contain 30s-old session"
        );
    }

    /// When `count` exceeds available candidates, the pivot collapses to
    /// `len - 1` so we evict everything; this test pins that behaviour
    /// against a future refactor that might silently truncate.
    #[test]
    fn select_nth_with_count_exceeding_candidates() {
        let now = Instant::now();
        let mut candidates = [(Token(1), now - Duration::from_secs(10))];

        let count = 5;
        let pivot = count.min(candidates.len()) - 1;
        candidates.select_nth_unstable_by_key(pivot, |&(_, last_event)| last_event);

        let selected: HashSet<Token> = candidates[..=pivot]
            .iter()
            .map(|&(token, _)| token)
            .collect();

        assert_eq!(selected.len(), 1);
        assert!(selected.contains(&Token(1)));
    }
}

/// What a connection whose session cannot be built does to the connections
/// queued behind it: nothing when its own listener is at fault, a wait when
/// the worker is.
#[cfg(test)]
mod unservable_connection_tests {
    use std::{
        io::{Read, Write},
        net::TcpStream as StdTcpStream,
    };

    use sozu_command::{
        config::ListenerBuilder,
        proto::command::{ActivateListener, ListenerType, SocketAddress, SoftStop},
    };

    use super::{accept_ready_tests::server_with_tcp_listener, *};
    use crate::{socket::MioStream, testing::provide_port};

    /// Give `server` an activated plain HTTP listener.
    fn add_http_listener(server: &mut Server) -> (ListenToken, SocketAddr) {
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("could not build an HttpListenerConfig for the test");
        let added = server.notify_add_http_listener("add-http", config);
        assert!(!added.is_failure(), "{added:?}");
        let activated = server.notify_activate_listener(
            "activate-http",
            &ActivateListener {
                interface: None,
                address,
                proxy: ListenerType::Http as i32,
                from_scm: false,
            },
        );
        assert!(!activated.is_failure(), "{activated:?}");
        let token = server
            .http
            .borrow()
            .listener_token(&address.into())
            .expect("an added listener must own a token");
        (ListenToken(token.0), address.into())
    }

    fn connect(address: impl Into<SocketAddr>) -> StdTcpStream {
        StdTcpStream::connect(address.into()).expect("the test client must connect")
    }

    /// One iteration of the loop of `Server::run`.
    fn turn(server: &mut Server) -> AfterTurn {
        let mut events = mio::Events::with_capacity(16);
        let timeout = server.before_wait();
        server.poll.poll(&mut events, timeout).expect("a wait");
        let events = events.iter();
        server.turn(events.map(|event| (Token(event.token().0), Ready::from(event))))
    }

    /// A worker is told to stop in the turn in which it accepts three clients, who sent
    /// their request with their connection: they have their answer before it leaves. The
    /// same for a worker that is told so as it starts, as when an upgrade is given up.
    ///
    /// To SEE THIS RED: in `Worker::create_sessions`, let the `shutting_down` arm take
    /// every connection, or in `Worker::first_request_by`, answer `None` for a silent client.
    #[test]
    fn a_soft_stop_answers_the_requests_of_the_accept_queue() {
        for has_started in [true, false] {
            let (mut server, mut main) =
                super::listener_lifecycle_tests::bare_server_with_command_channel(1000, 10000);
            let (listener, address) = add_http_listener(&mut server);
            if has_started {
                server.start();
                assert_eq!(turn(&mut server), AfterTurn::Wait);
            }
            let clients: Vec<StdTcpStream> = (0..3)
                .map(|_| {
                    let mut client = connect(address);
                    let request = b"GET / HTTP/1.1\r\nHost: nowhere.example\r\n\r\n";
                    client.write_all(request).expect("a request");
                    client
                })
                .collect();
            server.accept(listener, Protocol::HTTPListen);
            assert_eq!(server.admission.queued(), clients.len(), "precondition");

            main.write_message(&WorkerRequest {
                id: "stop".to_owned(),
                content: RequestType::SoftStop(SoftStop {}).into(),
            })
            .expect("the channel has room");
            main.run().expect("the socket has room");
            if !has_started {
                server.start();
            }
            let leaves = (0..100).any(|_| turn(&mut server) == AfterTurn::Stop);
            assert!(leaves, "nobody holds the worker any more");

            for mut client in clients {
                let patience = Some(Duration::from_secs(5));
                client.set_read_timeout(patience).expect("a timeout");
                let mut answer = String::new();
                let read = client.read_to_string(&mut answer);
                read.expect("the connection must end without a reset");
                assert!(answer.starts_with("HTTP/1.1 404 "), "{answer:?}");
            }
        }
    }

    /// The same for a client that gets the last buffers of the worker with its session. It
    /// waited for them in the accept queue, and its request waits in its socket.
    ///
    /// To SEE THIS RED: in `Worker::first_request_by`, answer `None` for a silent client when
    /// the buffers are short. The session closes in the turn that made it, and the bytes
    /// that nobody read reset the connection.
    #[test]
    fn a_soft_stop_answers_a_queued_request_with_the_last_buffers() {
        let (mut server, mut main) =
            super::listener_lifecycle_tests::bare_server_with_command_channel(1000, 10000);
        let (listener, address) = add_http_listener(&mut server);
        server.start();
        assert_eq!(turn(&mut server), AfterTurn::Wait);
        let pool = Rc::clone(&server.pool);
        let free = pool.borrow().available();
        let taken = (BUFFERS_PER_SESSION..free).map(|_| pool.borrow_mut().checkout());
        let taken: Vec<_> = taken.collect();
        assert!(taken.iter().all(Option::is_some), "premise: they were free");

        let mut client = connect(address);
        let request = b"GET / HTTP/1.1\r\nHost: nowhere.example\r\n\r\n";
        client.write_all(request).expect("a request");
        server.accept(listener, Protocol::HTTPListen);
        assert_eq!(server.admission.queued(), 1, "precondition");
        main.write_message(&WorkerRequest {
            id: "stop".to_owned(),
            content: RequestType::SoftStop(SoftStop {}).into(),
        })
        .expect("the channel has room");
        main.run().expect("the socket has room");

        let leaves = (0..100).any(|_| turn(&mut server) == AfterTurn::Stop);
        assert!(leaves, "nobody holds the worker any more");
        let patience = Some(Duration::from_secs(5));
        client.set_read_timeout(patience).expect("a timeout");
        let mut answer = String::new();
        let read = client.read_to_string(&mut answer);
        read.expect("the connection must end without a reset");
        assert!(answer.starts_with("HTTP/1.1 404 "), "{answer:?}");
    }

    /// A TCP listener with no cluster closes every connection it accepts. The
    /// queue is served newest first, so those connections are in front of the
    /// client of another listener that came just before them, and they must
    /// not cost it a turn of the event loop each.
    ///
    /// To SEE THIS RED: let the last arm of `match outcome` in
    /// `Admission::session_created` (`crates/proto/src/admission/mod.rs`) end
    /// the pass, as it did. The pass stops at the first connection to the TCP
    /// listener, and leaves the two others and the HTTP client in the queue.
    #[test]
    fn a_connection_its_listener_cannot_serve_leaves_the_pass_going() {
        let (mut server, tcp_listener, tcp_address) = server_with_tcp_listener();
        let (http_listener, http_address) = add_http_listener(&mut server);
        let free_buffers = server.pool.borrow().available();

        let _http_client = connect(http_address);
        server.accept(http_listener, Protocol::HTTPListen);
        let refused: Vec<StdTcpStream> = (0..3).map(|_| connect(tcp_address)).collect();
        server.accept(ListenToken(tcp_listener.0), Protocol::TCPListen);
        assert_eq!(
            server.admission.queued(),
            4,
            "precondition: the HTTP client waits behind three TCP connections"
        );

        server.create_sessions();

        assert_eq!(
            server.admission.queued(),
            0,
            "one pass must go through the whole queue of a worker that has room"
        );
        let sessions = server.sessions.borrow();
        assert_eq!(
            sessions.nb_connections, 1,
            "the HTTP client must have its session, and nobody else"
        );
        assert!(
            sessions.can_accept,
            "a listener that cannot serve says nothing of the room of the worker"
        );
        assert_eq!(
            server.pool.borrow().available(),
            free_buffers - BUFFERS_PER_SESSION,
            "a connection closed without a session must hand its buffers back"
        );
        for mut client in refused {
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("the test client must take a read timeout");
            assert_eq!(
                client.read(&mut [0u8; 1]).expect("the worker must close"),
                0,
                "a connection that no session serves must be closed"
            );
        }
    }

    /// A socket that `epoll` refuses ends the pass, on the contrary: `epoll`
    /// would refuse the next one as well, and going on would close every
    /// queued connection instead of keeping it for a later pass.
    ///
    /// To SEE THIS RED: remove the `AcceptError::RegisterError` arm of
    /// `Admission::session_created` (`crates/proto/src/admission/mod.rs`).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_that_epoll_refuses_ends_the_pass() {
        use std::{fs::File, os::fd::OwnedFd};

        let (mut server, _, _) = server_with_tcp_listener();
        let (http_listener, http_address) = add_http_listener(&mut server);
        let client = connect(http_address);
        server.accept(http_listener, Protocol::HTTPListen);

        // `epoll_ctl` refuses a file that cannot be polled, with `EPERM`.
        let not_a_socket = OwnedFd::from(File::open("/dev/null").expect("/dev/null must open"));
        server.admission.accept_queue.push_back((
            MioStream::from_std(StdTcpStream::from(not_a_socket)),
            http_listener,
            Protocol::HTTPListen,
            Instant::now(),
            http_address,
        ));

        server.create_sessions();
        let waiting: Vec<SocketAddr> = server
            .admission
            .accept_queue
            .iter()
            .map(|entry| entry.4)
            .collect();
        assert_eq!(
            waiting,
            [client.local_addr().expect("the test client must be bound")],
            "the client behind the refused socket must keep its place"
        );
        assert_eq!(server.sessions.borrow().nb_connections, 0);

        server.create_sessions();
        assert_eq!(server.admission.queued(), 0);
        assert_eq!(
            server.sessions.borrow().nb_connections,
            1,
            "the next pass must serve the client"
        );
    }
}

#[cfg(test)]
mod accept_ready_tests {
    use std::os::{fd::AsRawFd, unix::net::UnixStream};

    use sozu_command::{
        config::ListenerBuilder,
        proto::command::{
            ActivateListener, DeactivateListener, ListenerHandoff, ListenerType, SocketAddress,
        },
        scm_socket::ScmSocket,
    };

    use super::*;
    use crate::testing::{ServerParts, prebuild_server, provide_port};

    /// A worker holding one activated TCP listener, reachable through the very
    /// same `Server` surface the event loop drives. The listen token carries a
    /// `ListenSession` placeholder in the slab, exactly like
    /// `tcp::testing::start_tcp_worker` installs it.
    pub(super) fn server_with_tcp_listener() -> (Server, Token, SocketAddress) {
        let ServerParts {
            event_loop,
            registry,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        // `send_scm = true`: `Server::new` makes a BLOCKING
        // `receive_listeners()` call before it applies the initial state, so
        // the client side must have queued its (empty) listener set first --
        // exactly what `tcp::testing::start_tcp_worker` does.
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");
        let (_command_channel, proxy_channel) =
            Channel::generate(1000, 10000).expect("could not generate a test channel");

        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listener_config = ListenerBuilder::new_tcp(address)
            .to_tcp(None)
            .expect("could not build a TcpListenerConfig for the test");

        let listen_token = {
            let mut session_manager = sessions.borrow_mut();
            let entry = session_manager.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(ListenSession {
                protocol: Protocol::TCPListen,
            })));
            token
        };

        let mut tcp_proxy =
            tcp::TcpProxy::new(registry, sessions.clone(), pool.clone(), backends.clone());
        tcp_proxy
            .add_listener(listener_config, listen_token)
            .expect("could not add the test TCP listener");
        tcp_proxy
            .activate_listener(&address.into(), None)
            .expect("could not activate the test TCP listener");

        let server = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            Some(tcp_proxy),
            server_config,
            None,
            false,
        )
        .expect("could not build the test server");

        // `_command_channel` is dropped here on purpose: nothing in these
        // tests reads the worker's side of the channel.
        (server, listen_token, address)
    }

    #[test]
    fn a_failed_listener_handoff_leaves_the_original_socket_listening() {
        let (mut server, listen_token, address) = server_with_tcp_listener();
        let (sender, receiver) = UnixStream::pair().expect("could not create a test SCM pair");
        drop(receiver);
        let original_scm = std::mem::replace(
            &mut server.scm,
            ScmSocket {
                fd: sender.as_raw_fd(),
                blocking: true,
            },
        );
        let handoff = server.return_listen_sockets();
        server.scm = original_scm;

        assert!(
            handoff.is_err(),
            "a closed SCM peer must refuse the listener handoff"
        );
        let _client = std::net::TcpStream::connect(SocketAddr::from(address))
            .expect("the old socket must still listen after an unsuccessful handoff");
        assert!(
            server
                .tcp
                .borrow_mut()
                .accept(ListenToken(listen_token.0))
                .is_ok(),
            "the old worker must still own and accept on the original socket"
        );
    }

    fn handoff_request(
        server: &mut Server,
        id: &str,
        transfer_id: &str,
        batch: Option<u32>,
        prepare: Option<bool>,
    ) -> WorkerResponse {
        server.handle_listener_handoff(
            id,
            &ListenerHandoff {
                transfer_id: transfer_id.to_owned(),
                batch,
                prepare,
                resume: None,
            },
        )
    }

    #[test]
    fn batched_listener_handoff_copies_before_commit_then_detaches() {
        let (mut server, listen_token, address) = server_with_tcp_listener();
        for index in 0..200 {
            let extra_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let listener = ListenerBuilder::new_tcp(extra_address)
                .to_tcp(None)
                .expect("could not build an extra TCP listener");
            let added = server.notify_add_tcp_listener(&format!("add-{index}"), listener);
            assert_eq!(added.status, ResponseStatus::Ok as i32, "{added:?}");
            let activated = server.notify_activate_listener(
                &format!("activate-{index}"),
                &ActivateListener {
                    interface: None,
                    address: extra_address,
                    proxy: ListenerType::Tcp as i32,
                    from_scm: false,
                },
            );
            assert_eq!(activated.status, ResponseStatus::Ok as i32, "{activated:?}");
        }
        assert_eq!(server.tcp.borrow().listener_fds().len(), 201);

        let (sender, receiver) = UnixStream::pair().expect("could not create a test SCM pair");
        server.scm = ScmSocket::new(sender.as_raw_fd()).expect("could not create sender SCM");
        let receiver = ScmSocket::new(receiver.as_raw_fd()).expect("could not create receiver SCM");

        let prepared = handoff_request(&mut server, "prepare", "transfer-1", None, Some(true));
        assert_eq!(prepared.status, ResponseStatus::Ok as i32, "{prepared:?}");
        assert_eq!(
            server.tcp.borrow().listener_fds().len(),
            201,
            "prepare must leave the original listener registered"
        );

        let batch_count = server
            .listener_handoff
            .as_ref()
            .expect("the transfer must be prepared")
            .batches
            .len();
        assert!(
            batch_count > 1,
            "201 real listeners must require several SCM frames"
        );
        let mut copied_count = 0;
        for batch in 0..batch_count {
            let response = handoff_request(
                &mut server,
                &format!("batch-{batch}"),
                "transfer-1",
                Some(batch as u32),
                None,
            );
            assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
            let copied = receiver
                .receive_listeners()
                .expect("each listener batch must be readable after its ACK");
            copied_count += copied.tcp.len();
            copied.close();
        }
        assert_eq!(
            copied_count, 201,
            "every active listener must be copied once"
        );

        let terminal = handoff_request(
            &mut server,
            "terminal",
            "transfer-1",
            Some(batch_count as u32),
            None,
        );
        assert_eq!(terminal.status, ResponseStatus::Ok as i32, "{terminal:?}");
        let sentinel = receiver
            .receive_listeners()
            .expect("the terminal empty listener batch must be readable after its ACK");
        assert!(sentinel.is_empty(), "the terminal SCM batch must be empty");

        let _client = std::net::TcpStream::connect(SocketAddr::from(address))
            .expect("the original listener must remain live until commit");
        assert!(
            server
                .tcp
                .borrow_mut()
                .accept(ListenToken(listen_token.0))
                .is_ok(),
            "the old worker must still accept after every batch and before commit"
        );

        let committed = handoff_request(&mut server, "commit", "transfer-1", None, None);
        assert_eq!(committed.status, ResponseStatus::Ok as i32, "{committed:?}");
        assert!(
            server.tcp.borrow().listener_fds().is_empty(),
            "commit must detach every original listener"
        );
    }

    #[test]
    fn reversible_listener_handoff_preserves_queued_ingress() {
        let (mut server, tcp_token, tcp_address) = server_with_tcp_listener();
        let udp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let udp = ListenerBuilder::new_udp(udp_address)
            .to_udp(None)
            .expect("UDP listener config");
        assert!(!server.notify_add_udp_listener("add-udp", udp).is_failure());
        let activate = |address, proxy: ListenerType| ActivateListener {
            interface: None,
            address,
            proxy: proxy as i32,
            from_scm: false,
        };
        assert!(
            !server
                .notify_activate_listener("activate-udp", &activate(udp_address, ListenerType::Udp))
                .is_failure()
        );
        let (sender, receiver) = UnixStream::pair().expect("SCM pair");
        server.scm = ScmSocket::new(sender.as_raw_fd()).expect("sender SCM");
        let receiver = ScmSocket::new(receiver.as_raw_fd()).expect("receiver SCM");
        let transfer = "reversible-transfer";
        assert!(!handoff_request(&mut server, "prepare", transfer, None, Some(false)).is_failure());
        for batch in 0..=1 {
            assert!(
                !handoff_request(&mut server, "batch", transfer, Some(batch), None).is_failure()
            );
            receiver.receive_listeners().expect("SCM batch").close();
        }

        let tcp_client = std::net::TcpStream::connect(SocketAddr::from(tcp_address))
            .expect("queue a TCP connection");
        let datagram_sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("datagram sender");
        let payload = b"queue for the original listener";
        datagram_sender
            .send_to(payload, SocketAddr::from(udp_address))
            .expect("queue a datagram");
        // Simulate commit delivery with a lost acknowledgement. All staged
        // copies have been closed, as on a failed launch.
        assert!(!handoff_request(&mut server, "commit", transfer, None, None).is_failure());
        server.ready(tcp_token, Ready::READABLE);
        server.handle_remaining_readiness();
        assert!(
            server.admission.accept_queue.is_empty(),
            "paused worker accepted a connection"
        );
        let udp_token = server.udp.borrow().listener_session_tokens()[0];
        server.ready(udp_token, Ready::READABLE);
        let resume = |transfer_id: &str| ListenerHandoff {
            transfer_id: transfer_id.to_owned(),
            batch: None,
            prepare: Some(false),
            resume: Some(true),
        };
        assert!(
            server
                .handle_listener_handoff("stale-resume", &resume("another-transfer"))
                .is_failure()
        );
        assert!(
            !server
                .handle_listener_handoff("resume", &resume(transfer))
                .is_failure()
        );
        assert!(
            !server
                .handle_listener_handoff("retry-resume", &resume(transfer))
                .is_failure()
        );

        let udp = server
            .udp
            .borrow_mut()
            .give_back_listeners()
            .pop()
            .expect("UDP restored")
            .1;
        let mut received = [0; 64];
        let udp_result = udp.recv_from(&mut received).map(|(n, _)| &received[..n]);
        server.handle_remaining_readiness();
        let tcp_preserved = server
            .admission
            .accept_queue
            .iter()
            .any(|(_, _, _, _, peer)| {
                *peer == tcp_client.local_addr().expect("TCP client address")
            });
        assert!(
            tcp_preserved
                && udp_result
                    .as_ref()
                    .is_ok_and(|received| *received == payload),
            "rollback lost queued ingress: TCP preserved={tcp_preserved}, UDP={udp_result:?}"
        );
    }

    #[test]
    fn replacing_an_incomplete_listener_handoff_keeps_originals_live() {
        let (mut server, listen_token, address) = server_with_tcp_listener();
        let (sender, receiver) = UnixStream::pair().expect("could not create a test SCM pair");
        server.scm = ScmSocket::new(sender.as_raw_fd()).expect("could not create sender SCM");
        let receiver = ScmSocket::new(receiver.as_raw_fd()).expect("could not create receiver SCM");

        assert_eq!(
            handoff_request(&mut server, "prepare-old", "old", None, Some(true)).status,
            ResponseStatus::Ok as i32
        );
        assert_eq!(
            handoff_request(&mut server, "old-batch", "old", Some(0), None).status,
            ResponseStatus::Ok as i32
        );
        receiver
            .receive_listeners()
            .expect("the old transfer's first batch must arrive")
            .close();

        assert_eq!(
            handoff_request(&mut server, "prepare-new", "new", None, Some(true)).status,
            ResponseStatus::Ok as i32,
            "a new prepare may replace an incomplete transfer because neither owns descriptors"
        );
        assert!(
            handoff_request(&mut server, "stale-commit", "old", None, None).is_failure(),
            "the replaced transfer must never be able to commit"
        );
        assert!(
            handoff_request(&mut server, "skip", "new", Some(1), None).is_failure(),
            "a skipped batch must be refused"
        );

        let _client = std::net::TcpStream::connect(SocketAddr::from(address))
            .expect("aborting an incomplete transfer must leave the original socket listening");
        assert!(
            server
                .tcp
                .borrow_mut()
                .accept(ListenToken(listen_token.0))
                .is_ok(),
            "the original listener must still accept after replacement and stale requests"
        );
    }

    /// `ready()` queues a listen token in `accept_ready` whenever its listener
    /// is readable but the worker cannot accept (buffer-pool backpressure), and
    /// only `accept()` — which never runs while `can_accept` is false — takes
    /// it back out. Deactivating that listener hands its socket back, so
    /// without this purge the deferred accept pass called `accept()` on a
    /// socket-less listener (and, before the slot was reserved for the
    /// listener's whole lifetime, indexed a vacant slab key).
    ///
    /// To SEE THIS RED: drop `self.admission.unpark(ListenToken(token.0))`
    /// from `notify_deactivate_listener`'s TCP arm — the last assertion below
    /// fails.
    #[test]
    fn deactivating_a_listener_drops_its_pending_accept_token() {
        let (mut server, listen_token, address) = server_with_tcp_listener();

        // The backpressure state: readable listener, worker at capacity.
        server
            .admission
            .accept_ready
            .insert(ListenToken(listen_token.0));

        let response = server.notify_deactivate_listener(
            "test-deactivate",
            &DeactivateListener {
                interface: None,
                address,
                proxy: ListenerType::Tcp as i32,
                to_scm: false,
            },
        );
        assert_eq!(
            response.status,
            ResponseStatus::Ok as i32,
            "deactivating an activated TCP listener must succeed: {response:?}"
        );
        assert!(
            server.sessions.borrow().slab.contains(listen_token.0),
            "deactivating a listener must KEEP its slab slot reserved — see \
             `reserve_listen_token`; the accept purge below is what stops the \
             deferred pass from accepting on a socket-less listener"
        );
        assert!(
            !server
                .admission
                .accept_ready
                .contains(&ListenToken(listen_token.0)),
            "a deactivated listener must not stay queued for a deferred accept"
        );

        // The pass that used to panic.
        server.handle_remaining_readiness();
    }

    /// Structural safety for the deferred-accept pass itself: whatever else
    /// ever drops a listen token's slab entry, indexing the slab with a token
    /// that is no longer there must not take the worker down. Dropping the
    /// stale token is also what stops every later pass from visiting, and
    /// logging, the same vacant slot: no `accept()` ever runs for it, so
    /// nothing else would take it out of `accept_ready`.
    ///
    /// To SEE THIS RED: restore `self.sessions.borrow().slab[token.0]` in
    /// `handle_remaining_readiness` — this test then panics with
    /// "invalid key".
    #[test]
    fn a_stale_accept_token_is_dropped_instead_of_panicking() {
        let (mut server, listen_token, _address) = server_with_tcp_listener();

        server.sessions.borrow_mut().slab.remove(listen_token.0);
        server
            .admission
            .accept_ready
            .insert(ListenToken(listen_token.0));

        server.handle_remaining_readiness();

        assert!(
            server.admission.accept_ready.is_empty(),
            "a listen token with no session must be dropped from accept_ready"
        );
    }

    /// The descriptor, in this process, of the LISTENING socket bound to
    /// `port`. `provide_port` keeps a second, non-listening socket bound to
    /// the same port for the whole test (`reserve_port`), so the port alone
    /// does not identify the listener: `SO_ACCEPTCONN` does.
    #[cfg(target_os = "linux")]
    fn listening_fd_on_port(port: u16) -> std::os::fd::RawFd {
        let descriptors: Vec<std::os::fd::RawFd> = std::fs::read_dir("/proc/self/fd")
            .expect("could not list the descriptors of this process")
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        descriptors
            .into_iter()
            .find(|&fd| {
                let mut accepting: libc::c_int = 0;
                let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                // SAFETY: `getsockopt` writes at most `length` bytes into
                // `accepting` and updates `length`; both outlive the call. A
                // non-socket descriptor answers -1 and is skipped.
                let result = unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_ACCEPTCONN,
                        (&raw mut accepting).cast(),
                        &raw mut length,
                    )
                };
                if result != 0 || accepting == 0 {
                    return false;
                }
                // SAFETY: a zeroed `sockaddr_storage` is a valid value.
                let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
                let mut length = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
                // SAFETY: `getsockname` writes at most `length` bytes into
                // `storage` and updates `length`; both outlive the call.
                let result = unsafe {
                    libc::getsockname(
                        fd,
                        (&raw mut storage).cast::<libc::sockaddr>(),
                        &raw mut length,
                    )
                };
                if result != 0 || storage.ss_family != libc::AF_INET as libc::sa_family_t {
                    return false;
                }
                // SAFETY: the family check above proves the kernel filled a
                // `sockaddr_in`, which `sockaddr_storage` is aligned and sized
                // for.
                let inet = unsafe { &*(&raw const storage).cast::<libc::sockaddr_in>() };
                u16::from_be(inet.sin_port) == port
            })
            .expect("the test listener must hold a listening descriptor")
    }

    /// An `accept(2)` that fails with anything but `WouldBlock` must not
    /// strand the connections the kernel already completed behind it.
    ///
    /// The listener is edge-triggered: the connections queued in its backlog
    /// raise no further event, so once the `Err(other)` arm of
    /// `Worker::accept` has removed the token from `accept_ready` nothing
    /// ever drives that listener again, until a NEW connection produces a
    /// new edge. On a quiet listener that is for ever, and the clients wait
    /// in the kernel until their own timeout.
    ///
    /// The failure is injected on the listener's descriptor only, with no
    /// process-wide state touched: the descriptor number is pointed at
    /// `/dev/null` for the duration of one `ready()` (so `accept4` answers
    /// `ENOTSOCK`, an error that is not `WouldBlock`), then pointed back at
    /// the very same socket, whose backlog the swap never touched because
    /// the open file description stayed alive through a `dup`. The error
    /// is thus transient, as `EMFILE` is, and the listener is healthy
    /// again when the later turns run.
    ///
    /// A "later turn" is driven the way `Worker::turn` drives it, minus the
    /// `epoll_wait` that has nothing to report: expired timers, then
    /// `handle_remaining_readiness`, repeated until a deadline. The test
    /// asserts the outcome (the three queued clients are accepted), never
    /// that the token is still in `accept_ready`: keeping the token would
    /// make `handle_remaining_readiness` spin on a persistent error.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_accept_does_not_strand_the_connections_queued_behind_it() {
        use std::{
            fs::File,
            net::{SocketAddr, TcpStream},
            os::fd::AsRawFd,
            time::{Duration, Instant},
        };

        let (mut server, listen_token, address) = server_with_tcp_listener();
        let socket_address: SocketAddr = address.into();
        let _clients: Vec<TcpStream> = (0..3)
            .map(|_| {
                TcpStream::connect_timeout(&socket_address, Duration::from_secs(5))
                    .expect("the activated listener must complete a handshake")
            })
            .collect();

        let listen_fd = listening_fd_on_port(address.port as u16);
        // SAFETY: `dup` only reads the descriptor number it is given; the
        // result is checked below.
        let saved_fd = unsafe { libc::dup(listen_fd) };
        assert!(
            saved_fd >= 0,
            "could not duplicate the listening descriptor"
        );
        let null = File::open("/dev/null").expect("could not open /dev/null");
        // SAFETY: both descriptors are open and owned by this test; `dup2`
        // atomically closes `listen_fd`'s old target, whose open file
        // description survives through `saved_fd`.
        let swapped = unsafe { libc::dup2(null.as_raw_fd(), listen_fd) };
        assert_eq!(
            swapped, listen_fd,
            "could not swap the listening descriptor"
        );

        // The readiness event of the listener: `accept4` fails here.
        server.ready(listen_token, Ready::READABLE);

        // SAFETY: as above; this puts the listening socket back under its
        // descriptor number and releases the spare copy.
        let restored = unsafe { libc::dup2(saved_fd, listen_fd) };
        assert_eq!(
            restored, listen_fd,
            "could not restore the listening descriptor"
        );
        // SAFETY: `saved_fd` is owned by this test and not used again.
        unsafe { libc::close(saved_fd) };
        drop(null);

        assert!(
            server.admission.accept_queue.is_empty(),
            "premise: the accept that ran under the swapped descriptor must have failed"
        );

        // Later turns of the event loop, with no new connection and no new
        // readiness event for the listener.
        let deadline = Instant::now() + Duration::from_secs(2);
        while server.admission.accept_queue.len() < 3 && Instant::now() < deadline {
            while let Some(token) = TIMER.with(|timer| timer.borrow_mut().poll()) {
                server.timeout(token);
            }
            server.handle_remaining_readiness();
            std::thread::sleep(Duration::from_millis(10));
        }
        let accepted_by_later_turns = server.admission.accept_queue.len();

        // Harness proof: the restored listener still holds the three
        // connections, so an explicit accept reaches all of them.
        server.accept(ListenToken(listen_token.0), Protocol::TCPListen);
        assert_eq!(
            server.admission.accept_queue.len(),
            3,
            "the swap must not have cost the listener its backlog"
        );

        assert_eq!(
            accepted_by_later_turns, 3,
            "connections the kernel completed before a failed accept must be accepted by a \
             later turn: the listener is edge-triggered, so no event will ever announce them"
        );
    }

    /// The accept gate closed by the SLAB test (`check_limits` reaching
    /// `at_capacity`) while no counted session exists must reopen once the
    /// slab has shrunk. `SessionManager::decr`, the only writer of
    /// `can_accept = true`, runs only when a counted session closes, and
    /// with `nb_connections == 0` none ever will: uncounted slab entries fill
    /// the slab, a connection arrives and closes the gate, those entries go, and
    /// every HTTP/HTTPS/TCP listener stays deaf for ever. UDP flows were such
    /// entries until they stopped being charged to the gate
    /// (`SessionManager::insert_flow_slot`).
    ///
    /// A "turn" is `handle_remaining_readiness`, the per-turn hook of
    /// `Worker::turn` that re-drives parked listeners, repeated until a
    /// deadline. The outcome is read from `accept_queue`: the test listener has
    /// no cluster, so `create_sessions` could not turn the socket into a
    /// session whatever the gate does.
    #[test]
    fn a_gate_closed_by_the_slab_reopens_once_the_slab_shrinks_with_no_session_left() {
        use std::{
            net::{SocketAddr, TcpStream},
            time::{Duration, Instant},
        };

        let (mut server, listen_token, address) = server_with_tcp_listener();

        // Uncounted entries fill the slab to the accept gate.
        let fillers: Vec<usize> = {
            let mut sessions = server.sessions.borrow_mut();
            let mut keys = Vec::new();
            while !sessions.at_capacity() {
                let entry = sessions.slab.vacant_entry();
                keys.push(entry.key());
                entry.insert(Rc::new(RefCell::new(ListenSession {
                    protocol: Protocol::Channel,
                })));
            }
            keys
        };

        // The production writer closes the gate.
        assert!(
            !server.sessions.borrow_mut().check_limits(),
            "premise: a full slab must refuse"
        );
        assert_eq!(
            server.sessions.borrow().nb_connections,
            0,
            "premise: no counted session exists"
        );
        assert!(
            !server.sessions.borrow().can_accept,
            "premise: the refusal must have closed the gate"
        );

        // A client arrives while the slab is still full; the gate is closed,
        // so the token only parks.
        let socket_address: SocketAddr = address.into();
        let _client = TcpStream::connect_timeout(&socket_address, Duration::from_secs(5))
            .expect("the activated listener must complete a handshake");
        server.ready(listen_token, Ready::READABLE);
        assert!(
            server
                .admission
                .accept_ready
                .contains(&ListenToken(listen_token.0)),
            "premise: the readable listener must be parked while the gate is closed"
        );

        // The uncounted entries go away: the slab is below its gate again,
        // and no event will announce it.
        for key in fillers {
            server.sessions.borrow_mut().slab.remove(key);
        }
        assert!(
            !server.sessions.borrow().at_capacity(),
            "premise: the slab must be below the accept gate again"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while server.admission.accept_queue.is_empty() && Instant::now() < deadline {
            server.handle_remaining_readiness();
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(
            server.admission.accept_queue.len(),
            1,
            "the gate was closed by the slab test, not by a connection count, and the slab \
             has shrunk since: the parked connection must be accepted instead of waiting for \
             a counted session to close"
        );
    }

    /// The accept gate closed for the BUFFER POOL must reopen once the pool
    /// can back a session again, even though every counted session is still
    /// alive. An HTTP/2 connection holds two buffers per stream slot and
    /// returns them once its streams have ended, without closing
    /// (`Context::release_idle_slots`, `crates/proto/src/protocol/mux/mod.rs`): five
    /// connections with a hundred streams each take the default pool, a new
    /// connection closes the gate, the streams end, and no
    /// `SessionManager::decr` ever runs to reopen it. The worker would then
    /// have its buffers back and accept nobody until one of the five
    /// connections closed, minutes later.
    ///
    /// The counted sessions are stood in for by the count alone and the
    /// streams by buffers checked out of the pool. A "turn" is
    /// `handle_remaining_readiness`, as in the slab test above, and the
    /// outcome is read from `accept_queue` for the same reason.
    ///
    /// To SEE THIS RED: drop the `reopen_accept_gate_with_room` call from
    /// `SessionManager::reopen_accept_gate`; the last assertion fails, the
    /// connection parked behind the gate is never accepted.
    #[test]
    fn a_gate_closed_by_the_buffer_pool_reopens_once_buffers_return_with_sessions_alive() {
        use std::{
            net::{SocketAddr, TcpStream},
            time::{Duration, Instant},
        };

        let (mut server, listen_token, address) = server_with_tcp_listener();
        let socket_address: SocketAddr = address.into();

        // Five sessions that will stay, holding the whole pool between them.
        for _ in 0..5 {
            server.sessions.borrow_mut().incr();
        }
        let held: Vec<crate::pool::Checkout> = {
            let mut pool = server.pool.borrow_mut();
            std::iter::from_fn(|| pool.checkout()).collect()
        };
        assert_eq!(
            server.pool.borrow().available(),
            0,
            "premise: the sessions hold every buffer"
        );

        // A client arrives: the production path refuses it for the pool and
        // closes the gate.
        let _refused = TcpStream::connect_timeout(&socket_address, Duration::from_secs(5))
            .expect("the activated listener must complete a handshake");
        server.ready(listen_token, Ready::READABLE);
        server.create_sessions();
        assert!(
            !server.sessions.borrow().can_accept,
            "premise: a dry pool must close the accept gate"
        );
        assert!(
            server.admission.accept_queue.is_empty(),
            "premise: the refused connection is gone"
        );

        // Another client arrives behind the closed gate: its listener only parks.
        let _client = TcpStream::connect_timeout(&socket_address, Duration::from_secs(5))
            .expect("the activated listener must complete a handshake");
        server.ready(listen_token, Ready::READABLE);
        assert!(
            server
                .admission
                .accept_ready
                .contains(&ListenToken(listen_token.0)),
            "premise: the readable listener must be parked while the gate is closed"
        );

        // While the pool is dry the gate stays closed, turn after turn.
        for _ in 0..3 {
            server.handle_remaining_readiness();
        }
        assert!(
            !server.sessions.borrow().can_accept && server.admission.accept_queue.is_empty(),
            "a gate closed for the pool must stay closed while no buffer is free"
        );

        // The streams end: every buffer is back, and no session has closed.
        drop(held);
        assert!(
            server.pool.borrow().available() >= BUFFERS_PER_SESSION,
            "premise: the pool can back a session again"
        );
        assert_eq!(
            server.sessions.borrow().nb_connections,
            5,
            "premise: the sessions are all still alive"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while server.admission.accept_queue.is_empty() && Instant::now() < deadline {
            server.handle_remaining_readiness();
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(
            server.admission.accept_queue.len(),
            1,
            "the gate was closed for the buffer pool and the pool has room again: the parked \
             connection must be accepted instead of waiting for one of the sessions to close"
        );
    }

    /// A gate closed at the connection cap keeps the hysteresis of
    /// `SessionManager::decr`: room in the buffer pool does not reopen it
    /// before the count is back under 90 % of `max_connections`.
    #[test]
    fn room_in_the_pool_does_not_reopen_a_gate_closed_at_the_connection_cap() {
        let (mut server, _listen_token, _address) = server_with_tcp_listener();
        let max_connections = server.sessions.borrow().max_connections;
        let threshold = (max_connections * 90 / 100).max(1);
        assert!(
            threshold < max_connections,
            "premise: the fixture leaves a band between the threshold and the cap"
        );

        for _ in 0..max_connections {
            server.sessions.borrow_mut().incr();
        }
        assert!(
            !server.sessions.borrow_mut().check_limits(),
            "premise: a worker at its cap must refuse"
        );
        assert!(
            server.pool.borrow().available() >= BUFFERS_PER_SESSION,
            "premise: the pool has room, the cap is what closed the gate"
        );

        // One short of the threshold from above: still in the band.
        {
            let mut sessions = server.sessions.borrow_mut();
            sessions.nb_connections = threshold;
        }
        server.handle_remaining_readiness();
        assert!(
            !server.sessions.borrow().can_accept,
            "at the threshold the gate must stay closed, as `decr` leaves it"
        );

        {
            let mut sessions = server.sessions.borrow_mut();
            sessions.nb_connections = threshold - 1;
        }
        server.handle_remaining_readiness();
        assert!(
            server.sessions.borrow().can_accept,
            "under the threshold, with room under every gate, the gate reopens"
        );
    }

    /// The pause `Worker::accept` sets after a failed `accept(2)` holds the
    /// deferred pass, and the pass resumes once it has elapsed. Without the
    /// pause a failure that persists is retried on every turn of the loop,
    /// with two `error!` lines each.
    ///
    /// To SEE THIS RED: make the `clock::now() < retry_at` test in
    /// `handle_remaining_readiness` never hold (`&& false`) — the first
    /// assertion fails with "a pass inside the retry pause must not accept".
    #[test]
    fn the_retry_pause_holds_the_deferred_accept_pass_until_it_elapses() {
        use std::{
            net::{SocketAddr, TcpStream},
            time::{Duration, Instant},
        };

        let (mut server, listen_token, address) = server_with_tcp_listener();
        let socket_address: SocketAddr = address.into();
        let _client = TcpStream::connect_timeout(&socket_address, Duration::from_secs(5))
            .expect("the activated listener must complete a handshake");

        server
            .admission
            .accept_ready
            .insert(ListenToken(listen_token.0));
        let paused_until = Instant::now() + Duration::from_secs(3600);
        server.admission.accept_retry_at = Some(paused_until);

        server.handle_remaining_readiness();

        assert!(
            server.admission.accept_queue.is_empty(),
            "a pass inside the retry pause must not accept"
        );
        assert_eq!(
            server.admission.accept_retry_at,
            Some(paused_until),
            "a pass inside the retry pause must leave the pause as it was"
        );
        assert!(
            server
                .admission
                .accept_ready
                .contains(&ListenToken(listen_token.0)),
            "the listener must stay armed through the pause"
        );

        server.admission.accept_retry_at = Some(Instant::now());
        let deadline = Instant::now() + Duration::from_secs(2);
        while server.admission.accept_queue.is_empty() && Instant::now() < deadline {
            server.handle_remaining_readiness();
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(
            server.admission.accept_queue.len(),
            1,
            "the pass must resume once the pause has elapsed"
        );
        assert_eq!(
            server.admission.accept_retry_at, None,
            "an elapsed pause must be cleared"
        );
    }

    /// A listener that holds no socket any more (here handed back, as an
    /// upgrade does) answers `accept` with `AcceptError::NoListenSocket`, not
    /// `AcceptError::IoError`: no retry can change that, so the token must
    /// leave `accept_ready` and no pause may be set. Re-arming it as a failed
    /// `accept(2)` would retry it, and log it, for as long as the worker lives.
    ///
    /// To SEE THIS RED: make `TcpProxy::accept` (`crates/proto/src/tcp.rs`) answer
    /// `AcceptError::IoError` instead of `AcceptError::NoListenSocket` for a
    /// listener whose socket is `None` — the token is then re-armed and the
    /// first assertion fails with "a listener with no socket must be dropped
    /// from the deferred accept pass".
    #[test]
    fn a_listener_with_no_socket_is_not_retried_after_a_failed_accept() {
        let (mut server, listen_token, _address) = server_with_tcp_listener();

        let handed_back = server.tcp.borrow_mut().give_back_listeners();
        assert_eq!(
            handed_back.len(),
            1,
            "premise: the listener held one activated socket"
        );
        server
            .admission
            .accept_ready
            .insert(ListenToken(listen_token.0));

        server.handle_remaining_readiness();

        assert!(
            server.admission.accept_ready.is_empty(),
            "a listener with no socket must be dropped from the deferred accept pass"
        );
        assert_eq!(
            server.admission.accept_retry_at, None,
            "a listener with no socket must not set the retry pause"
        );
    }
}
/// One `epoll_wait` result can hold events for a socket that closes while the
/// loop walks it, after another socket took its slab key, in another session
/// (sozu-proxy/sozu#1877) or in the same one. `Worker::ready_if_same_socket`
/// must deliver such an event to nobody.
#[cfg(test)]
mod event_owner_tests {
    use super::*;

    /// A session that closes on its first `ready` and frees its backend slot
    /// from `close`, as `TcpSession::close_backend` (`crates/proto/src/tcp.rs`) does.
    struct ClosingSession {
        sessions: Rc<RefCell<SessionManager>>,
        frontend: Token,
        backend: Token,
    }

    impl ProxySession for ClosingSession {
        fn protocol(&self) -> Protocol {
            Protocol::TCP
        }
        fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
            true
        }
        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            true
        }
        fn update_readiness(&mut self, _token: Token, _events: Ready) {}
        fn close(&mut self) {
            self.sessions.borrow_mut().slab.try_remove(self.backend.0);
        }
        fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
            false
        }
        fn last_event(&self) -> Instant {
            Instant::now()
        }
        fn print_session(&self) {}
        fn frontend_token(&self) -> Token {
            self.frontend
        }
    }

    /// A session whose first `ready` dials a backend, taking the slab's next
    /// vacant key as `TcpSession::connect_to_backend` (`crates/proto/src/tcp.rs`) does,
    /// and that records every token it is handed readiness for.
    struct DialingSession {
        sessions: Rc<RefCell<SessionManager>>,
        frontend: Token,
        backend: Option<Token>,
        delivered: Vec<Token>,
    }

    impl ProxySession for DialingSession {
        fn protocol(&self) -> Protocol {
            Protocol::TCP
        }
        fn ready(&mut self, session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
            if self.backend.is_none() {
                self.backend = Some(Token(self.sessions.borrow_mut().slab.insert(session)));
            }
            false
        }
        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            true
        }
        fn update_readiness(&mut self, token: Token, _events: Ready) {
            self.delivered.push(token);
        }
        fn close(&mut self) {}
        fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
            false
        }
        fn last_event(&self) -> Instant {
            Instant::now()
        }
        fn print_session(&self) {}
        fn frontend_token(&self) -> Token {
            self.frontend
        }
    }

    /// The batch of sozu-proxy/sozu#1877: the client's FIN on the first
    /// session's frontend, the first readiness of the second session, then
    /// the HUP of the first session's backend socket, in that order.
    ///
    /// To SEE THIS RED: make `Worker::ready_if_same_socket` call
    /// `self.ready(token, events)` unconditionally — the dialing session then
    /// receives the closed backend's HUP under its own backend token.
    #[test]
    fn an_event_of_a_closed_session_is_not_delivered_to_the_session_reusing_its_token() {
        let (mut server, _listen_token, _address) =
            super::accept_ready_tests::server_with_tcp_listener();
        let sessions = server.sessions.clone();

        let closing = Rc::new(RefCell::new(ClosingSession {
            sessions: sessions.clone(),
            frontend: Token(0),
            backend: Token(0),
        }));
        let dialing = Rc::new(RefCell::new(DialingSession {
            sessions: sessions.clone(),
            frontend: Token(0),
            backend: None,
            delivered: Vec::new(),
        }));
        {
            let mut sessions = sessions.borrow_mut();
            let closing_session: Rc<RefCell<dyn ProxySession>> = closing.clone();
            let frontend = Token(sessions.slab.insert(closing_session.clone()));
            let backend = Token(sessions.slab.insert(closing_session));
            let mut closing = closing.borrow_mut();
            closing.frontend = frontend;
            closing.backend = backend;
            let dialing_session: Rc<RefCell<dyn ProxySession>> = dialing.clone();
            dialing.borrow_mut().frontend = Token(sessions.slab.insert(dialing_session));
            sessions.incr();
            sessions.incr();
        }
        let closed_frontend = closing.borrow().frontend;
        let closed_backend = closing.borrow().backend;
        let dialing_frontend = dialing.borrow().frontend;

        let batch = [
            (closed_frontend, Ready::READABLE | Ready::HUP),
            (dialing_frontend, Ready::READABLE | Ready::WRITABLE),
            (
                closed_backend,
                Ready::READABLE | Ready::WRITABLE | Ready::HUP,
            ),
        ];
        assert_eq!(server.turn(batch), AfterTurn::Wait);

        assert_eq!(
            dialing.borrow().backend,
            Some(closed_backend),
            "precondition: the dial must reuse the key the closed session freed in this batch"
        );
        assert!(
            !sessions.borrow().slab.contains(closed_frontend.0),
            "the closed session must have left the slab"
        );
        assert_eq!(
            dialing.borrow().delivered,
            vec![dialing_frontend],
            "the closed backend's HUP must not reach the session that reused its token"
        );
    }

    /// A session whose first `ready` closes its backend socket and dials
    /// another backend, as the mux does for an HTTP/2 client that resets a
    /// request and sends another one in the same segment. It records every
    /// token it is handed readiness for.
    struct RedialingSession {
        sessions: Rc<RefCell<SessionManager>>,
        frontend: Token,
        backend: Token,
        redialed: bool,
        delivered: Vec<Token>,
    }

    impl ProxySession for RedialingSession {
        fn protocol(&self) -> Protocol {
            Protocol::HTTP
        }
        fn ready(&mut self, session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
            if !self.redialed {
                let mut sessions = self.sessions.borrow_mut();
                sessions.slab.remove(self.backend.0);
                self.backend = Token(sessions.slab.insert(session));
                self.redialed = true;
            }
            false
        }
        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            true
        }
        fn update_readiness(&mut self, token: Token, _events: Ready) {
            self.delivered.push(token);
        }
        fn close(&mut self) {}
        fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
            false
        }
        fn last_event(&self) -> Instant {
            Instant::now()
        }
        fn print_session(&self) {}
        fn frontend_token(&self) -> Token {
            self.frontend
        }
    }

    /// The same batch within one session: the first event makes it close a
    /// backend socket and dial another backend, the second is the HUP of the
    /// socket it has just closed. The mux took that HUP for a dial that the
    /// new backend refused, and stopped using a healthy backend for a while,
    /// whichever client asked for it.
    ///
    /// To SEE THIS RED: make `SessionSlab::was_polled`
    /// (`crates/proto/src/session_slab.rs`) answer
    /// `self.sessions.contains(token.0)` — the session then receives the HUP
    /// under the token of its new backend.
    #[test]
    fn an_event_of_a_closed_backend_is_not_delivered_to_the_next_backend_of_its_session() {
        let (mut server, _listen_token, _address) =
            super::accept_ready_tests::server_with_tcp_listener();
        let sessions = server.sessions.clone();

        let redialing = Rc::new(RefCell::new(RedialingSession {
            sessions: sessions.clone(),
            frontend: Token(0),
            backend: Token(0),
            redialed: false,
            delivered: Vec::new(),
        }));
        let (frontend, closed_backend) = {
            let mut sessions = sessions.borrow_mut();
            let session: Rc<RefCell<dyn ProxySession>> = redialing.clone();
            let frontend = Token(sessions.slab.insert(session.clone()));
            let backend = Token(sessions.slab.insert(session));
            let mut redialing = redialing.borrow_mut();
            redialing.frontend = frontend;
            redialing.backend = backend;
            sessions.incr();
            (frontend, backend)
        };

        sessions.borrow_mut().slab.begin_turn();
        server.ready_if_same_socket(frontend, Ready::READABLE);
        assert_eq!(
            redialing.borrow().backend,
            closed_backend,
            "precondition: the dial must reuse the key the session freed in this batch"
        );
        server.ready_if_same_socket(
            closed_backend,
            Ready::READABLE | Ready::WRITABLE | Ready::HUP,
        );
        assert_eq!(
            redialing.borrow().delivered,
            vec![frontend],
            "the closed backend's HUP must not reach the backend that took its token"
        );

        sessions.borrow_mut().slab.begin_turn();
        server.ready_if_same_socket(closed_backend, Ready::WRITABLE);
        assert_eq!(
            redialing.borrow().delivered,
            vec![frontend, closed_backend],
            "the new backend's own events, from the next epoll result on, must reach it"
        );
    }
}
/// A session a `CloseSessions` request left draining can close on its own
/// before `Worker::drive_closing_sessions` revisits it, and another session
/// then takes its slab key. The watcher must leave the new tenant alone.
#[cfg(test)]
mod closing_sessions_tests {
    use std::cell::Cell;

    use super::*;

    /// A session whose `shutting_down` answer is scripted and whose `close`
    /// is counted.
    struct ScriptedSession {
        frontend: Token,
        can_close_now: bool,
        closed: Rc<Cell<bool>>,
    }

    impl ProxySession for ScriptedSession {
        fn protocol(&self) -> Protocol {
            Protocol::HTTP
        }
        fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
            false
        }
        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            self.can_close_now
        }
        fn update_readiness(&mut self, _token: Token, _events: Ready) {}
        fn close(&mut self) {
            self.closed.set(true);
        }
        fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
            false
        }
        fn last_event(&self) -> Instant {
            Instant::now()
        }
        fn print_session(&self) {}
        fn frontend_token(&self) -> Token {
            self.frontend
        }
    }

    fn insert_scripted(
        server: &Server,
        can_close_now: bool,
    ) -> (Token, Rc<RefCell<dyn ProxySession>>, Rc<Cell<bool>>) {
        let closed = Rc::new(Cell::new(false));
        let mut sessions = server.sessions.borrow_mut();
        let entry = sessions.slab.vacant_entry();
        let token = Token(entry.key());
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(ScriptedSession {
            frontend: token,
            can_close_now,
            closed: closed.clone(),
        }));
        entry.insert(session.clone());
        sessions.incr();
        (token, session, closed)
    }

    /// The draining session (closable by now) leaves the slab (its `Rc` is
    /// still held, so its `Weak` still upgrades) and an unrelated session
    /// takes the same key. Draining must not close it.
    ///
    /// To SEE THIS RED: make `still_there` true in `open`
    /// (`crates/proto/src/turn.rs`), so a live `Weak` alone selects the
    /// token -- the unrelated session is then closed and removed.
    #[test]
    fn a_draining_sessions_reused_slab_key_is_not_closed() {
        let (mut server, _listen_token, _address) =
            super::accept_ready_tests::server_with_tcp_listener();

        let (token, draining, draining_closed) = insert_scripted(&server, true);
        server.closing_sessions.push(&draining);

        // The draining session closed by itself; an unrelated one reuses its key.
        server.sessions.borrow_mut().slab.remove(token.0);
        let (reused, unrelated, unrelated_closed) = insert_scripted(&server, true);
        assert_eq!(reused, token, "precondition: the slab must reuse the key");
        assert!(
            !Rc::ptr_eq(&draining, &unrelated),
            "precondition: the two sessions are distinct"
        );

        server.drive_closing_sessions();

        assert!(
            server.sessions.borrow().slab.contains(token.0),
            "the unrelated session that reused the key must stay in the slab"
        );
        assert!(
            !unrelated_closed.get() && !draining_closed.get(),
            "neither session may be closed by the stale watch"
        );
        assert!(
            server.closing_sessions.is_empty(),
            "the stale watch must be dropped, not kept"
        );
    }

    /// Positive twin: the same session still in its slot, once able to close,
    /// is closed and unwatched.
    #[test]
    fn a_draining_session_still_in_its_slot_is_closed_when_ready() {
        let (mut server, _listen_token, _address) =
            super::accept_ready_tests::server_with_tcp_listener();

        let (token, session, closed) = insert_scripted(&server, true);
        server.closing_sessions.push(&session);

        server.drive_closing_sessions();

        assert!(
            closed.get(),
            "a still-owned closable session must be closed"
        );
        assert!(!server.sessions.borrow().slab.contains(token.0));
        assert!(server.closing_sessions.is_empty());
    }
}
/// The backend connections that no session holds, and what a worker does about them:
/// [`IdleBackends`] has the tests of each close.
#[cfg(test)]
mod idle_backends_tests {
    use std::{
        cell::RefMut,
        fs::File,
        io::{ErrorKind, Read, Write},
        net::{Shutdown, TcpListener as StdTcpListener, TcpStream as StdTcpStream, UdpSocket},
        os::{fd::AsRawFd, unix::net::UnixListener},
        process::Command,
    };

    use rusty_ulid::Ulid;
    use sozu_command::{
        config::ListenerBuilder,
        proto::command::{
            CloseSessions, EventKind, HealthCheckConfig, PathRule, QueryMetricsOptions,
            RequestHttpFrontend, RequestTcpFrontend, RequestUdpFrontend, SetHealthCheck,
            SocketAddress, SoftStop, response_content::ContentType,
        },
    };

    use super::{
        listener_lifecycle_tests::{bare_server, bare_server_with_command_channel},
        silent_connection_tests::http_worker,
        soft_stop_drain_tests::insert_pipe,
        *,
    };
    use crate::{
        network::MioNetwork,
        protocol::mux::{
            PoolBufferSource,
            connection::Connection,
            idle_backends::tests::{gauges, kept_alive, link_to},
        },
        testing::provide_port,
        transport::HttpStream,
        turn::EVENTS_PER_TURN,
    };

    const CLUSTER: &str = "idle-worker";
    const REQUEST: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
    const RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    type Idle = IdleBackends<Named<MioNetwork>>;
    type Open = Connection<Named<MioNetwork>>;

    /// A worker, a cluster of it, and the server that its backend `a` is.
    struct Fixture {
        server: Server,
        listener: StdTcpListener,
    }

    impl Fixture {
        fn new(server: Server) -> Fixture {
            METRICS.with(|metrics| {
                let mut metrics = metrics.borrow_mut();
                // Those of the thread, which may have had another worker.
                metrics.clear_local();
                metrics.set_up_detail(MetricDetailLevel::Backend);
            });
            let listener = StdTcpListener::bind("127.0.0.1:0").expect("a free port");
            let mut fixture = Fixture { server, listener };
            fixture.order(RequestType::AddCluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                ..Default::default()
            }));
            let backend = fixture.add_backend(None);
            fixture.order(RequestType::AddBackend(backend));
            fixture.server.start();
            fixture
        }

        fn address(&self) -> SocketAddr {
            self.listener.local_addr().expect("a bound socket")
        }

        fn add_backend(&self, max_connections: Option<u32>) -> AddBackend {
            AddBackend {
                cluster_id: CLUSTER.to_owned(),
                backend_id: "a".to_owned(),
                address: self.address().into(),
                max_connections,
                ..Default::default()
            }
        }

        fn remove_backend(&self) -> RequestType {
            RequestType::RemoveBackend(RemoveBackend {
                cluster_id: CLUSTER.to_owned(),
                backend_id: "a".to_owned(),
                address: self.address().into(),
            })
        }

        /// Give the worker `order`, which it accepts. Returns how often it said since the
        /// last one that nobody uses a removed backend any more.
        #[track_caller]
        fn order(&mut self, order: RequestType) -> usize {
            self.server.notify(WorkerRequest {
                id: "order".to_owned(),
                content: order.into(),
            });
            let answers = |answer: &&WorkerResponse| answer.id == "order";
            QUEUE.with(|queue| {
                let queue = queue.borrow();
                let answers: Vec<_> = queue.iter().filter(answers).collect();
                assert!(
                    matches!(answers[..], [one] if one.status == ResponseStatus::Ok as i32),
                    "one answer, and it is ok: {answers:?}"
                );
            });
            self.backends_out_of_use()
        }

        /// How often the worker said, since the last look, that nobody uses a removed
        /// backend any more.
        fn backends_out_of_use(&self) -> usize {
            let is_said = |response: &WorkerResponse| {
                let content = response
                    .content
                    .as_ref()
                    .and_then(|c| c.content_type.as_ref());
                matches!(content, Some(ContentType::Event(event))
                    if event.kind == EventKind::RemovedBackendHasNoConnections as i32)
            };
            QUEUE.with(|queue| queue.borrow_mut().drain(..).filter(is_said).count())
        }

        fn backend(&self) -> Rc<RefCell<Backend>> {
            let backends = self.server.backends.borrow();
            let backend = backends.find_backend(CLUSTER, "a", &self.address());
            backend.expect("the cluster has its backend")
        }

        fn idle(&self) -> RefMut<'_, Idle> {
            self.server.idle_backends.borrow_mut()
        }

        /// What the sockets report during a short wait.
        fn wait(&mut self) -> Vec<(Token, Ready)> {
            let mut events = mio::Events::with_capacity(16);
            let wait = Some(Duration::from_millis(10));
            self.server.poll.poll(&mut events, wait).expect("a wait");
            let events = events.iter();
            let events = events.map(|event| (Token(event.token().0), Ready::from(event)));
            events.collect()
        }

        /// Enough turns for all that the peers did.
        fn turns(&mut self) {
            for _ in 0..10 {
                let events = self.wait();
                assert_eq!(self.server.turn(events), AfterTurn::Wait);
            }
        }

        /// Open a connection of `session` to the backend, which has served a request.
        /// Returns the end of the backend too.
        fn open(&self, session: &SharedSession) -> (Token, Open, StdTcpStream) {
            let address = self.address();
            let socket = StdTcpStream::connect(address).expect("the backend listens");
            socket
                .set_nonblocking(true)
                .expect("a socket that may not block");
            let (peer, _) = self.listener.accept().expect("the worker connected");
            let socket = crate::socket::MioStream::from_std(socket);
            let socket = socket.named(Ulid::generate(), Some(address));
            let sessions = self.server.sessions();
            let (token, connection) =
                kept_alive(sessions, session, &self.backend(), CLUSTER, socket);
            (token, connection, peer)
        }

        /// Have a connection to the backend come to rest. Returns the end of the backend
        /// too.
        fn rest(&self) -> (Token, StdTcpStream) {
            let last_session: SharedSession = Rc::new(RefCell::new(ListenSession {
                protocol: Protocol::HTTP,
            }));
            let (token, connection, peer) = self.open(&last_session);
            self.check_in(token, connection);
            (token, peer)
        }

        fn check_in(&self, token: Token, connection: Open) {
            let expires = Instant::now() + Duration::from_secs(3600);
            let idle = self.server.idle_backends();
            IdleBackends::check_in(idle, &self.backend(), None, token, expires, connection);
        }

        /// Have the worker listen to HTTP clients, for the cluster. An HTTP/2 client does not
        /// have to ask for it.
        fn listen_http(&mut self) -> SocketAddr {
            let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let mut listener = ListenerBuilder::new_http(address);
            listener.with_h2c_prior_knowledge(true);
            for order in [
                RequestType::AddHttpListener(listener.to_http(None).expect("a listener")),
                RequestType::ActivateListener(ActivateListener {
                    interface: None,
                    address,
                    proxy: ListenerType::Http as i32,
                    from_scm: false,
                }),
                RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some(CLUSTER.to_owned()),
                    address,
                    hostname: "localhost".to_owned(),
                    path: PathRule::prefix("/"),
                    ..Default::default()
                }),
            ] {
                self.order(order);
            }
            self.listener.set_nonblocking(true).expect("a socket");
            address.into()
        }

        /// A client of the worker, which never waits long for an answer.
        fn connect(&mut self, address: SocketAddr) -> StdTcpStream {
            let client = StdTcpStream::connect(address).expect("the worker listens");
            let wait = Some(Duration::from_millis(20));
            client.set_read_timeout(wait).expect("a read timeout");
            self.turns();
            client
        }

        /// The backend answers [`RESPONSE`] to `client` on a new connection, which is
        /// returned. The client reads it, and may ask again.
        #[track_caller]
        fn serve(&mut self, client: &mut StdTcpStream) -> StdTcpStream {
            let (mut peer, _) = self.listener.accept().expect("a new connection");
            peer.set_nonblocking(false).expect("a socket");
            let mut request = [0; 1024];
            let read = peer.read(&mut request).expect("the request");
            let request = String::from_utf8_lossy(&request[..read]);
            let (_method, rest) = request.split_once(' ').expect("a request line");
            assert!(rest.starts_with("/ HTTP/1.1\r\n"), "{request}");
            peer.write_all(RESPONSE.as_bytes()).expect("it is sent");
            self.turns();
            let mut got = Vec::new();
            let end = client.read_to_end(&mut got).map_err(|error| error.kind());
            assert_eq!(end, Err(ErrorKind::WouldBlock), "the client may ask again");
            let got = String::from_utf8(got).expect("text");
            let lines = got.split_inclusive("\r\n");
            let lines = lines.filter(|line| !line.starts_with("Sozu-Id: "));
            assert_eq!(lines.collect::<String>(), RESPONSE);
            peer
        }

        #[track_caller]
        fn assert_nothing_is_left(&self) {
            assert!(self.idle().is_empty());
            assert_eq!(self.server.sessions().borrow().idle_slots(), 0);
            assert_eq!(connections_counted(), [], "nothing is open");
        }
    }

    /// The gauges that count the connections to backends, those that are zero left out.
    fn connections_counted() -> Vec<(String, u64)> {
        let counts = [
            names::backend::CONNECTIONS,
            names::backend::POOL_SIZE,
            names::backend::POOL_IDLE,
            names::backend::CONNECTIONS_PER_BACKEND,
        ];
        let is_one = |(name, _): &(String, u64)| counts.iter().any(|count| name.ends_with(count));
        gauges().into_iter().filter(is_one).collect()
    }

    /// How many backends of the cluster have metrics.
    fn backends_with_metrics() -> usize {
        let query = QueryMetricsOptions::default();
        let answer = METRICS.with(|metrics| metrics.borrow_mut().query(&query));
        let answer = answer.expect("a worker answers with its metrics");
        let Some(ContentType::WorkerMetrics(worker)) = answer.content_type else {
            panic!("a worker answers with its metrics");
        };
        worker.clusters[CLUSTER].backends.len()
    }

    /// Whether the worker closed the connection that `peer` is the other end of.
    fn is_closed(mut peer: &StdTcpStream) -> bool {
        let wait = Some(Duration::from_millis(200));
        peer.set_read_timeout(wait).expect("a read timeout");
        match peer.read(&mut [0]) {
            Ok(read) => read == 0,
            Err(error) => !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        }
    }

    /// The connection that a session got from those at rest.
    type Taken = Rc<RefCell<Option<(Token, Open)>>>;

    /// A session that does one thing when it runs for the first time.
    struct OnceSession {
        frontend: Token,
        work: Option<Box<dyn FnOnce(SharedSession)>>,
        /// What it was told of.
        heard: Vec<Token>,
    }

    impl OnceSession {
        fn insert(fixture: &Fixture) -> (Token, Rc<RefCell<OnceSession>>) {
            let session = Rc::new(RefCell::new(OnceSession {
                frontend: Token(0),
                work: None,
                heard: Vec::new(),
            }));
            let shared: SharedSession = session.clone();
            let mut sessions = fixture.server.sessions().borrow_mut();
            let frontend = Token(sessions.slab.insert(shared));
            sessions.incr();
            session.borrow_mut().frontend = frontend;
            (frontend, session)
        }

        /// One that asks for a connection at rest. What it gets is in the last result.
        fn takes_one(fixture: &Fixture) -> (Token, Rc<RefCell<OnceSession>>, Taken) {
            let (frontend, taker) = OnceSession::insert(fixture);
            let idle = Rc::clone(fixture.server.idle_backends());
            let backend = fixture.backend();
            let taken = Taken::default();
            let its = Rc::clone(&taken);
            taker.borrow_mut().work = Some(Box::new(move |session| {
                let link = link_to(&backend, Instant::now());
                let mut buffers = PoolBufferSource::new(std::rc::Weak::new());
                let mut idle = idle.borrow_mut();
                *its.borrow_mut() = idle.check_out(&backend, &session, false, &link, &mut buffers);
            }));
            (frontend, taker, taken)
        }
    }

    impl ProxySession for OnceSession {
        fn protocol(&self) -> Protocol {
            Protocol::HTTP
        }
        fn ready(&mut self, session: SharedSession) -> SessionIsToBeClosed {
            if let Some(work) = self.work.take() {
                work(session);
            }
            false
        }
        fn update_readiness(&mut self, token: Token, _events: Ready) {
            self.heard.push(token);
        }
        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            true
        }
        fn close(&mut self) {}
        fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
            false
        }
        fn last_event(&self) -> Instant {
            Instant::now()
        }
        fn print_session(&self) {}
        fn frontend_token(&self) -> Token {
            self.frontend
        }
    }

    /// In one result of the wait, the last event of a session and the close of its
    /// backend: the first gives the connection back, and the second is for the pool,
    /// which closes it. A turn later, a session takes a connection before its event
    /// comes, and hears of it.
    ///
    /// To SEE THIS RED: have `SessionSlab::set_owner` (`crates/proto/src/session_slab.rs`)
    /// call `SessionSlab::replace`. Nobody hears that the backend closed.
    #[test]
    fn an_event_of_the_turn_goes_to_the_new_owner_of_the_connection() {
        let mut fixture = Fixture::new(bare_server());
        let (frontend, giver) = OnceSession::insert(&fixture);
        let shared: SharedSession = giver.clone();
        let (given, connection, peer) = fixture.open(&shared);
        let (idle, backend) = (Rc::clone(fixture.server.idle_backends()), fixture.backend());
        let its_idle = Rc::clone(&idle);
        giver.borrow_mut().work = Some(Box::new(move |_| {
            let expires = Instant::now() + Duration::from_secs(3600);
            IdleBackends::check_in(&its_idle, &backend, None, given, expires, connection);
        }));
        drop(peer);
        let events = [
            (frontend, Ready::READABLE),
            (given, Ready::READABLE | Ready::HUP),
        ];
        assert_eq!(fixture.server.turn(events), AfterTurn::Wait);
        assert_eq!(
            giver.borrow().heard,
            [frontend],
            "it gave the other one back"
        );
        assert!(giver.borrow().work.is_none(), "premise: it ran");
        fixture.assert_nothing_is_left();

        let (rested, _peer) = fixture.rest();
        let (frontend, taker, taken) = OnceSession::takes_one(&fixture);
        let events = [(frontend, Ready::READABLE), (rested, Ready::READABLE)];
        assert_eq!(fixture.server.turn(events), AfterTurn::Wait);
        assert!(taken.borrow().is_some(), "premise: it got the connection");
        assert_eq!(taker.borrow().heard, [frontend, rested]);
    }

    /// A request comes in the turn that says that a connection at rest ended. Its session
    /// runs first, and does not get that connection: the worker heard of its end before it
    /// ran anybody.
    ///
    /// To SEE THIS RED: drop the call of `IdleBackends::begin_turn` from `Worker::turn`.
    #[test]
    fn a_request_does_not_get_a_connection_that_ends_in_its_turn() {
        for ends in [false, true] {
            let mut fixture = Fixture::new(bare_server());
            let (rested, peer) = fixture.rest();
            let (frontend, taker, taken) = OnceSession::takes_one(&fixture);
            let mut events = vec![(frontend, Ready::READABLE)];
            if ends {
                drop(peer);
                events.push((rested, Ready::READABLE | Ready::HUP));
            }
            assert_eq!(fixture.server.turn(events), AfterTurn::Wait);
            assert!(taker.borrow().work.is_none(), "premise: it ran");
            assert_eq!(taken.borrow().is_some(), !ends, "the backend ends: {ends}");
        }
    }

    /// A backend resets a connection at rest, behind the start of a response to nobody, once
    /// the worker knows that somebody asks. The request cannot leave on that connection: it
    /// goes on a new one, and its client reads one response, without a word of the first.
    ///
    /// To SEE THIS RED: in `Stream::relink` (`crates/proto/src/protocol/mux/stream.rs`),
    /// leave `Stream::back` as it is. The client gets the two heads in one.
    #[test]
    fn a_request_that_a_connection_at_rest_loses_gets_nothing_of_it() {
        let (server, _main) = bare_server_with_command_channel(1000, 10000);
        let mut fixture = Fixture::new(server);
        let address = fixture.listen_http();
        let mut first = fixture.connect(address);
        first.write_all(REQUEST).expect("it is sent");
        fixture.turns();
        let mut peer = fixture.serve(&mut first);
        assert_eq!(fixture.idle().len(), 1, "premise: it is at rest");

        let mut second = fixture.connect(address);
        second.write_all(REQUEST).expect("it is sent");
        let events = fixture.wait();
        assert_eq!(
            events.len(),
            1,
            "premise: only the client speaks: {events:?}"
        );
        peer.write_all(b"HTTP/1.1 200 OK\r\nX-Stray: ")
            .expect("it is sent");
        let peer = socket2::Socket::from(peer);
        peer.set_linger(Some(Duration::ZERO)).expect("a reset");
        drop(peer);
        assert_eq!(fixture.server.turn(events), AfterTurn::Wait);
        assert!(
            fixture.idle().is_empty(),
            "premise: it took the one at rest"
        );
        fixture.turns();
        fixture.serve(&mut second);
    }

    /// A client over HTTP/2 makes room for an answer that its backend gave long ago, another
    /// one asks, and the backend sends something for nobody: all in one result of the wait.
    /// The session of the first client gives the connection back, and the second one wants
    /// it, before its event comes. It gets a new one, and reads the answer to its request.
    ///
    /// To SEE THIS RED: in `IdleBackends::check_out`
    /// (`crates/proto/src/protocol/mux/idle_backends.rs`), hear no connection of this turn.
    /// The second client reads the answer to nobody.
    #[test]
    fn a_connection_given_and_taken_in_a_turn_brings_nothing_along() {
        /// The preface, SETTINGS whose `INITIAL_WINDOW_SIZE` is 0, and a GET of `/` on
        /// `localhost`.
        const ASKS: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\
            \x00\x00\x06\x04\x00\x00\x00\x00\x00\x00\x04\x00\x00\x00\x00\
            \x00\x00\x0e\x01\x05\x00\x00\x00\x01\x82\x86\x84\x41\x09localhost";
        const MAKES_ROOM: &[u8] = b"\x00\x00\x04\x08\x00\x00\x00\x00\x01\x00\x00\xff\xff";
        const FOR_NOBODY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nSTRAY!";
        let (server, _main) = bare_server_with_command_channel(1000, 10000);
        let mut fixture = Fixture::new(server);
        let address = fixture.listen_http();
        let mut slow = fixture.connect(address);
        slow.write_all(ASKS).expect("it is sent");
        fixture.turns();
        let (mut peer, _) = fixture.listener.accept().expect("a new connection");
        peer.set_nonblocking(false).expect("a socket");
        assert!(peer.read(&mut [0; 1024]).expect("the request") > 0);
        peer.write_all(RESPONSE.as_bytes()).expect("it is sent");
        fixture.turns();
        assert!(
            fixture.idle().is_empty(),
            "premise: an answer is on its way"
        );

        let mut second = fixture.connect(address);
        slow.write_all(MAKES_ROOM).expect("it is sent");
        second.write_all(REQUEST).expect("it is sent");
        peer.write_all(FOR_NOBODY).expect("it is sent");
        let mut events = fixture.wait();
        events.sort_by_key(|(token, _)| token.0);
        assert_eq!(events.len(), 3, "premise: all of them speak: {events:?}");
        // The connection to the backend was opened between those of the two clients.
        events.swap(1, 2);
        assert_eq!(fixture.server.turn(events), AfterTurn::Wait);
        fixture.turns();
        fixture.serve(&mut second);
        assert_eq!(fixture.idle().len(), 1, "only the new one is left");
    }

    /// A wait gives all the events that one can, and leaves that of a connection at rest for
    /// the next. Its backend sent something for nobody, or closed it, before a client asks:
    /// the request goes on a new connection, and its client reads the answer to it. When the
    /// backend said nothing, the request goes on the connection at rest.
    ///
    /// To SEE THIS RED: in `IdleBackends::begin_turn`
    /// (`crates/proto/src/protocol/mux/idle_backends.rs`), take no note of a full wait. The
    /// first client reads the answer to nobody, and the second one gets a 502.
    #[test]
    fn a_connection_whose_event_waits_for_the_next_turn_is_heard_first() {
        const FOR_NOBODY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nSTRAY!";
        const POST: &[u8] = b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\nhi";
        /// What the backend does with its connection at rest.
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Does {
            Speak,
            Close,
            Nothing,
        }
        for (does, request) in [
            (Does::Speak, REQUEST),
            (Does::Close, POST),
            (Does::Nothing, REQUEST),
        ] {
            let (server, _main) = bare_server_with_command_channel(1000, 10000);
            let mut fixture = Fixture::new(server);
            let address = fixture.listen_http();
            let mut first = fixture.connect(address);
            first.write_all(REQUEST).expect("it is sent");
            fixture.turns();
            let mut peer = fixture.serve(&mut first);
            assert_eq!(fixture.idle().len(), 1, "premise: it is at rest");
            let mut second = fixture.connect(address);

            second.write_all(request).expect("it is sent");
            let asks = fixture.wait();
            assert_eq!(asks.len(), 1, "premise: a client asks: {asks:?}");
            // Its event stays with the kernel, as one that a full wait leaves does.
            match does {
                Does::Speak => peer.write_all(FOR_NOBODY).expect("it is sent"),
                Does::Close => peer.shutdown(Shutdown::Both).expect("it is open"),
                Does::Nothing => {}
            }
            let (others, _) = OnceSession::insert(&fixture);
            let others = std::iter::repeat_n((others, Ready::READABLE), EVENTS_PER_TURN - 1);
            let after = fixture.server.turn(others.chain(asks));
            assert_eq!(after, AfterTurn::Wait, "{does:?}");
            fixture.turns();
            if does == Does::Nothing {
                let mut got = [0; 1024];
                let read = peer.read(&mut got).expect("the request");
                assert!(got[..read].starts_with(b"GET / HTTP/1.1\r\n"));
                let another = fixture.listener.accept().map_err(|error| error.kind());
                assert_eq!(another.err(), Some(ErrorKind::WouldBlock), "a dial");
                continue;
            }
            fixture.serve(&mut second);
            assert_eq!(fixture.idle().len(), 1, "only the new one is left");
        }
    }

    /// A client that stays does not keep the backends that served it. One that is removed
    /// is out of use with its last connection, which was at rest: the worker says so at
    /// once, and once.
    ///
    /// To SEE THIS RED: in `BackendRegistry::release_unused`
    /// (`crates/proto/src/protocol/mux/mod.rs`), return at once. The worker says it when the
    /// client leaves.
    #[test]
    fn a_client_that_stays_does_not_keep_a_removed_backend() {
        let (server, _main) = bare_server_with_command_channel(1000, 10000);
        let mut fixture = Fixture::new(server);
        let address = fixture.listen_http();
        let mut client = fixture.connect(address);
        client.write_all(REQUEST).expect("it is sent");
        fixture.turns();
        let _peer = fixture.serve(&mut client);
        assert_eq!(fixture.idle().len(), 1, "premise: it is at rest");
        let backend = Rc::downgrade(&fixture.backend());
        assert!(backend.strong_count() > 0, "premise: it is configured");

        let removal = fixture.remove_backend();
        assert_eq!(fixture.order(removal), 1, "nobody uses it any more");
        assert_eq!(backend.strong_count(), 0, "neither does the client");

        drop(client);
        fixture.turns();
        assert_eq!(fixture.backends_out_of_use(), 0, "it was said already");
        fixture.assert_nothing_is_left();
    }

    /// No connection was at rest for longer than a session may be silent. The first one that
    /// comes to rest then does not make a zombie of the pool.
    ///
    /// To SEE THIS RED: have neither `IdleBackends::begin_turn` nor `IdleBackends::tend`
    /// note the time of the turn.
    #[test]
    fn a_pool_that_was_empty_for_long_is_no_zombie() {
        const LONG: Duration = Duration::from_millis(50);
        let mut fixture = Fixture::new(bare_server());
        fixture.server.zombie_check_interval = LONG;
        let (frontend, giver) = OnceSession::insert(&fixture);
        let shared: SharedSession = giver.clone();
        let (given, connection, _peer) = fixture.open(&shared);
        let (idle, backend) = (Rc::clone(fixture.server.idle_backends()), fixture.backend());
        giver.borrow_mut().work = Some(Box::new(move |_| {
            let expires = Instant::now() + Duration::from_secs(3600);
            IdleBackends::check_in(&idle, &backend, None, given, expires, connection);
        }));
        std::thread::sleep(2 * LONG);
        let before = fixture.server.last_zombie_check;
        let events = [(frontend, Ready::READABLE)];
        assert_eq!(fixture.server.turn(events), AfterTurn::Wait);
        assert!(fixture.server.last_zombie_check > before, "premise");
        assert_eq!(fixture.idle().len(), 1, "premise: it is at rest");
        assert!(fixture.server.sessions().borrow().slab.contains(given.0));
    }

    /// A soft stop waits for the sessions. Those that are left may still take a connection
    /// at rest, so these stay open, and close with the last session: the worker waits for
    /// none of them.
    ///
    /// To SEE THIS RED: in `Worker::shut_down_sessions`, compare the length of the slab
    /// instead of `SessionManager::slots_besides_idle`. The stop never ends.
    #[test]
    fn a_soft_stop_ends_with_connections_at_rest() {
        let mut fixture = Fixture::new(bare_server());
        let (_, first) = fixture.rest();
        let (_, second) = fixture.rest();
        let long = Some(Duration::from_secs(3600));
        let (client, _) = insert_pipe(&fixture.server, DrainedSession::Tcp, long);
        fixture.server.shutting_down = Some("soft".to_owned());
        fixture.server.notify_proxys(WorkerRequest {
            id: "soft".to_owned(),
            content: RequestType::SoftStop(SoftStop {}).into(),
        });

        assert_eq!(fixture.server.turn([]), AfterTurn::Wait, "a client is left");
        assert_eq!(fixture.idle().len(), 2, "a session may need them");
        let clients = HashSet::from([client]);
        fixture
            .server
            .shut_down_sessions_by_frontend_tokens(clients);
        assert_eq!(fixture.server.turn([]), AfterTurn::Stop);
        assert!(is_closed(&first) && is_closed(&second));
        fixture.assert_nothing_is_left();
    }

    /// A worker that leaves at once closes them too, before its last metrics leave.
    #[test]
    fn a_worker_that_leaves_closes_the_connections_at_rest() {
        let (server, main) = bare_server_with_command_channel(1000, 10000);
        let mut fixture = Fixture::new(server);
        let (_, peer) = fixture.rest();
        assert_eq!(fixture.server.turn([]), AfterTurn::Wait);
        assert!(!is_closed(&peer), "premise: it is at rest");
        let counted = gauges().remove(names::backend::POOL_IDLE);
        assert_eq!(counted, Some(1), "the turn says so");

        drop(main);
        let gone = [(Token(0), Ready::HUP)];
        assert_eq!(fixture.server.turn(gone), AfterTurn::Stop);
        assert!(is_closed(&peer));
        fixture.assert_nothing_is_left();
    }

    /// An order wipes the metrics while no connection moves. The gauge says again how many
    /// are at rest from the next turn on.
    ///
    /// To SEE THIS RED: drop the call of `IdleBackends::forget_published`
    /// (`crates/proto/src/protocol/mux/idle_backends.rs`) from `Worker::notify`.
    #[test]
    fn metrics_that_an_order_wipes_count_the_connections_at_rest_again() {
        let mut fixture = Fixture::new(bare_server());
        let counted = || gauges().remove(names::backend::POOL_IDLE);
        let _rested = fixture.rest();
        assert_eq!(fixture.server.turn([]), AfterTurn::Wait);
        assert_eq!(counted(), Some(1), "premise: the turn says so");

        let wipe = RequestType::ConfigureMetrics(MetricsConfiguration::Clear as i32);
        fixture.order(wipe);
        assert_eq!(counted(), None, "premise: the order wipes it");
        assert_eq!(fixture.server.turn([]), AfterTurn::Wait);
        assert_eq!(counted(), Some(1));
    }

    /// Removing a backend closes its connections at rest. The worker says once that nobody
    /// uses it any more, at the order or as soon as the last session that uses it ends.
    ///
    /// To SEE THIS RED: drop the call of `Worker::settle_idle_backends` from
    /// `Worker::remove_backend`. The connection at rest keeps the backend, and nothing is
    /// said. Or make it once the metrics of the backend are gone: they come back.
    #[test]
    fn a_removed_backend_says_once_that_nobody_uses_it() {
        for is_used in [false, true] {
            let mut fixture = Fixture::new(bare_server());
            let (_, at_rest) = fixture.rest();
            assert_eq!(connections_counted().len(), 3, "premise: it is counted");
            assert_eq!(backends_with_metrics(), 1, "premise: its backend has some");
            let session: SharedSession = Rc::new(RefCell::new(ListenSession {
                protocol: Protocol::HTTP,
            }));
            let used = is_used.then(|| (fixture.open(&session), fixture.backend()));

            let said = fixture.order(fixture.remove_backend());
            assert!(is_closed(&at_rest));
            assert!(fixture.idle().is_empty());
            assert_eq!(said, usize::from(!is_used), "a session uses it: {is_used}");
            if let Some(((token, connection, _peer), backend)) = used {
                assert_eq!(fixture.server.turn([]), AfterTurn::Wait);
                assert_eq!(fixture.backends_out_of_use(), 0, "a session uses it");
                assert_eq!(backend.borrow().active_connections, 1);
                fixture.server.sessions().borrow_mut().slab.remove(token.0);
                backend.borrow_mut().dec_connections();
                drop((connection, backend));
                assert_eq!(fixture.backends_out_of_use(), 1, "the last one ended");
            } else {
                fixture.assert_nothing_is_left();
                assert_eq!(backends_with_metrics(), 0, "its metrics went with it");
            }
            assert_eq!(fixture.server.turn([]), AfterTurn::Wait);
            assert_eq!(fixture.backends_out_of_use(), 0, "it says so once");
        }
    }

    /// The other orders about a backend reach its connections at rest: a lower limit for
    /// it or for its cluster, another way to it, the end of its cluster, and the order to
    /// close its connections, which counts those of the clients alone.
    ///
    /// To SEE THIS RED: drop one of the calls of `Worker::settle_idle_backends`, or that of
    /// `IdleBackends::close_targets` from `Worker::close_sessions`.
    #[test]
    fn an_order_reaches_the_connections_at_rest() {
        type Order = fn(&Fixture) -> RequestType;
        let cluster = |limit| {
            RequestType::AddCluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                max_connections_per_backend: limit,
                ..Default::default()
            })
        };
        let orders: [(&str, Order, usize); 6] = [
            (
                "the same backend again",
                |fixture| RequestType::AddBackend(fixture.add_backend(None)),
                2,
            ),
            (
                "one connection for the backend",
                |fixture| RequestType::AddBackend(fixture.add_backend(Some(1))),
                1,
            ),
            (
                "another way to the backend",
                |fixture| {
                    RequestType::AddBackend(AddBackend {
                        unix_path: Some("/tmp/no-such-backend.sock".to_owned()),
                        ..fixture.add_backend(None)
                    })
                },
                0,
            ),
            (
                "the end of the cluster",
                |_| RequestType::RemoveCluster(CLUSTER.to_owned()),
                0,
            ),
            (
                "to close the connections of the backend",
                |_| {
                    RequestType::CloseSessions(CloseSessions {
                        cluster_id: CLUSTER.to_owned(),
                        backend_id: Some("a".to_owned()),
                        address: None,
                    })
                },
                0,
            ),
            (
                "to close those of another backend",
                |_| {
                    RequestType::CloseSessions(CloseSessions {
                        cluster_id: CLUSTER.to_owned(),
                        backend_id: Some("b".to_owned()),
                        address: None,
                    })
                },
                2,
            ),
        ];
        for (what, order, left) in orders {
            let mut fixture = Fixture::new(bare_server());
            let (_, first) = fixture.rest();
            let (_, second) = fixture.rest();
            fixture.order(order(&fixture));
            assert_eq!(fixture.idle().len(), left, "{what}");
            assert_eq!(is_closed(&first), left < 2, "{what}: the first one");
            assert_eq!(is_closed(&second), left < 1, "{what}: the second one");
            if left == 0 {
                fixture.assert_nothing_is_left();
            }
        }

        let mut fixture = Fixture::new(bare_server());
        let (_, first) = fixture.rest();
        let (_, second) = fixture.rest();
        fixture.order(cluster(Some(1)));
        assert!(is_closed(&first), "one connection for each backend");
        assert!(!is_closed(&second), "it may have one");
    }

    /// The worker has as many connections at rest as fit, and one session left. Two clients
    /// come: one gets it in the same turn, and the other waits with its connection open.
    /// The two connections that came back first make room for them.
    ///
    /// To SEE THIS RED: drop the call of `Worker::tend_idle_backends` from
    /// `Worker::take_turn`, or have it tell the pool that nobody waits.
    #[test]
    fn a_client_never_waits_for_a_connection_at_rest() {
        const MOST_CLIENTS: usize = 6;
        let (server, listener, address) = http_worker(100, MOST_CLIENTS, false);
        let mut fixture = Fixture::new(server);
        let room = 2 * MOST_CLIENTS - fixture.server.sessions().borrow().slab.len();
        let mut rested: Vec<StdTcpStream> = (0..room).map(|_| fixture.rest().1).collect();
        assert_eq!(fixture.server.turn([]), AfterTurn::Wait);
        assert_eq!(fixture.idle().len(), room, "premise: they all fit");

        fixture.server.sessions().borrow_mut().nb_connections = MOST_CLIENTS - 1;
        let connect = || StdTcpStream::connect(address).expect("the worker listens");
        let _clients = [connect(), connect()];
        let events = [(Token(listener.0), Ready::READABLE)];
        assert_eq!(fixture.server.turn(events), AfterTurn::Wait);
        let served = fixture.server.sessions().borrow().nb_connections;
        assert_eq!(served, MOST_CLIENTS, "one has its session");
        assert_eq!(fixture.server.admission.queued(), 1, "the other waits");
        assert_eq!(fixture.idle().len(), room - 2);
        assert!(rested.drain(..2).all(|peer| is_closed(&peer)));
        assert!(!rested.iter().any(is_closed), "no other one closes");
    }

    /// Run the calling test, `name`, in a process of its own, where this answers `true`:
    /// what it does to the limits of its process reaches no other test.
    fn is_alone(name: &str) -> bool {
        const ALONE: &str = "SOZU_TEST_IS_ALONE";
        if std::env::var_os(ALONE).is_some() {
            return true;
        }
        let tests = std::env::current_exe().expect("the binary of the tests");
        let alone = Command::new(tests)
            .args([name, "--exact", "--nocapture"])
            .env(ALONE, "1")
            .output()
            .expect("it runs once more");
        let said = String::from_utf8_lossy(&alone.stdout);
        assert!(
            alone.status.success() && said.contains("1 passed"),
            "{said}\n{}",
            String::from_utf8_lossy(&alone.stderr)
        );
        false
    }

    /// Change how many descriptors this process may have. Returns how many it could.
    fn limit_descriptors(limit: libc::rlim_t) -> libc::rlim_t {
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limits` is an `rlimit` that lives through both calls. The first one only
        // writes it, and the second one only reads it.
        let (before, answers) = unsafe {
            let read = libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits);
            let before = std::mem::replace(&mut limits.rlim_cur, limit);
            (
                before,
                [read, libc::setrlimit(libc::RLIMIT_NOFILE, &limits)],
            )
        };
        assert_eq!(answers, [0, 0], "a limit under the one of the system");
        before
    }

    /// Take every descriptor that this process may still have.
    fn take_every_descriptor(taken: &mut Vec<File>) {
        let refused = loop {
            match File::open("/dev/null") {
                Ok(file) => taken.push(file),
                Err(error) => break error,
            }
        };
        assert_eq!(refused.raw_os_error(), Some(libc::EMFILE));
    }

    /// The process has no descriptor left, and the connections at rest hold some. Whoever
    /// needs one gets it from them, one each: a client of each protocol, the backend that
    /// serves it, a probe, and a backend behind a Unix socket. Without any connection at
    /// rest, the next dial fails as it always did.
    ///
    /// `accept(2)` looks for a descriptor before it looks for a client. So the call that
    /// finds no client any more closes a connection at rest too: whoever comes next gets
    /// the descriptor.
    ///
    /// To SEE THIS RED: drop the call of `Network::make_room_with` from `Worker::new`. Or
    /// hold the backend while it is dialed, in `BackendMap::backend_from_cluster_id`
    /// (`crates/proto/src/backends.rs`) or in `HealthChecker::begin_probe`
    /// (`crates/proto/src/health_check.rs`): the connections at rest here are its own.
    #[test]
    fn whoever_lacks_a_descriptor_gets_one_from_the_connections_at_rest() {
        if !is_alone(
            "server::idle_backends_tests::\
             whoever_lacks_a_descriptor_gets_one_from_the_connections_at_rest",
        ) {
            return;
        }
        const SERVED: &str = "served";
        let (server, _main) = bare_server_with_command_channel(1000, 10000);
        // The turn closes none of them: this worker may have many more descriptors.
        server.sessions().borrow_mut().max_connections = 1_000;
        let mut fixture = Fixture::new(server);
        let on_a_free_port = || SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let (http, tcp, udp) = (on_a_free_port(), on_a_free_port(), on_a_free_port());
        let http_listener = ListenerBuilder::new_http(http).to_http(None);
        let tcp_listener = ListenerBuilder::new_tcp(tcp).to_tcp(None);
        let udp_listener = ListenerBuilder::new_udp(udp).to_udp(None);
        let activate = |address, proxy: ListenerType| {
            RequestType::ActivateListener(ActivateListener {
                interface: None,
                address,
                proxy: proxy as i32,
                from_scm: false,
            })
        };
        // TCP and UDP do not share their ports.
        let (backend, udp_backend) = (0..100)
            .find_map(|_| {
                let backend = StdTcpListener::bind("127.0.0.1:0").ok()?;
                let udp_backend = UdpSocket::bind(backend.local_addr().ok()?).ok()?;
                Some((backend, udp_backend))
            })
            .expect("a port that is free for both");
        let backend_address = backend.local_addr().expect("a bound socket");
        let orders = [
            RequestType::AddHttpListener(http_listener.expect("a listener")),
            RequestType::AddTcpListener(tcp_listener.expect("a listener")),
            RequestType::AddUdpListener(udp_listener.expect("a listener")),
            activate(http, ListenerType::Http),
            activate(tcp, ListenerType::Tcp),
            activate(udp, ListenerType::Udp),
            RequestType::AddCluster(Cluster {
                cluster_id: SERVED.to_owned(),
                ..Default::default()
            }),
            RequestType::AddBackend(AddBackend {
                cluster_id: SERVED.to_owned(),
                backend_id: "b".to_owned(),
                address: backend_address.into(),
                ..Default::default()
            }),
            RequestType::AddHttpFrontend(RequestHttpFrontend {
                cluster_id: Some(SERVED.to_owned()),
                address: http,
                hostname: "served.test".to_owned(),
                path: PathRule::prefix("/"),
                ..Default::default()
            }),
            RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: CLUSTER.to_owned(),
                address: tcp,
                ..Default::default()
            }),
            RequestType::AddUdpFrontend(RequestUdpFrontend {
                cluster_id: SERVED.to_owned(),
                address: udp,
                ..Default::default()
            }),
            RequestType::SetHealthCheck(SetHealthCheck {
                cluster_id: CLUSTER.to_owned(),
                config: HealthCheckConfig {
                    uri: "/health".to_owned(),
                    interval: 3600,
                    timeout: 3600,
                    healthy_threshold: 1,
                    unhealthy_threshold: 1,
                    ..Default::default()
                },
            }),
        ];
        for order in orders {
            fixture.order(order);
        }
        let unix_name = format!("sozu-idle-{}.sock", std::process::id());
        let unix_path = std::env::temp_dir().join(unix_name);
        let _unix = UnixListener::bind(&unix_path).expect("a free name");

        // Everything that the test opens is open before the last descriptor goes.
        let rested: Vec<StdTcpStream> = (0..12).map(|_| fixture.rest().1).collect();
        let mut http_client = StdTcpStream::connect(SocketAddr::from(http)).expect("it listens");
        let request = b"GET / HTTP/1.1\r\nHost: served.test\r\n\r\n";
        http_client.write_all(request).expect("it is sent");
        let tcp_client = StdTcpStream::connect(SocketAddr::from(tcp)).expect("it listens");
        let udp_client = UdpSocket::bind("127.0.0.1:0").expect("a free port");
        let mut taken: Vec<File> = (0..64)
            .map(|_| File::open("/dev/null").expect("there are many more"))
            .collect();
        let highest = taken.last().map(File::as_raw_fd).expect("the last one");
        let limit = libc::rlim_t::try_from(highest + 1).expect("a descriptor is positive");
        let limit = limit_descriptors(limit);
        take_every_descriptor(&mut taken);

        let work = |fixture: &mut Fixture| {
            (0..3).for_each(|_| fixture.turns());
            fixture.idle().len()
        };
        // Two accepts, two dials and a probe, and each accept that finds nobody.
        let left = work(&mut fixture);
        assert!((4..=7).contains(&left), "{left} are at rest");
        take_every_descriptor(&mut taken);
        let sent = udp_client.send_to(b"ping", SocketAddr::from(udp));
        assert!(matches!(sent, Ok(4)), "{sent:?}");
        assert_eq!(work(&mut fixture), left - 1, "its flow took one");
        let network = &fixture.server.network;
        let over_unix = network.dial(backend_address, unix_path.to_str());
        assert!(over_unix.is_ok(), "{over_unix:?}");
        assert_eq!(fixture.idle().len(), left - 2, "this dial took one");
        fixture.idle().close_all();
        take_every_descriptor(&mut taken);
        let refused = network.dial(backend_address, None).expect_err("none left");
        assert_eq!(refused.raw_os_error(), Some(libc::EMFILE));

        drop(taken);
        limit_descriptors(limit);
        std::fs::remove_file(&unix_path).expect("the name is there");
        assert!(rested.iter().all(is_closed));
        assert!(!is_closed(&http_client) && !is_closed(&tcp_client));
        let reached = |backend: &StdTcpListener| {
            backend.set_nonblocking(true).expect("a listening socket");
            std::iter::from_fn(|| backend.accept().ok()).count()
        };
        assert_eq!(reached(&backend), 1, "the HTTP client");
        assert_eq!(
            reached(&fixture.listener),
            2,
            "the TCP client and the probe"
        );
        udp_backend.set_nonblocking(true).expect("a socket");
        let got = udp_backend.recv(&mut [0; 16]);
        assert!(matches!(got, Ok(4)), "the UDP client: {got:?}");
    }
}

/// A soft stop keeps a TCP session or a WebSocket pipe forwarding until its
/// listener's `drain_timeout_seconds` has elapsed from the `SoftStop`, then
/// closes it; without a drain it closes it on the first pass, as before
/// (sozu-proxy/sozu#1982).
#[cfg(test)]
mod soft_stop_drain_tests {
    use std::cell::Cell;

    use sozu_command::proto::command::filtered_metrics;

    use super::*;

    /// A session that answers a soft stop as a TCP session or a WebSocket pipe
    /// does (`SoftStopDrain::for_pipe`), and whose `close` is recorded.
    struct PipeSession {
        frontend: Token,
        kind: DrainedSession,
        drain_timeout: Option<Duration>,
        closed: Rc<Cell<bool>>,
    }

    impl ProxySession for PipeSession {
        fn protocol(&self) -> Protocol {
            match self.kind {
                DrainedSession::Tcp => Protocol::TCP,
                DrainedSession::WebSocket | DrainedSession::Http1 => Protocol::HTTP,
            }
        }
        fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
            false
        }
        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            true
        }
        fn soft_stop_drain(&mut self, soft_stop_at: Instant, now: Instant) -> SoftStopDrain {
            SoftStopDrain::for_pipe(self.kind, self.drain_timeout, soft_stop_at, now)
        }
        fn targets(&self, _target: &SessionTarget) -> bool {
            true
        }
        fn update_readiness(&mut self, _token: Token, _events: Ready) {}
        fn close(&mut self) {
            self.closed.set(true);
        }
        fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
            false
        }
        fn last_event(&self) -> Instant {
            Instant::now()
        }
        fn print_session(&self) {}
        fn frontend_token(&self) -> Token {
            self.frontend
        }
    }

    pub(super) fn insert_pipe(
        server: &Server,
        kind: DrainedSession,
        drain_timeout: Option<Duration>,
    ) -> (Token, Rc<Cell<bool>>) {
        let closed = Rc::new(Cell::new(false));
        let mut sessions = server.sessions.borrow_mut();
        let entry = sessions.slab.vacant_entry();
        let token = Token(entry.key());
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(PipeSession {
            frontend: token,
            kind,
            drain_timeout,
            closed: closed.clone(),
        }));
        entry.insert(session);
        sessions.incr();
        (token, closed)
    }

    /// A session with an HTTP client, which closes as soon as a soft stop asks it to.
    struct HttpClient {
        frontend: Token,
        /// It has asked for nothing since it connected.
        is_opening: bool,
        silent_since: Option<Instant>,
        last_event: Rc<Cell<Instant>>,
        closed: Rc<Cell<bool>>,
    }

    impl ProxySession for HttpClient {
        fn protocol(&self) -> Protocol {
            Protocol::HTTP
        }
        fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
            false
        }
        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            true
        }
        fn awaits_first_request(&self) -> bool {
            self.is_opening
        }
        fn silent_since(&self) -> Option<Instant> {
            self.silent_since
        }
        fn update_readiness(&mut self, _token: Token, _events: Ready) {}
        fn close(&mut self) {
            self.closed.set(true);
        }
        fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
            false
        }
        fn last_event(&self) -> Instant {
            self.last_event.get()
        }
        fn print_session(&self) {}
        fn frontend_token(&self) -> Token {
            self.frontend
        }
    }

    /// What a test sees of an [`HttpClient`], and changes.
    struct Seen {
        last_event: Rc<Cell<Instant>>,
        closed: Rc<Cell<bool>>,
    }

    /// Give `server` a client that asked for nothing yet, if `is_opening`. Its session began
    /// at `began_at`, and had no event since.
    fn insert_client(
        server: &Server,
        is_opening: bool,
        is_silent: bool,
        began_at: Instant,
    ) -> Seen {
        let seen = Seen {
            last_event: Rc::new(Cell::new(began_at)),
            closed: Rc::default(),
        };
        let mut sessions = server.sessions.borrow_mut();
        let entry = sessions.slab.vacant_entry();
        let client = HttpClient {
            frontend: Token(entry.key()),
            is_opening,
            silent_since: is_silent.then_some(began_at),
            last_event: Rc::clone(&seen.last_event),
            closed: Rc::clone(&seen.closed),
        };
        entry.insert(Rc::new(RefCell::new(client)));
        sessions.incr();
        seen
    }

    /// A worker that receives its `SoftStop` at the time that `clock` shows, which is the
    /// one of this thread from then on.
    fn server_that_stops_now() -> (Server, clock::GivenClock) {
        let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
        let mut server = soft_stopped_server(Duration::ZERO);
        server.soft_stop_at = Some(clock::now());
        (server, clock)
    }

    const PASS: Duration = Duration::from_millis(100);

    /// Whether `server` leaves, once it has heard its clients up to now.
    fn leaves(server: &mut Server) -> bool {
        server.heard = turn::Heard::as_of(clock::now());
        server.shut_down_sessions()
    }

    /// The worker waits for the first request of a client that goes on opening its
    /// connection, for two seconds. It waits for nobody who has had one before.
    ///
    /// To SEE THIS RED: in `Worker::shut_down_sessions`, leave `Worker::first_request_by`
    /// out, or in this one, `soft_stop_at` or the test about `awaits_first_request`.
    #[test]
    fn a_soft_stop_waits_two_seconds_for_a_first_request() {
        let (mut server, clock) = server_that_stops_now();
        let opening = insert_client(&server, true, false, clock::now());
        let served = insert_client(&server, false, false, clock::now());

        assert!(!leaves(&mut server), "a client is opening");
        assert!(served.closed.get(), "a client that had its answer is not");
        for _ in 1..20 {
            clock.advance(PASS);
            opening.last_event.set(clock::now());
            assert!(!leaves(&mut server), "it goes on");
            assert!(!opening.closed.get());
        }
        clock.advance(PASS);
        opening.last_event.set(clock::now());
        assert!(leaves(&mut server), "two seconds have passed");
        assert!(opening.closed.get());
    }

    /// Nor for a client that stopped there: a browser opens connections in advance, and
    /// keeps them for later.
    ///
    /// To SEE THIS RED: in `Worker::first_request_by`, leave `ProxySession::last_event` out.
    #[test]
    fn a_soft_stop_does_not_wait_for_a_client_that_went_quiet() {
        let (mut server, clock) = server_that_stops_now();
        let quiet_for = |time: Duration| clock::now().checked_sub(time).expect("a later clock");
        let moment = Duration::from_millis(1);
        let quiet = insert_client(&server, true, false, quiet_for(FIRST_REQUEST_GRACE));
        let recent = quiet_for(FIRST_REQUEST_GRACE - moment);
        let recent = insert_client(&server, true, false, recent);

        assert!(!leaves(&mut server));
        assert!(quiet.closed.get(), "quiet for two seconds");
        assert!(!recent.closed.get(), "for less than that");
        clock.advance(moment);
        assert!(leaves(&mut server));
        assert!(recent.closed.get());
    }

    /// The first bytes of a client come right behind its connection. The worker waits for
    /// them too, and for a moment only: most silent clients have nothing to ask.
    ///
    /// To SEE THIS RED: in `Worker::first_request_by`, answer `None` for a silent client, or
    /// give it the two seconds.
    #[test]
    fn a_soft_stop_waits_a_moment_for_the_first_bytes_of_a_client() {
        let (mut server, clock) = server_that_stops_now();
        let silent = insert_client(&server, true, true, clock::now());

        assert!(!leaves(&mut server));
        let moment = Duration::from_millis(1);
        clock.advance(FIRST_BYTES_GRACE - moment);
        assert!(!leaves(&mut server));
        assert!(!silent.closed.get(), "they may still be on their way");
        clock.advance(moment);
        assert!(leaves(&mut server));
        assert!(silent.closed.get());
    }

    /// What they sent in time may have come while the worker was held up, in its wait or
    /// in its turn. It hears them first, in a turn that comes at once, then gives them up.
    ///
    /// To SEE THIS RED: in `Worker::first_request_by`, compare with `clock::now()`. Or
    /// leave `Worker::hears_before_it_leaves` out of `Worker::before_wait`.
    #[test]
    fn a_worker_that_was_held_up_hears_its_clients_before_it_leaves() {
        for (is_silent, time) in [(true, FIRST_BYTES_GRACE), (false, FIRST_REQUEST_GRACE)] {
            let (mut server, clock) = server_that_stops_now();
            let client = insert_client(&server, true, is_silent, clock::now());
            assert_eq!(server.turn([]), AfterTurn::Wait);
            assert_eq!(server.before_wait(), Some(PASS), "its time is not over");

            clock.advance(time);
            assert_eq!(server.turn([]), AfterTurn::Wait);
            assert!(!client.closed.get(), "it may have spoken meanwhile");
            assert_eq!(server.before_wait(), Some(Duration::ZERO));

            assert_eq!(server.turn([]), AfterTurn::Stop);
            assert!(client.closed.get());
        }
    }

    /// Unless the pool has no buffers to spare: those of a silent client may be the ones
    /// that a request waits for. A client that is talking keeps its own.
    ///
    /// To SEE THIS RED: in `Worker::first_request_by`, do not ask how many buffers are left.
    #[test]
    fn a_silent_client_of_a_soft_stop_leaves_its_buffers_to_a_request() {
        let (mut server, clock) = server_that_stops_now();
        let silent = insert_client(&server, true, true, clock::now());
        let talking = insert_client(&server, true, false, clock::now());
        clock.advance(Duration::from_millis(1));
        let pool = Rc::clone(&server.pool);
        let taken: Vec<_> = std::iter::from_fn(|| pool.borrow_mut().checkout()).collect();
        assert!(!taken.is_empty(), "premise: the pool had buffers");

        assert!(!leaves(&mut server));
        assert!(silent.closed.get());
        assert!(!talking.closed.get());
    }

    /// A client that waited in the accept queue can get its session in the very turn that
    /// judges it, with its request in its socket. It is heard once, in a turn that comes at
    /// once: also when the pool has no buffers to spare, and when the two seconds are over.
    ///
    /// To SEE THIS RED: in `Worker::first_request_by`, judge a client by its deadline alone.
    /// Or take it for heard when its session began at the very date of the last wait.
    #[test]
    fn a_soft_stop_hears_a_client_once_whatever_time_it_has() {
        for (is_short, time) in [
            (true, Duration::ZERO),
            (false, FIRST_REQUEST_GRACE),
            (true, FIRST_REQUEST_GRACE),
        ] {
            let case = format!("short of buffers: {is_short}, {time:?} after the stop");
            let (mut server, clock) = server_that_stops_now();
            let pool = Rc::clone(&server.pool);
            let taken = std::iter::from_fn(|| pool.borrow_mut().checkout().filter(|_| is_short));
            let _taken: Vec<_> = taken.collect();
            let _ = server.before_wait();

            clock.advance(time);
            let client = insert_client(&server, true, true, clock::now());
            assert_eq!(server.turn([]), AfterTurn::Wait, "{case}");
            assert!(!client.closed.get(), "{case}: it may have spoken before");
            clock.advance(Duration::from_millis(1));
            assert_eq!(server.before_wait(), Some(Duration::ZERO), "{case}");

            assert_eq!(server.turn([]), AfterTurn::Stop, "{case}: it said nothing");
            assert!(client.closed.get(), "{case}");
        }
    }

    /// A worker in its soft stop, the `SoftStop` received `ago` before now.
    fn soft_stopped_server(ago: Duration) -> Server {
        let mut server = super::listener_lifecycle_tests::bare_server();
        server.shutting_down = Some("test-soft-stop".to_owned());
        let entries = server.sessions.borrow().slab.len();
        server.last_sessions_len = entries;
        server.soft_stop_at = Some(
            Instant::now()
                .checked_sub(ago)
                .expect("the monotonic clock is past the test's offset"),
        );
        server
    }

    /// The value this test thread last set on a drain gauge. `METRICS` is a
    /// `thread_local!` and libtest gives each test its own thread.
    fn drain_gauge(name: &str) -> Option<usize> {
        METRICS.with(|metrics| {
            metrics
                .borrow_mut()
                .dump_local_proxy_metrics()
                .get(name)
                .and_then(|metric| match metric.inner {
                    Some(filtered_metrics::Inner::Gauge(value)) => Some(value as usize),
                    _ => None,
                })
        })
    }

    /// Ten seconds into the soft stop: the TCP session with a 60 s drain is
    /// kept, the WebSocket with a 5 s drain and the TCP session without one
    /// are closed. Once 60 s have passed the last one is closed too, and the
    /// worker finishes its soft stop.
    ///
    /// To SEE THIS RED: in `Worker::shut_down_sessions`, ask
    /// `ProxySession::shutting_down` again instead of
    /// `ProxySession::soft_stop_drain`; the draining session is then closed on
    /// the first pass.
    #[test]
    fn a_draining_pipe_is_kept_until_its_deadline_then_closed() {
        let mut server = soft_stopped_server(Duration::from_secs(10));
        let (tcp, tcp_closed) =
            insert_pipe(&server, DrainedSession::Tcp, Some(Duration::from_secs(60)));
        let (_ws, ws_closed) = insert_pipe(
            &server,
            DrainedSession::WebSocket,
            Some(Duration::from_secs(5)),
        );
        let (_no_drain, no_drain_closed) = insert_pipe(&server, DrainedSession::Tcp, None);

        assert!(
            !server.shut_down_sessions(),
            "a session still draining must hold the soft stop open"
        );
        assert!(
            !tcp_closed.get(),
            "the TCP session within its drain is kept"
        );
        assert!(server.sessions.borrow().slab.contains(tcp.0));
        assert!(ws_closed.get(), "the WebSocket past its deadline is closed");
        assert!(no_drain_closed.get(), "a session without a drain is closed");
        assert!(server.drain_announced, "the start of the drain is logged");
        assert_eq!(drain_gauge(names::server::DRAIN_TCP_SESSIONS), Some(1));
        assert_eq!(
            drain_gauge(names::server::DRAIN_WEBSOCKET_SESSIONS),
            Some(0)
        );

        // The deadline passes.
        server.soft_stop_at = Instant::now().checked_sub(Duration::from_secs(61));
        assert!(
            server.shut_down_sessions(),
            "with its last session closed by the deadline the worker finishes"
        );
        assert!(tcp_closed.get(), "the deadline closes the draining session");
        assert_eq!(drain_gauge(names::server::DRAIN_TCP_SESSIONS), Some(0));
    }

    /// Without `drain_timeout_seconds` a soft stop is what it always was:
    /// every TCP and WebSocket session closes on the first pass.
    #[test]
    fn without_a_drain_every_pipe_closes_on_the_first_pass() {
        let mut server = soft_stopped_server(Duration::ZERO);
        let (_tcp, tcp_closed) = insert_pipe(&server, DrainedSession::Tcp, None);
        let (_ws, ws_closed) = insert_pipe(&server, DrainedSession::WebSocket, None);

        assert!(server.shut_down_sessions());
        assert!(tcp_closed.get() && ws_closed.get());
        assert!(
            !server.drain_announced,
            "nothing drained, nothing announced"
        );
        assert_eq!(drain_gauge(names::server::DRAIN_TCP_SESSIONS), Some(0));
        assert_eq!(
            drain_gauge(names::server::DRAIN_WEBSOCKET_SESSIONS),
            Some(0)
        );
    }

    /// The idle HTTP/1.1 connections are counted apart, and hold the worker until their
    /// deadline. All of them have the same: the stop takes one drain, not one for each.
    ///
    /// To SEE THIS RED: in `DrainTally::record`, count a `DrainedSession::Http1` as a
    /// WebSocket.
    #[test]
    fn the_idle_http1_connections_are_counted_and_close_together() {
        let mut server = soft_stopped_server(Duration::ZERO);
        let grace = Some(Duration::from_secs(60));
        let clients = [(); 3].map(|()| insert_pipe(&server, DrainedSession::Http1, grace).1);
        let gauges = || {
            [
                names::server::DRAIN_HTTP1_SESSIONS,
                names::server::DRAIN_WEBSOCKET_SESSIONS,
                names::server::DRAIN_TCP_SESSIONS,
            ]
            .map(drain_gauge)
        };

        assert!(!server.shut_down_sessions(), "the worker waits for them");
        assert!(clients.iter().all(|closed| !closed.get()));
        assert!(server.drain_announced, "the start of the drain is logged");
        assert_eq!(gauges(), [Some(3), Some(0), Some(0)]);

        server.soft_stop_at = Instant::now().checked_sub(Duration::from_secs(60));
        assert!(server.shut_down_sessions(), "the worker is done");
        assert!(clients.iter().all(|closed| closed.get()));
        assert_eq!(gauges(), [Some(0); 3]);
    }

    /// A pass that runs before the `SoftStop` was recorded (as a test that
    /// sets `shutting_down` alone does) starts the drain clock itself.
    #[test]
    fn the_first_pass_starts_the_drain_clock_when_none_was_recorded() {
        let mut server = soft_stopped_server(Duration::ZERO);
        server.soft_stop_at = None;
        let (_tcp, tcp_closed) =
            insert_pipe(&server, DrainedSession::Tcp, Some(Duration::from_secs(60)));

        assert!(!server.shut_down_sessions());
        assert!(!tcp_closed.get());
        assert!(server.soft_stop_at.is_some());
    }

    /// `CloseSessions` keeps closing a TCP or WebSocket session at once: the
    /// drain belongs to the soft stop only.
    #[test]
    fn close_sessions_does_not_wait_for_the_drain() {
        let mut server = super::listener_lifecycle_tests::bare_server();
        let (_tcp, tcp_closed) =
            insert_pipe(&server, DrainedSession::Tcp, Some(Duration::from_secs(60)));
        let closed = server.close_sessions(&SessionTarget {
            cluster_id: "cluster_0".to_owned(),
            backend_id: None,
            address: None,
        });
        assert_eq!(
            closed,
            ClosedSessions {
                closed: 1,
                draining: 0
            }
        );
        assert!(tcp_closed.get());
    }
}
/// A session whose `ready` pass yielded at its iteration budget is resumed
/// after the next poll by `Worker::resume_yielded_sessions`, unless it closed
/// in between, possibly leaving its slab key to another session
/// (sozu-proxy/sozu#1906).
#[cfg(test)]
mod yielded_sessions_tests {
    use std::cell::Cell;

    use super::*;

    /// A session that yields on its first `yields` ready passes and counts
    /// its `ready` and `update_readiness` calls.
    struct YieldingSession {
        frontend: Token,
        yields: Rc<Cell<u32>>,
        yielded: bool,
        ready_calls: Rc<Cell<u32>>,
        readiness_updates: Rc<Cell<u32>>,
        /// The frontend token of each `ready` call, in order, over every session that
        /// shares it.
        runs: Rc<RefCell<Vec<Token>>>,
    }

    impl ProxySession for YieldingSession {
        fn protocol(&self) -> Protocol {
            Protocol::HTTP
        }
        fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
            self.ready_calls.set(self.ready_calls.get() + 1);
            self.runs.borrow_mut().push(self.frontend);
            self.yielded = self.yields.get() > 0;
            if self.yielded {
                self.yields.set(self.yields.get() - 1);
            }
            false
        }
        fn yielded(&mut self) -> bool {
            std::mem::take(&mut self.yielded)
        }
        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            true
        }
        fn update_readiness(&mut self, _token: Token, _events: Ready) {
            self.readiness_updates.set(self.readiness_updates.get() + 1);
        }
        fn close(&mut self) {}
        fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
            false
        }
        fn last_event(&self) -> Instant {
            Instant::now()
        }
        fn print_session(&self) {}
        fn frontend_token(&self) -> Token {
            self.frontend
        }
    }

    struct Counters {
        ready_calls: Rc<Cell<u32>>,
        readiness_updates: Rc<Cell<u32>>,
    }

    fn insert_yielding(
        server: &Server,
        yields: u32,
    ) -> (Token, Rc<RefCell<dyn ProxySession>>, Counters) {
        insert_logged(server, yields, &Rc::default())
    }

    fn insert_logged(
        server: &Server,
        yields: u32,
        runs: &Rc<RefCell<Vec<Token>>>,
    ) -> (Token, Rc<RefCell<dyn ProxySession>>, Counters) {
        let ready_calls = Rc::new(Cell::new(0));
        let readiness_updates = Rc::new(Cell::new(0));
        let mut sessions = server.sessions.borrow_mut();
        let entry = sessions.slab.vacant_entry();
        let token = Token(entry.key());
        let session: Rc<RefCell<dyn ProxySession>> = Rc::new(RefCell::new(YieldingSession {
            frontend: token,
            yields: Rc::new(Cell::new(yields)),
            yielded: false,
            ready_calls: ready_calls.clone(),
            readiness_updates: readiness_updates.clone(),
            runs: runs.clone(),
        }));
        entry.insert(session.clone());
        sessions.incr();
        (
            token,
            session,
            Counters {
                ready_calls,
                readiness_updates,
            },
        )
    }

    /// A yielded session still in its slot is run again with no readiness
    /// update, queued again while it keeps yielding, and dropped from the
    /// queue once it does not.
    #[test]
    fn a_yielded_session_is_resumed_without_a_new_event_until_it_stops_yielding() {
        let (mut server, _listen_token, _address) =
            super::accept_ready_tests::server_with_tcp_listener();
        let (token, _session, counters) = insert_yielding(&server, 2);

        server.ready(token, Ready::READABLE);
        assert_eq!(server.yielded_sessions.len(), 1, "the yield must be queued");
        assert_eq!(
            server.reset_loop_time_and_get_timeout(),
            Some(Duration::ZERO),
            "a queued yield must make the next poll non-blocking"
        );

        let pending = std::mem::take(&mut server.yielded_sessions);
        server.resume_yielded_sessions(pending);
        assert_eq!(counters.ready_calls.get(), 2, "the session must be resumed");
        assert_eq!(
            counters.readiness_updates.get(),
            1,
            "a resumption merges no new readiness"
        );
        assert_eq!(
            server.yielded_sessions.len(),
            1,
            "a session that yields again is queued for the next turn"
        );

        let pending = std::mem::take(&mut server.yielded_sessions);
        server.resume_yielded_sessions(pending);
        assert_eq!(counters.ready_calls.get(), 3);
        assert!(
            server.yielded_sessions.is_empty(),
            "a session that did not yield leaves the queue"
        );
        assert!(server.sessions.borrow().slab.contains(token.0));
    }

    /// The session yielded, then closed (a timeout) before its resumption,
    /// and another session took its slab key. The resumption must reach
    /// neither: no panic, no `ready` on a closed session, and none on the new
    /// tenant, which has no work queued.
    ///
    /// To SEE THIS RED: make `still_there` true in `open`
    /// (`crates/proto/src/turn.rs`). The closed session's `Weak` still
    /// upgrades (this test holds its `Rc`), so its `ready` runs again.
    #[test]
    fn a_yielded_session_that_closed_before_its_resumption_is_not_resumed() {
        let (mut server, _listen_token, _address) =
            super::accept_ready_tests::server_with_tcp_listener();
        let (token, yielded, yielded_counters) = insert_yielding(&server, 1);

        server.ready(token, Ready::READABLE);
        assert_eq!(server.yielded_sessions.len(), 1, "precondition: queued");

        // Closed by a timeout before the next turn; a new session reuses the key.
        server.sessions.borrow_mut().slab.remove(token.0);
        let (reused, tenant, tenant_counters) = insert_yielding(&server, 0);
        assert_eq!(reused, token, "precondition: the slab must reuse the key");
        assert!(!Rc::ptr_eq(&yielded, &tenant));

        let pending = std::mem::take(&mut server.yielded_sessions);
        server.resume_yielded_sessions(pending);

        assert_eq!(
            yielded_counters.ready_calls.get(),
            1,
            "a closed session must not be resumed"
        );
        assert_eq!(
            tenant_counters.ready_calls.get(),
            0,
            "the session that reused the key must not be run on the stale entry"
        );
        assert!(server.yielded_sessions.is_empty());
        assert!(server.sessions.borrow().slab.contains(token.0));
    }

    /// A turn runs the sessions that yielded in the turn before, and only once every
    /// socket had its event. One that yields while it serves an event of this turn
    /// waits for the next one: it would run another budget before the worker looks at
    /// its sockets again.
    ///
    /// To SEE THIS RED: in `Worker::turn`, take `yielded_sessions` after the events are
    /// served, or resume them before.
    #[test]
    fn a_turn_resumes_who_yielded_before_it_behind_its_events() {
        let (mut server, _listen_token, _address) =
            super::accept_ready_tests::server_with_tcp_listener();
        let runs = Rc::default();
        let (early, ..) = insert_logged(&server, 1, &runs);
        let (late, ..) = insert_logged(&server, 1, &runs);

        assert_eq!(server.turn([(early, Ready::READABLE)]), AfterTurn::Wait);
        assert_eq!(server.turn([(late, Ready::READABLE)]), AfterTurn::Wait);
        assert_eq!(*runs.borrow(), [early, late, early]);

        assert_eq!(server.turn([]), AfterTurn::Wait);
        assert_eq!(*runs.borrow(), [early, late, early, late]);
        assert_eq!(server.turn([]), AfterTurn::Wait);
        assert_eq!(runs.borrow().len(), 4, "nobody has work left");
    }

    /// A deadline can pass between the moment a turn looks at the timers and the wait
    /// that follows it. The worker then takes its next turn at once: without another
    /// event, nothing else would wake it before `poll_timeout`. That turn runs the timer
    /// and reads the next deadline, so one wait is empty, not every one.
    ///
    /// To SEE THIS RED: in `turn::wait` (`crates/proto/src/turn.rs`), leave out a
    /// deadline that is past, or in `Worker::turn`, read the next deadline before the
    /// timers run.
    #[test]
    fn a_deadline_that_passes_before_the_wait_ends_it_once() {
        let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
        let (mut server, _listen_token, _address) =
            super::accept_ready_tests::server_with_tcp_listener();
        let (token, _session, _counters) = insert_yielding(&server, 0);
        TIMER.with_borrow_mut(|timer| timer.set_timeout(Duration::from_millis(300), token));

        assert_eq!(server.turn([]), AfterTurn::Wait);
        let until_the_timer = server.before_wait().expect("a timer is set");
        assert!(until_the_timer > Duration::ZERO);
        assert!(until_the_timer < server.poll_timeout.expect("a server has one"));

        // An event ends the wait just before the deadline, which passes while the
        // worker serves it.
        let moment = Duration::from_micros(1);
        clock.advance(until_the_timer - moment);
        assert_eq!(server.turn([(token, Ready::READABLE)]), AfterTurn::Wait);
        clock.advance(2 * moment);
        assert_eq!(server.before_wait(), Some(Duration::ZERO));

        assert_eq!(server.turn([]), AfterTurn::Wait);
        assert_eq!(server.before_wait(), server.poll_timeout, "nothing is due");
    }
}
/// The listener slab slot is reserved for a listener's whole `AddListener` ->
/// `RemoveListener` lifetime. These tests pin both ends of that lifetime and
/// the deactivate/reactivate cycle in between; see `reserve_listen_token` for
/// the design and the alternative it rejects.
#[cfg(test)]
mod listener_lifecycle_tests {
    use std::net::UdpSocket as StdUdpSocket;

    use sozu_command::{
        config::ListenerBuilder,
        proto::command::{
            ActivateListener, DeactivateListener, ListenerType, LoadBalancingParams,
            RemoveListener, RequestTcpFrontend, RequestUdpFrontend, SocketAddress, SoftStop,
            filtered_metrics,
        },
    };

    use super::accept_ready_tests::server_with_tcp_listener;
    use super::*;
    use crate::{
        metrics::{METRICS, names},
        testing::{ServerParts, prebuild_server, provide_port},
    };

    /// A worker with no listener at all, driven through `Server`'s own request
    /// surface. Same shape as `accept_ready_tests::server_with_tcp_listener`,
    /// minus the pre-installed listener — `Server::new` builds its own UDP
    /// proxy, which is the one these tests exercise.
    pub(super) fn bare_server() -> Server {
        bare_server_with_command_channel(1000, 10000).0
    }

    /// `bare_server`, with the channel sizes chosen by the test and the main
    /// process's end of the worker channel handed back, so that a test can read
    /// what the worker wrote on it. `bare_server` drops that end.
    pub(super) fn bare_server_with_command_channel(
        buffer_size: u64,
        max_buffer_size: u64,
    ) -> (Server, Channel<WorkerRequest, WorkerResponse>) {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");
        let (command_channel, proxy_channel) = Channel::generate(buffer_size, max_buffer_size)
            .expect("could not generate a test channel");

        let server = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            None,
            false,
        )
        .expect("could not build the test server");
        (server, command_channel)
    }

    fn add_udp_listener(server: &mut Server, address: SocketAddress) -> Token {
        let listener_config = ListenerBuilder::new_udp(address)
            .to_udp(None)
            .expect("could not build a UdpListenerConfig for the test");
        let response = server.notify_add_udp_listener("test-add-udp", listener_config);
        assert_eq!(
            response.status,
            ResponseStatus::Ok as i32,
            "adding a UDP listener must succeed: {response:?}"
        );
        server
            .udp
            .borrow()
            .listener_token(&address.into())
            .expect("the added UDP listener must own a token")
    }

    fn activate(server: &mut Server, address: SocketAddress, proxy: ListenerType) {
        let response = server.notify_activate_listener(
            "test-activate",
            &ActivateListener {
                interface: None,
                address,
                proxy: proxy as i32,
                from_scm: false,
            },
        );
        assert_eq!(
            response.status,
            ResponseStatus::Ok as i32,
            "activating a {proxy:?} listener must succeed: {response:?}"
        );
    }

    fn check_stream_activation_backlog(repeat: bool, can_accept: bool) {
        use std::os::fd::IntoRawFd;

        for proxy in [ListenerType::Http, ListenerType::Https, ListenerType::Tcp] {
            let mut server = bare_server();
            let listener = crate::socket::server_bind("127.0.0.1:0".parse().unwrap(), None)
                .expect("could not bind the test listener");
            let address: SocketAddress = listener.local_addr().unwrap().into();
            let key = address.into();
            let (added, protocol) = match proxy {
                ListenerType::Http => (
                    server.notify_add_http_listener(
                        "add",
                        ListenerBuilder::new_http(address).to_http(None).unwrap(),
                    ),
                    Protocol::HTTPListen,
                ),
                ListenerType::Https => (
                    server.notify_add_https_listener(
                        "add",
                        ListenerBuilder::new_https(address).to_tls(None).unwrap(),
                    ),
                    Protocol::HTTPSListen,
                ),
                ListenerType::Tcp => (
                    server.notify_add_tcp_listener(
                        "add",
                        ListenerBuilder::new_tcp(address).to_tcp(None).unwrap(),
                    ),
                    Protocol::TCPListen,
                ),
                ListenerType::Udp => unreachable!(),
            };
            assert_eq!(added.status, ResponseStatus::Ok as i32, "{added:?}");

            let inherited = server.scm_listeners.as_mut().unwrap();
            let sockets = match proxy {
                ListenerType::Http => &mut inherited.http,
                ListenerType::Https => &mut inherited.tls,
                ListenerType::Tcp => &mut inherited.tcp,
                ListenerType::Udp => unreachable!(),
            };
            sockets.push((address.into(), listener.into_raw_fd()));

            if repeat {
                activate(&mut server, address, proxy);
            }
            let client = std::net::TcpStream::connect(SocketAddr::from(address)).unwrap();
            server.sessions.borrow_mut().can_accept = can_accept;

            activate(&mut server, address, proxy);

            assert!(
                server.admission.accept_queue.is_empty(),
                "{proxy:?} activation drained a queued client (repeat={repeat}, can_accept={can_accept})"
            );
            if repeat {
                assert!(
                    server.admission.accept_ready.is_empty(),
                    "{proxy:?} replay armed an accept"
                );
                let token = match proxy {
                    ListenerType::Http => server.http.borrow().listener_token(&key),
                    ListenerType::Https => server.https.borrow().listener_token(&key),
                    ListenerType::Tcp => server.tcp.borrow().listener_token(&key),
                    ListenerType::Udp => unreachable!(),
                }
                .expect("the active listener must own a token");
                server.ready(token, Ready::READABLE);
            }
            if !can_accept {
                assert_eq!(
                    server.admission.accept_ready.len(),
                    1,
                    "{proxy:?} must be parked"
                );
                assert!(
                    server.admission.accept_queue.is_empty(),
                    "{proxy:?} accepted while paused"
                );
                server.sessions.borrow_mut().can_accept = true;
                server.handle_remaining_readiness();
            }
            let [(_, _, accepted_protocol, _, peer)] =
                server.admission.accept_queue.make_contiguous()
            else {
                panic!("{proxy:?} must accept exactly one queued client");
            };
            assert_eq!(*accepted_protocol, protocol);
            assert_eq!(*peer, client.local_addr().unwrap());
        }
    }

    #[test]
    fn stream_activation_replay_leaves_clients_in_the_backlog() {
        check_stream_activation_backlog(true, false);
    }

    #[test]
    fn stream_activation_replay_with_capacity_leaves_clients_in_the_backlog() {
        check_stream_activation_backlog(true, true);
    }

    #[test]
    fn stream_activation_with_backpressure_defers_backlog_drain() {
        check_stream_activation_backlog(false, false);
    }

    fn deactivate(server: &mut Server, address: SocketAddress, proxy: ListenerType) {
        let response = server.notify_deactivate_listener(
            "test-deactivate",
            &DeactivateListener {
                interface: None,
                address,
                proxy: proxy as i32,
                to_scm: false,
            },
        );
        assert_eq!(
            response.status,
            ResponseStatus::Ok as i32,
            "deactivating a {proxy:?} listener must succeed: {response:?}"
        );
    }

    /// The protocol recorded in the slab slot at `token`, and whether that slot
    /// holds the inert `ListenSession` placeholder. `ListenSession` reports
    /// `Token(0)` as its frontend token while a real `UdpListenerSession`
    /// reports its own listen token — the only way to tell the two apart, since
    /// both answer `Protocol::UDPListen`.
    fn slot_state(server: &Server, token: Token) -> Option<(Protocol, bool)> {
        let sessions = server.sessions.borrow();
        let session = sessions.slab.get(token.0)?;
        let session = session.borrow();
        Some((session.protocol(), session.frontend_token() == Token(0)))
    }

    /// FAILURE MODE 1, the whole point of this change: a deactivated listener
    /// that is activated again must be reachable from the event loop.
    ///
    /// The proxies retain the listener's token across a deactivate
    /// (`give_back_listener` and `activate_listener` both hand back the same one),
    /// and `Worker::ready` ignores any token the slab does not contain. Freeing the
    /// slot on deactivate therefore left `ActivateListener` re-registering the
    /// socket under a dead token: the request answered `ok` and the listener
    /// never saw another readiness event.
    ///
    /// `can_accept` is forced to `false` so `ready()` parks the token in
    /// `accept_ready` instead of immediately draining it in `accept()` —
    /// membership there is the observable proof that the event reached the
    /// listener's dispatch path at all.
    ///
    /// To SEE THIS RED: in `notify_deactivate_listener`'s TCP arm, replace
    /// `self.reserve_listen_token(token, Protocol::TCPListen);` with
    /// `self.sessions.borrow_mut().slab.remove(token.0);` — the reactivated
    /// listener's readiness event is then dropped, and the assertion fails
    /// with "a reactivated listener must still be dispatched by `ready()`".
    #[test]
    fn a_reactivated_tcp_listener_is_reachable_from_the_event_loop() {
        let (mut server, listen_token, address) = server_with_tcp_listener();

        deactivate(&mut server, address, ListenerType::Tcp);
        activate(&mut server, address, ListenerType::Tcp);

        server.sessions.borrow_mut().can_accept = false;
        server.ready(listen_token, Ready::READABLE);

        assert!(
            server
                .admission
                .accept_ready
                .contains(&ListenToken(listen_token.0)),
            "a reactivated listener must still be dispatched by `ready()`"
        );
    }

    /// The UDP half of failure mode 1. UDP never accepts, so its activate path
    /// installs a real `UdpListenerSession` at the listen token instead — which
    /// it skipped outright when the slot had been freed, leaving the socket
    /// registered against the placeholder-less token and every datagram
    /// unread, while the request still answered `ok`.
    ///
    /// To SEE THIS RED: in `notify_deactivate_listener`'s UDP arm, replace
    /// `self.reserve_listen_token(token, Protocol::UDPListen);` with
    /// `self.sessions.borrow_mut().slab.remove(token.0);` — the activate arm
    /// then returns an error response ("has no session slot"), so `activate()`
    /// panics on the status assertion.
    #[test]
    fn a_reactivated_udp_listener_gets_its_session_back() {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listen_token = add_udp_listener(&mut server, address);

        assert_eq!(
            slot_state(&server, listen_token),
            Some((Protocol::UDPListen, true)),
            "an added, not-yet-activated UDP listener holds the placeholder"
        );

        activate(&mut server, address, ListenerType::Udp);
        assert_eq!(
            slot_state(&server, listen_token),
            Some((Protocol::UDPListen, false)),
            "activating must install the real UdpListenerSession"
        );

        deactivate(&mut server, address, ListenerType::Udp);
        activate(&mut server, address, ListenerType::Udp);

        assert_eq!(
            slot_state(&server, listen_token),
            Some((Protocol::UDPListen, false)),
            "reactivating must reinstall the real UdpListenerSession"
        );
    }

    /// FAILURE MODE 2, now impossible by construction: while the slot was
    /// freed on deactivate, the slab was free to hand that key to the next
    /// session, and the UDP activate path — which found `contains` true and
    /// assigned — overwrote that live session with its listener session.
    ///
    /// The reserved slot is never vacant, so `vacant_entry()` can no longer
    /// return it. This test pins that, and ONLY that: the session created while
    /// the listener is deactivated must land on a different key and survive the
    /// reactivate. It says nothing about what the activate arm writes into the
    /// listener's OWN key, because the reactivate here follows a deactivate and
    /// so takes the full activation path. The repeat with no deactivate in
    /// between — where the arm's answer is `Ok(token)` from
    /// `UdpListener::activate`'s `active` short-circuit and the listener's own
    /// key holds a LIVE `UdpListenerSession` — is FAILURE MODE 3, pinned by
    /// `a_duplicate_udp_activate_keeps_the_live_listener_session` and the three
    /// tests beside it. Naming this one for "a live session" hid that gap: it
    /// stayed green throughout.
    ///
    /// To SEE THIS RED: in `notify_deactivate_listener`'s UDP arm, replace
    /// `self.reserve_listen_token(token, Protocol::UDPListen);` with
    /// `self.sessions.borrow_mut().slab.remove(token.0);` — the interloper
    /// then takes the listener's key and the `assert_ne!` below fails with
    /// "a deactivated listener's key must not be handed to another session".
    #[test]
    fn a_deactivated_udp_listeners_key_is_not_handed_to_another_session() {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listen_token = add_udp_listener(&mut server, address);
        activate(&mut server, address, ListenerType::Udp);
        deactivate(&mut server, address, ListenerType::Udp);

        // Whatever the worker admits next takes the slab's next vacant key.
        // `Protocol::Channel` is just a marker no listener ever reports.
        let interloper = {
            let mut sessions = server.sessions.borrow_mut();
            let entry = sessions.slab.vacant_entry();
            let key = entry.key();
            entry.insert(Rc::new(RefCell::new(ListenSession {
                protocol: Protocol::Channel,
            })));
            Token(key)
        };
        assert_ne!(
            interloper, listen_token,
            "a deactivated listener's key must not be handed to another session"
        );

        activate(&mut server, address, ListenerType::Udp);

        assert_eq!(
            slot_state(&server, interloper),
            Some((Protocol::Channel, true)),
            "reactivating a listener must not overwrite another session's slot"
        );
    }

    /// The cluster every UDP data-path test in this module routes through.
    const UDP_FLOW_CLUSTER: &str = "udp-duplicate-activate";

    /// The session Rc currently occupying `token`. Identity (`Rc::ptr_eq`)
    /// across an operation is the direct statement that the operation did not
    /// replace the live session — `UdpListenerSession`'s per-flow maps are
    /// private to `udp.rs`, so identity plus an end-to-end datagram are what
    /// this module can observe.
    fn slab_session(server: &Server, token: Token) -> Rc<RefCell<dyn ProxySession>> {
        server
            .sessions
            .borrow()
            .slab
            .get(token.0)
            .expect("the listener must own a slab slot")
            .clone()
    }

    /// The current value of the `udp.active_flows` gauge for this test thread.
    /// `METRICS` is a `thread_local!` and libtest gives each test its own
    /// thread, so this reads only what the test itself emitted.
    fn active_flows_gauge() -> i64 {
        METRICS.with(|metrics| {
            metrics
                .borrow_mut()
                .dump_local_proxy_metrics()
                .get(names::udp::ACTIVE_FLOWS)
                .and_then(|metric| match metric.inner {
                    Some(filtered_metrics::Inner::Gauge(value)) => Some(value as i64),
                    _ => None,
                })
                .unwrap_or(0)
        })
    }

    /// A worker holding one activated UDP listener, a frontend and one backend,
    /// plus the real client and backend sockets. The UDP data path is driven for
    /// real on loopback because the orphaning these tests pin — the shell's
    /// `upstream_to_flow` / `flow_to_upstream` / `upstream_sockets` maps going
    /// empty under a live `UdpManager` — is only observable end to end.
    fn udp_worker_with_backend(
        server: &mut Server,
        address: SocketAddress,
    ) -> (StdUdpSocket, StdUdpSocket) {
        // A backend belongs to its cluster: add the cluster first.
        server.notify_proxys(WorkerRequest {
            id: "test-add-udp-cluster".to_owned(),
            content: RequestType::AddCluster(Cluster {
                cluster_id: UDP_FLOW_CLUSTER.to_owned(),
                ..Default::default()
            })
            .into(),
        });
        server.notify_proxys(WorkerRequest {
            id: "test-add-udp-front".to_owned(),
            content: RequestType::AddUdpFrontend(RequestUdpFrontend {
                cluster_id: UDP_FLOW_CLUSTER.to_owned(),
                address,
                tags: Default::default(),
            })
            .into(),
        });

        let backend_socket =
            StdUdpSocket::bind("127.0.0.1:0").expect("could not bind the test UDP backend");
        backend_socket
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("could not set the backend read timeout");
        let backend_address = backend_socket
            .local_addr()
            .expect("the test UDP backend must have a local address");

        server.notify_proxys(WorkerRequest {
            id: "test-add-udp-backend".to_owned(),
            content: RequestType::AddBackend(AddBackend {
                cluster_id: UDP_FLOW_CLUSTER.to_owned(),
                backend_id: format!("{UDP_FLOW_CLUSTER}-0"),
                address: backend_address.into(),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                sticky_id: None,
                backup: None,
                unix_path: None,
                max_connections: None,
            })
            .into(),
        });

        let client_socket =
            StdUdpSocket::bind("127.0.0.1:0").expect("could not bind the test UDP client");
        (client_socket, backend_socket)
    }

    /// Send one datagram from `client` to the listener and drive a single
    /// READABLE event through `Worker::ready`, exactly as the event loop does.
    /// Returns what reached the backend within its read timeout, or `None` when
    /// nothing was forwarded. Loopback `send_to` has already queued the datagram
    /// on the listener socket by the time it returns, so one pass is enough.
    fn forward_one(
        server: &mut Server,
        listen_token: Token,
        listen_address: SocketAddress,
        client: &StdUdpSocket,
        backend: &StdUdpSocket,
        payload: &[u8],
    ) -> Option<Vec<u8>> {
        let target: std::net::SocketAddr = listen_address.into();
        client
            .send_to(payload, target)
            .expect("the test client must reach the UDP listener");
        server.ready(listen_token, Ready::READABLE);

        let mut received = [0u8; 64];
        backend
            .recv_from(&mut received)
            .ok()
            .map(|(len, _)| received[..len].to_vec())
    }

    /// FAILURE MODE 3, the residual of the listener-slot change: a SECOND
    /// `ActivateListener` for a listener that is already active must not rebuild
    /// its session.
    ///
    /// `UdpListener::activate` short-circuits on its own `active` flag and
    /// answers `Ok(self.token)` without doing any work, so `Ok(token)` does not
    /// mean this call activated anything — and the arm used to run
    /// `build_session` + `*slot = session` on that answer regardless.
    ///
    /// To SEE THIS RED: in `notify_activate_listener`'s UDP arm, drop the
    /// `if !session_installed` guard so `build_session` and the slab write run
    /// unconditionally again — the second activate then installs a fresh
    /// session and the `Rc::ptr_eq` assertion fails with "a repeated
    /// ActivateListener must not replace the live UDP listener session".
    #[test]
    fn a_duplicate_udp_activate_keeps_the_live_listener_session() {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listen_token = add_udp_listener(&mut server, address);
        activate(&mut server, address, ListenerType::Udp);

        let installed = slab_session(&server, listen_token);

        let response = server.notify_activate_listener(
            "test-activate-twice",
            &ActivateListener {
                interface: None,
                address,
                proxy: ListenerType::Udp as i32,
                from_scm: false,
            },
        );
        // The response an already-active listener must get. `ok` and not an
        // error: `ConfigState::activate_listener` answers `Ok(())` for the same
        // repeat, `generate_activate_requests` re-emits one per active listener
        // on every state replay, and the HTTP/HTTPS/TCP arms all answer `ok`
        // for their own repeats. Erroring here would fail an ordinary replay and
        // make the worker disagree with the state the main process persisted.
        assert_eq!(
            response.status,
            ResponseStatus::Ok as i32,
            "a repeated ActivateListener on an active UDP listener must answer ok: {response:?}"
        );
        assert_eq!(
            slot_state(&server, listen_token),
            Some((Protocol::UDPListen, false)),
            "the real UdpListenerSession must still be the one in the slab"
        );
        assert!(
            Rc::ptr_eq(&installed, &slab_session(&server, listen_token)),
            "a repeated ActivateListener must not replace the live UDP listener session"
        );
    }

    /// `ActivateListener` binds and registers the socket first and builds the
    /// listener's session second. When the second step fails — the epoll
    /// descriptor cannot be duplicated (`Registry::try_clone`) once the
    /// process is out of descriptors — the control plane is told the
    /// activation failed, so the worker must be left as it was: a listener
    /// that is not active. A listener left active keeps its socket bound and
    /// registered under a token whose slab slot holds the inert placeholder,
    /// so datagrams queue in the kernel and nothing ever reads them.
    ///
    /// `UdpProxy::build_session` (`crates/proto/src/udp.rs`) is made to answer `None`
    /// by dropping the listener's flow manager, the same exit a failed
    /// `Registry::try_clone` takes. The real `EMFILE` needs a process-wide
    /// descriptor limit, which no test can lower while its siblings run, and
    /// re-executing the test binary for it forks while they hold sockets: the
    /// child's copies kept their ports bound and their listeners open.
    #[test]
    fn a_udp_activation_whose_session_cannot_be_built_leaves_no_active_listener() {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let token = add_udp_listener(&mut server, address);
        let key: ListenerKey = address.into();
        assert_eq!(
            server.udp.borrow().inherited_socket_fate(&key),
            crate::InheritedSocketFate::Adopted,
            "test setup: an added listener is not active"
        );

        server.udp.borrow_mut().forget_manager(token);
        let response = server.notify_activate_listener(
            "test-activate",
            &ActivateListener {
                interface: None,
                address,
                proxy: ListenerType::Udp as i32,
                from_scm: false,
            },
        );

        assert_eq!(
            response.status,
            ResponseStatus::Failure as i32,
            "test setup: the session cannot be built, so the activation fails: {response:?}"
        );
        assert!(
            response
                .message
                .contains("Could not build the UDP listener session"),
            "test setup: the activation failed at the session, not at the bind: {response:?}"
        );
        assert_ne!(
            server.udp.borrow().inherited_socket_fate(&key),
            crate::InheritedSocketFate::Refused,
            "an activation that failed must not leave the listener active: its socket \
             stays bound and registered while no session reads it"
        );
    }

    /// The other exit of the same step: the session is built, and the listener's
    /// reserved slab slot is gone, so it cannot be installed. The slot is
    /// reserved for the listener's whole lifetime, so this is an invariant break
    /// and no real request reaches it; the test frees the slot by hand.
    ///
    /// The activation is taken back whole, the built session included, and a
    /// retried activation heals the listener: it binds the address again and
    /// installs a session, which it would not if the session of the failed
    /// attempt were still recorded as installed
    /// (`UdpProxy::has_listener_session`).
    ///
    /// To SEE THIS RED: in that arm, answer `worker_response_error` instead of
    /// calling `abandon_udp_activation`: the first assertion on the listener's
    /// fate fails with "an activation that failed must not leave the listener
    /// active".
    #[test]
    fn a_udp_activation_without_a_session_slot_is_taken_back_and_can_be_retried() {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let token = add_udp_listener(&mut server, address);
        let key: ListenerKey = address.into();
        let request = ActivateListener {
            interface: None,
            address,
            proxy: ListenerType::Udp as i32,
            from_scm: false,
        };

        server.sessions.borrow_mut().slab.remove(token.0);
        let response = server.notify_activate_listener("test-activate", &request);

        assert_eq!(
            response.status,
            ResponseStatus::Failure as i32,
            "test setup: with no slot the session cannot be installed: {response:?}"
        );
        assert!(
            response.message.contains("has no session slot"),
            "test setup: the activation failed at the slot: {response:?}"
        );
        assert_ne!(
            server.udp.borrow().inherited_socket_fate(&key),
            crate::InheritedSocketFate::Refused,
            "an activation that failed must not leave the listener active"
        );
        assert!(
            !server.udp.borrow().has_listener_session(token),
            "a session that never reached the slab must not stay recorded as installed"
        );

        // The slab hands the freed key back to the next entry: put the
        // placeholder there again, as `AddListener` reserved it.
        {
            let mut sessions = server.sessions.borrow_mut();
            let entry = sessions.slab.vacant_entry();
            assert_eq!(entry.key(), token.0, "test setup: the freed key is reused");
            entry.insert(Rc::new(RefCell::new(ListenSession {
                protocol: Protocol::UDPListen,
            })));
        }
        let response = server.notify_activate_listener("test-activate-again", &request);

        assert_eq!(
            response.status,
            ResponseStatus::Ok as i32,
            "a retried activation must succeed: {response:?}"
        );
        assert_eq!(
            slot_state(&server, token),
            Some((Protocol::UDPListen, false)),
            "the retried activation must install the real UdpListenerSession"
        );
        assert_eq!(
            server.udp.borrow().inherited_socket_fate(&key),
            crate::InheritedSocketFate::Refused,
            "the retried activation leaves the listener active"
        );
    }

    /// The consequence of that rebuild, end to end. The displaced session took
    /// the whole shell side of every flow with it — `upstream_sockets`,
    /// `upstream_to_flow`, `flow_to_upstream` — while the proxy kept the shared
    /// `UdpManager` and its flow table. `close()` is a `ProxySession` method and
    /// not `Drop`, so nothing tore those flows down; they simply stopped
    /// forwarding while `udp.active_flows` went on counting them.
    ///
    /// To SEE THIS RED: in `notify_activate_listener`'s UDP arm, drop the
    /// `if !session_installed` guard — the datagram sent after the duplicate
    /// activate then never reaches the backend and the assertion fails with
    /// "an in-flight UDP flow must survive a repeated ActivateListener".
    #[test]
    fn in_flight_udp_flows_survive_a_duplicate_udp_activate() {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listen_token = add_udp_listener(&mut server, address);
        activate(&mut server, address, ListenerType::Udp);
        let (client, backend) = udp_worker_with_backend(&mut server, address);

        assert_eq!(
            forward_one(
                &mut server,
                listen_token,
                address,
                &client,
                &backend,
                b"before"
            )
            .as_deref(),
            Some(&b"before"[..]),
            "the flow must be established before the duplicate activate"
        );
        assert_eq!(
            active_flows_gauge(),
            1,
            "one established flow must be on the gauge"
        );

        activate(&mut server, address, ListenerType::Udp);

        // The gauge counts what the manager holds, and the manager is retained
        // across the rebuild — so the gauge alone cannot tell a live flow from
        // an orphaned one. Assert both together: the flow the gauge claims must
        // still be a flow the data path can serve.
        assert_eq!(
            active_flows_gauge(),
            1,
            "a repeated ActivateListener must neither open nor evict a flow"
        );
        assert_eq!(
            forward_one(
                &mut server,
                listen_token,
                address,
                &client,
                &backend,
                b"after"
            )
            .as_deref(),
            Some(&b"after"[..]),
            "an in-flight UDP flow must survive a repeated ActivateListener"
        );
    }

    /// The resource the rebuild strands for good. Every flow holds one extra
    /// slab slot for its upstream socket, and `on_close_flow` reaches that slot
    /// only through `flow_to_upstream`. A replacement session's map is empty, so
    /// the eventual manager-driven teardown frees the flow, balances the gauge —
    /// and leaves the upstream slot allocated for the worker's whole life.
    ///
    /// To SEE THIS RED: in `notify_activate_listener`'s UDP arm, drop the
    /// `if !session_installed` guard — the deactivate then leaves the upstream
    /// slot behind and the assertion fails with "tearing the listener down must
    /// release every per-flow slab slot".
    #[test]
    fn a_duplicate_udp_activate_strands_no_upstream_slab_slot() {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listen_token = add_udp_listener(&mut server, address);
        activate(&mut server, address, ListenerType::Udp);
        let (client, backend) = udp_worker_with_backend(&mut server, address);

        // Baseline AFTER the listener exists: its own reserved slot is part of
        // `base_sessions_count` and is not what this test measures.
        let baseline = server.sessions.borrow().slab.len();

        assert!(
            forward_one(
                &mut server,
                listen_token,
                address,
                &client,
                &backend,
                b"flow"
            )
            .is_some(),
            "the flow must be established before the duplicate activate"
        );
        assert_eq!(
            server.sessions.borrow().slab.len(),
            baseline + 1,
            "an established flow owns exactly one upstream slab slot"
        );

        activate(&mut server, address, ListenerType::Udp);
        deactivate(&mut server, address, ListenerType::Udp);

        assert_eq!(
            server.sessions.borrow().slab.len(),
            baseline,
            "tearing the listener down must release every per-flow slab slot"
        );
        assert_eq!(
            active_flows_gauge(),
            0,
            "tearing the listener down must return the active-flows gauge to zero"
        );
    }

    /// The path that reaches this arm without anyone typing a command:
    /// `load_state` replays the state the main process persisted, and
    /// `ConfigState::generate_activate_requests` emits one `ActivateListener`
    /// per ACTIVE listener. For a worker whose listener is already up, that
    /// replay is a duplicate activate by construction — the ordinary case, not
    /// an operator mistake, which is why this arm answers `ok` instead of
    /// surfacing the repeat as an error.
    ///
    /// Driven through the real `ConfigState` rather than a hand-written
    /// `ActivateListener`, so the test breaks if that emission ever changes.
    ///
    /// To SEE THIS RED: in `notify_activate_listener`'s UDP arm, drop the
    /// `if !session_installed` guard — the replay then rebuilds the session and
    /// the `Rc::ptr_eq` assertion fails with "replaying ActivateListener must
    /// leave the live UDP listener session in place".
    #[test]
    fn replaying_activate_listener_is_a_clean_no_op_for_an_active_udp_listener() {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listener_config = ListenerBuilder::new_udp(address)
            .to_udp(None)
            .expect("could not build a UdpListenerConfig for the test");

        // Through `notify_proxys` so the worker's own `ConfigState` records the
        // listener and its activation, exactly as a live worker's does.
        server.notify_proxys(WorkerRequest {
            id: "test-add-udp".to_owned(),
            content: RequestType::AddUdpListener(listener_config).into(),
        });
        server.notify_proxys(WorkerRequest {
            id: "test-activate".to_owned(),
            content: RequestType::ActivateListener(ActivateListener {
                interface: None,
                address,
                proxy: ListenerType::Udp as i32,
                from_scm: false,
            })
            .into(),
        });
        let listen_token = server
            .udp
            .borrow()
            .listener_token(&address.into())
            .expect("the added UDP listener must own a token");
        let installed = slab_session(&server, listen_token);

        let replayed: Vec<ActivateListener> = server
            .config_state
            .generate_activate_requests()
            .into_iter()
            .filter_map(|request| match request.request_type {
                Some(RequestType::ActivateListener(activate)) => Some(activate),
                _ => None,
            })
            .collect();
        assert_eq!(
            replayed.len(),
            1,
            "an active UDP listener must be replayed exactly once: {replayed:?}"
        );

        for activate in &replayed {
            let response = server.notify_activate_listener("test-replay", activate);
            assert_eq!(
                response.status,
                ResponseStatus::Ok as i32,
                "a replayed ActivateListener must answer ok: {response:?}"
            );
        }

        assert_eq!(
            slot_state(&server, listen_token),
            Some((Protocol::UDPListen, false)),
            "the replay must leave the real UdpListenerSession in the slab"
        );
        assert!(
            Rc::ptr_eq(&installed, &slab_session(&server, listen_token)),
            "replaying ActivateListener must leave the live UDP listener session in place"
        );
    }

    /// The other end of the lifetime. Reserving the slot across a deactivate is
    /// only sound if something releases it: no proxy's `remove_listener`
    /// touches the session slab, so `RemoveListener` is the sole release point.
    /// Without it each add/remove cycle would strand one slab key — and
    /// `base_sessions_count`, lowered by each `RemoveListener` that releases a
    /// slot, would drift below the number of occupied slots, so a soft stop
    /// would wait for sessions that do not exist.
    ///
    /// Three full cycles, because a leak is only visible as growth, and every
    /// other one removes the listener while it is still ACTIVATED: that path
    /// drops a live `UdpListenerSession` out of the slab — the Rc that, left
    /// there, also pinned the listener's `UdpSocket` open and kept `ready()`
    /// dispatching to a removed listener.
    ///
    /// To SEE THIS RED: drop the `if let Some(token) = listen_token` block from
    /// `notify_proxys`'s `RemoveListener` arm — the slab then grows by one slot
    /// per cycle and the assertion fails with "cycle 0: removing a listener
    /// must release its reserved slot".
    #[test]
    fn removing_a_listener_releases_its_reserved_slab_slot() {
        let mut server = bare_server();
        let baseline = server.sessions.borrow().slab.len();
        let base_sessions_count = server.base_sessions_count;

        for cycle in 0..3 {
            let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let listen_token = add_udp_listener(&mut server, address);
            activate(&mut server, address, ListenerType::Udp);
            if cycle % 2 == 0 {
                deactivate(&mut server, address, ListenerType::Udp);
            }

            server.notify_proxys(WorkerRequest {
                id: "test-remove".to_owned(),
                content: RequestType::RemoveListener(RemoveListener {
                    interface: None,
                    address,
                    proxy: ListenerType::Udp as i32,
                })
                .into(),
            });

            assert!(
                !server.sessions.borrow().slab.contains(listen_token.0),
                "cycle {cycle}: removing a listener must release its reserved slot"
            );
            assert_eq!(
                server.sessions.borrow().slab.len(),
                baseline,
                "cycle {cycle}: the slab must return to its baseline occupancy"
            );
            assert_eq!(
                server.base_sessions_count, base_sessions_count,
                "cycle {cycle}: base_sessions_count must track the reserved slots"
            );
        }
    }

    /// `base_sessions_count` counts the slab slots that are not client
    /// sessions, so it may only fall when a slot is actually released. A
    /// `RemoveListener` for an address the proxy does not know (a listener the
    /// worker refused to add, or one it removed already) releases no slot, and
    /// must leave the count where it was.
    ///
    /// To SEE THIS RED: in the `RemoveListener` arm of `Worker::notify_proxys`,
    /// move `self.base_sessions_count -= 1;` out of the
    /// `if let Some(token) = listen_token` block to just before
    /// `let address = remove.listener_key();`, as it was before the fix. The
    /// last assertion then fails with "removing an unknown listener released
    /// no slot, so base_sessions_count must not move".
    #[test]
    fn removing_an_unknown_listener_leaves_base_sessions_count_unchanged() {
        let mut server = bare_server();
        let slab_len = server.sessions.borrow().slab.len();
        let base_sessions_count = server.base_sessions_count;
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());

        server.notify_proxys(WorkerRequest {
            id: "test-remove-unknown".to_owned(),
            content: RequestType::RemoveListener(RemoveListener {
                interface: None,
                address,
                proxy: ListenerType::Udp as i32,
            })
            .into(),
        });

        assert_eq!(
            server.sessions.borrow().slab.len(),
            slab_len,
            "removing an unknown listener must not touch the slab"
        );
        assert_eq!(
            server.base_sessions_count, base_sessions_count,
            "removing an unknown listener released no slot, so base_sessions_count must not move"
        );
    }

    /// The soft-stop exit test is `slab.len() <= base_sessions_count`. A soft
    /// stop leaves the listeners and their slots, and
    /// `ListenSession::shutting_down` never closes them, so the worker leaves
    /// the drain only through that count. A `RemoveListener` that reaches the
    /// draining worker after the stop (an untargeted scatter does) must not
    /// lower the count under the slots that are still there: the worker would
    /// then never answer the `SoftStop` it was given.
    ///
    /// To SEE THIS RED: in the `RemoveListener` arm of `Worker::notify_proxys`,
    /// delete the call of `remove_listener_slot`. The assertion then fails with
    /// "a draining worker holding no client session must finish its soft stop".
    #[test]
    fn a_remove_listener_after_a_soft_stop_does_not_stall_the_drain() {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        add_udp_listener(&mut server, address);
        activate(&mut server, address, ListenerType::Udp);

        server.shutting_down = Some("test-soft-stop".to_owned());
        let entries = server.sessions.borrow().slab.len();
        server.last_sessions_len = entries;
        server.notify_proxys(WorkerRequest {
            id: "test-soft-stop".to_owned(),
            content: RequestType::SoftStop(SoftStop {}).into(),
        });
        server.notify_proxys(WorkerRequest {
            id: "test-remove-after-soft-stop".to_owned(),
            content: RequestType::RemoveListener(RemoveListener {
                interface: None,
                address,
                proxy: ListenerType::Udp as i32,
            })
            .into(),
        });

        assert!(
            server.shut_down_sessions(),
            "a draining worker holding no client session must finish its soft stop: \
             slab.len() = {}, base_sessions_count = {}",
            server.sessions.borrow().slab.len(),
            server.base_sessions_count
        );
    }

    /// A soft stop is terminal: the worker stops accepting and leaves once the
    /// last session is gone (`doc/lifetime_of_a_session.md`, soft stop). The
    /// main process scatters `AddListener` to `Stopping` workers too, and
    /// `ActivateListener` when they all stop. Activating a listener added for a
    /// NEW address during the drain would bind a fresh `SO_REUSEPORT` socket: the
    /// kernel would hand the draining worker a share of the new connections, and
    /// the same turn's `shut_down_sessions` would close each one before a byte is
    /// read. A draining worker must refuse to bring a listener back, so the
    /// address must not be reachable afterwards.
    ///
    /// Both orders go through `Worker::notify_proxys`, the worker's entry
    /// point, so a refusal anywhere on the worker side passes, and so does
    /// either answer to the orders (a refusal, or an ok that binds nothing):
    /// the defect is the bound socket, not the answer. The kernel completes a
    /// TCP handshake into the backlog of any listening socket, so a successful
    /// connect proves the socket was bound and listening; the port
    /// reservation of `provide_port` never listens.
    ///
    /// To SEE THIS RED: in `Worker::notify_activate_listener`, delete the
    /// `if self.shutting_down.is_some() { … }` guard that answers "Could not
    /// activate listener …: the worker is shutting down". The activation is
    /// then answered ok and the assertion fails with "a draining worker must
    /// not accept connections on a listener ordered after its soft stop".
    #[test]
    fn a_listener_ordered_after_a_soft_stop_is_not_brought_back() {
        let mut server = bare_server();
        server.shutting_down = Some("test-soft-stop".to_owned());
        let entries = server.sessions.borrow().slab.len();
        server.last_sessions_len = entries;
        server.notify_proxys(WorkerRequest {
            id: "test-soft-stop".to_owned(),
            content: RequestType::SoftStop(SoftStop {}).into(),
        });

        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listener_config = ListenerBuilder::new_tcp(address)
            .to_tcp(None)
            .expect("could not build a TcpListenerConfig for the test");
        for (id, order) in [
            (
                "test-add-after-soft-stop",
                RequestType::AddTcpListener(listener_config),
            ),
            (
                "test-activate-after-soft-stop",
                RequestType::ActivateListener(ActivateListener {
                    interface: None,
                    address,
                    proxy: ListenerType::Tcp as i32,
                    from_scm: false,
                }),
            ),
        ] {
            server.notify_proxys(WorkerRequest {
                id: id.to_owned(),
                content: order.into(),
            });
        }
        let answers: Vec<(String, i32)> = QUEUE.with(|queue| {
            queue
                .borrow()
                .iter()
                .filter(|answer| answer.id.ends_with("-after-soft-stop"))
                .map(|answer| (answer.id.to_owned(), answer.status))
                .collect()
        });

        let socket_address: SocketAddr = address.into();
        assert!(
            std::net::TcpStream::connect_timeout(&socket_address, Duration::from_secs(1)).is_err(),
            "a draining worker must not accept connections on a listener ordered after its soft \
             stop (answers: {answers:?})"
        );
    }

    /// The refusal of an activation after a soft stop answers a failure that
    /// names the address, leaves the listener the worker added inactive in the
    /// worker's own state (`finish_proxy_order` rolls the activation back), and
    /// does not stall the drain: the added listener holds a slab slot that
    /// `base_sessions_count` counts, so `shut_down_sessions` still finishes.
    ///
    /// To SEE THIS RED: remove the `shutting_down` guard of
    /// `Worker::notify_activate_listener`; the first assertion fails, the
    /// activation having answered ok.
    #[test]
    fn a_refused_activation_after_a_soft_stop_names_the_address_and_keeps_the_drain_finishable() {
        let mut server = bare_server();
        server.shutting_down = Some("test-soft-stop".to_owned());
        let entries = server.sessions.borrow().slab.len();
        server.last_sessions_len = entries;
        server.notify_proxys(WorkerRequest {
            id: "test-soft-stop".to_owned(),
            content: RequestType::SoftStop(SoftStop {}).into(),
        });

        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let activate = ActivateListener {
            interface: None,
            address,
            proxy: ListenerType::Tcp as i32,
            from_scm: false,
        };
        let listener_config = ListenerBuilder::new_tcp(address)
            .to_tcp(None)
            .expect("could not build a TcpListenerConfig for the test");
        server.notify_proxys(WorkerRequest {
            id: "test-refused-add".to_owned(),
            content: RequestType::AddTcpListener(listener_config).into(),
        });
        server.notify_proxys(WorkerRequest {
            id: "test-refused-activate".to_owned(),
            content: RequestType::ActivateListener(activate.to_owned()).into(),
        });
        let activation = QUEUE
            .with(|queue| {
                queue
                    .borrow()
                    .iter()
                    .find(|answer| answer.id == "test-refused-activate")
                    .cloned()
            })
            .expect("the worker must answer the activation");

        assert_eq!(
            activation.status,
            ResponseStatus::Failure as i32,
            "a draining worker must refuse to activate a listener: {activation:?}"
        );
        let socket_address: SocketAddr = address.into();
        assert!(
            activation.message.contains(&socket_address.to_string()),
            "the refusal must name the address: {activation:?}"
        );
        assert!(
            server
                .config_state
                .tcp_listeners
                .get(&activate.listener_key())
                .is_some_and(|listener| !listener.active),
            "the worker's own state must keep the refused listener inactive"
        );
        assert!(
            server.shut_down_sessions(),
            "a refused activation must not stall the drain: slab.len() = {}, \
             base_sessions_count = {}",
            server.sessions.borrow().slab.len(),
            server.base_sessions_count
        );
    }

    /// The UDP per-source flow limit is opt-in per cluster: a global
    /// `max_connections_per_ip` / `max_connections_per_subnet` — here set at
    /// runtime, as an operator would for HTTP/TCP — never reaches a UDP
    /// listener, while the cluster's own `max_connections_per_ip` does, and
    /// sheds a new port of an address that holds its limit.
    ///
    /// To SEE THIS RED: in `UdpProxy::cluster_config_for`, replace
    /// `per_ip.unwrap_or(0)` with
    /// `per_ip.unwrap_or(self.sessions.borrow().max_connections_per_ip)`, so
    /// UDP inherits the global default; the first assertion then reads `1`.
    #[test]
    fn udp_flow_limits_come_from_the_cluster_not_the_global_defaults() {
        use std::{net::SocketAddr, time::Instant};

        use crate::protocol::udp::{
            BackendId, BackendSource, ManagerInput, MetricEvent, Output, UdpManager,
        };

        struct OneBackend;
        impl BackendSource for OneBackend {
            fn select(
                &mut self,
                _cluster: &str,
                _key: Option<u64>,
                _now: Instant,
            ) -> Option<(BackendId, SocketAddr)> {
                Some(("b".to_owned(), SocketAddr::from(([127, 0, 0, 1], 5353))))
            }
        }
        // Feed one datagram from `port` of one address; `true` when it opened
        // a flow, `false` when it was shed at the per-source limit.
        fn admit(manager: &RefCell<UdpManager>, port: u16) -> bool {
            let mut manager = manager.borrow_mut();
            manager.handle_input(
                ManagerInput::ClientDatagram {
                    src: SocketAddr::from(([192, 0, 2, 1], port)),
                    dst: SocketAddr::from(([192, 0, 2, 53], 53)),
                    payload: b"q",
                    backends: &mut OneBackend,
                },
                Instant::now(),
            );
            let mut opened = false;
            let mut shed = false;
            while let Some(out) = manager.poll_output() {
                opened |= matches!(out, Output::OpenUpstream { .. });
                shed |= matches!(out, Output::Metric(MetricEvent::FlowShedSourceLimit));
            }
            assert_ne!(opened, shed, "a datagram is either admitted or shed");
            opened
        }
        fn add_cluster(server: &mut Server, max_connections_per_ip: Option<u64>) {
            server.notify_proxys(WorkerRequest {
                id: "test-add-cluster".to_owned(),
                content: RequestType::AddCluster(Cluster {
                    cluster_id: "udp-limits".to_owned(),
                    max_connections_per_ip,
                    ..Default::default()
                })
                .into(),
            });
        }

        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let token = add_udp_listener(&mut server, address);
        server.notify(WorkerRequest {
            id: "test-set-per-ip".to_owned(),
            content: RequestType::SetMaxConnectionsPerIp(1).into(),
        });
        server.notify(WorkerRequest {
            id: "test-set-per-subnet".to_owned(),
            content: RequestType::SetMaxConnectionsPerSubnet(1).into(),
        });
        add_cluster(&mut server, None);
        server.notify_proxys(WorkerRequest {
            id: "test-add-udp-front".to_owned(),
            content: RequestType::AddUdpFrontend(RequestUdpFrontend {
                cluster_id: "udp-limits".to_owned(),
                address,
                tags: Default::default(),
            })
            .into(),
        });
        let manager = server
            .udp
            .borrow()
            .manager(token)
            .expect("the UDP listener must own a flow manager");

        {
            let manager = manager.borrow();
            let cfg = manager.cluster_config();
            assert_eq!(
                cfg.max_flows_per_ip, 0,
                "the global per-IP default must not apply to UDP"
            );
            assert_eq!(
                cfg.max_flows_per_subnet, 0,
                "the global per-subnet default must not apply to UDP"
            );
        }
        assert!(admit(&manager, 1000));
        assert!(
            admit(&manager, 1001),
            "a global limit of 1 must not shed a second UDP flow"
        );

        add_cluster(&mut server, Some(2));
        assert_eq!(manager.borrow().cluster_config().max_flows_per_ip, 2);
        assert!(
            !admit(&manager, 1002),
            "the cluster's own limit of 2 counts the two open flows and sheds a third"
        );
    }

    /// A worker holding one activated HTTP or HTTPS listener, built like
    /// `server_with_tcp_listener`: the listen token carries a `ListenSession`
    /// placeholder, and the listener is also known to the worker's
    /// `ConfigState`, where a real `RemoveListener` finds it.
    fn server_with_l7_listener(https: bool) -> (Server, Token, SocketAddress) {
        let ServerParts {
            event_loop,
            registry,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");
        let (_command_channel, proxy_channel) =
            Channel::generate(1000, 10000).expect("could not generate a test channel");

        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listen_token = {
            let mut session_manager = sessions.borrow_mut();
            let entry = session_manager.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(ListenSession {
                protocol: if https {
                    Protocol::HTTPSListen
                } else {
                    Protocol::HTTPListen
                },
            })));
            token
        };

        let (http, https_proxy, request_type) = if https {
            let config = ListenerBuilder::new_https(address)
                .to_tls(None)
                .expect("could not build an HttpsListenerConfig for the test");
            let mut proxy =
                https::HttpsProxy::new(registry, sessions.clone(), pool.clone(), backends.clone());
            proxy
                .add_listener(config.clone(), listen_token)
                .expect("could not add the test HTTPS listener");
            proxy
                .activate_listener(&address.into(), None)
                .expect("could not activate the test HTTPS listener");
            (None, Some(proxy), RequestType::AddHttpsListener(config))
        } else {
            let config = ListenerBuilder::new_http(address)
                .to_http(None)
                .expect("could not build an HttpListenerConfig for the test");
            let mut proxy =
                http::HttpProxy::new(registry, sessions.clone(), pool.clone(), backends.clone());
            proxy
                .add_listener(config.clone(), listen_token)
                .expect("could not add the test HTTP listener");
            proxy
                .activate_listener(&address.into(), None)
                .expect("could not activate the test HTTP listener");
            (Some(proxy), None, RequestType::AddHttpListener(config))
        };

        let mut server = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            http,
            https_proxy,
            None,
            server_config,
            None,
            false,
        )
        .expect("could not build the test server");
        server
            .config_state
            .dispatch(&Request {
                request_type: Some(request_type),
            })
            .expect("the worker state must accept the test listener");
        (server, listen_token, address)
    }

    /// Leave one client session alive on the activated `proxy` listener at
    /// `address`, remove the listener the way the main process does, and
    /// assert that it no longer listens.
    ///
    /// The session keeps the listener object alive through the `Rc` it
    /// clones, so dropping the proxy's map entry alone does not drop the
    /// socket: it stays open, listening and registered in epoll under the
    /// slab token the `RemoveListener` arm has just freed, and keeps
    /// completing handshakes nobody accepts until the last session of that
    /// listener closes.
    fn assert_removal_closes_the_socket_while_a_session_holds_the_listener(
        server: &mut Server,
        listen_token: Token,
        address: SocketAddress,
        proxy: ListenerType,
    ) {
        use std::{
            net::{SocketAddr, TcpStream},
            time::Duration,
        };

        let protocol = match proxy {
            ListenerType::Http => Protocol::HTTPListen,
            ListenerType::Https => Protocol::HTTPSListen,
            ListenerType::Tcp => Protocol::TCPListen,
            other => panic!("not a stream listener: {other:?}"),
        };

        // One live client session: accepted, then turned into a session that
        // clones the listener `Rc`.
        let socket_address: SocketAddr = address.into();
        let _client = TcpStream::connect_timeout(&socket_address, Duration::from_secs(5))
            .expect("the activated listener must accept a connection");
        server.accept(ListenToken(listen_token.0), protocol);
        server.create_sessions();
        assert_eq!(
            server.sessions.borrow().nb_connections,
            1,
            "the setup client must have become a live {proxy:?} session"
        );

        server.notify_proxys(WorkerRequest {
            id: "test-remove".to_owned(),
            content: RequestType::RemoveListener(RemoveListener {
                interface: None,
                address,
                proxy: proxy as i32,
            })
            .into(),
        });

        let still_mapped = match proxy {
            ListenerType::Http => server.http.borrow().listener_token(&address.into()),
            ListenerType::Https => server.https.borrow().listener_token(&address.into()),
            _ => server.tcp.borrow().listener_token(&address.into()),
        };
        assert!(
            still_mapped.is_none(),
            "the {proxy:?} proxy must have dropped the removed listener from its map"
        );
        assert_eq!(
            server.sessions.borrow().nb_connections,
            1,
            "removing a listener must not have closed the client session by itself"
        );
        let after_removal = TcpStream::connect_timeout(&socket_address, Duration::from_secs(5));
        assert!(
            after_removal.is_err(),
            "a removed {proxy:?} listener must stop listening: the socket stayed open because \
             the live session still holds the listener, and the kernel completed this handshake \
             into a backlog nobody will ever accept"
        );
    }

    #[test]
    fn removing_an_activated_tcp_listener_closes_its_socket_while_a_session_holds_it() {
        let (mut server, listen_token, address) = server_with_tcp_listener();
        let cluster_id = "remove-listener-live-session";

        // `server_with_tcp_listener` installs the listener in the proxy only.
        // A real worker also holds it in its `ConfigState`, where the main
        // process's `RemoveListener` finds it.
        server
            .config_state
            .dispatch(&Request {
                request_type: Some(RequestType::AddTcpListener(
                    ListenerBuilder::new_tcp(address)
                        .to_tcp(None)
                        .expect("could not build a TcpListenerConfig for the test"),
                )),
            })
            .expect("the worker state must accept the test TCP listener");

        // `TcpProxy::create_session` refuses a listener with no cluster.
        for (id, request) in [
            (
                "test-add-cluster",
                RequestType::AddCluster(Cluster {
                    cluster_id: cluster_id.to_owned(),
                    ..Default::default()
                }),
            ),
            (
                "test-add-tcp-front",
                RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: cluster_id.to_owned(),
                    address,
                    ..Default::default()
                }),
            ),
        ] {
            server.notify_proxys(WorkerRequest {
                id: id.to_owned(),
                content: request.into(),
            });
        }
        QUEUE.with(|queue| {
            for response in queue.borrow_mut().drain(..) {
                assert_eq!(
                    response.status,
                    ResponseStatus::Ok as i32,
                    "the setup order {} must succeed: {response:?}",
                    response.id
                );
            }
        });

        assert_removal_closes_the_socket_while_a_session_holds_the_listener(
            &mut server,
            listen_token,
            address,
            ListenerType::Tcp,
        );
    }

    #[test]
    fn removing_an_activated_http_listener_closes_its_socket_while_a_session_holds_it() {
        let (mut server, listen_token, address) = server_with_l7_listener(false);
        assert_removal_closes_the_socket_while_a_session_holds_the_listener(
            &mut server,
            listen_token,
            address,
            ListenerType::Http,
        );
    }

    #[test]
    fn removing_an_activated_https_listener_closes_its_socket_while_a_session_holds_it() {
        let (mut server, listen_token, address) = server_with_l7_listener(true);
        assert_removal_closes_the_socket_while_a_session_holds_the_listener(
            &mut server,
            listen_token,
            address,
            ListenerType::Https,
        );
    }

    /// A socket accepted on a listener that `RemoveListener` then deletes must
    /// not be served by the next listener of the same protocol.
    ///
    /// `accept_queue` carries only the listen token of the listener that
    /// accepted each socket, and `create_sessions` resolves that token in the
    /// protocol's current listener map when it pops the entry. `RemoveListener`
    /// frees the token's slab slot and the slab hands the freed key to the next
    /// `AddListener`, so an entry left in the queue by the removal (the
    /// listener's readiness event ran before the command in the same
    /// `epoll_wait` result, or `create_sessions` stopped early) is resolved
    /// against a listener the client never connected to: its socket becomes a
    /// session configured by, and routed through, the new listener.
    ///
    /// The test drives that sequence on the worker's own surface: accept one
    /// real loopback connection on listener A, remove A before the queue
    /// drains, add listener B on another address (it must reuse A's token, the
    /// premise), then run `create_sessions`. The socket was accepted on a
    /// listener that no longer exists, so no session may be created for it.
    /// A socket queued at the same time by listener C, which stays, must still
    /// become a session: the removal purges by token, not the whole queue.
    ///
    /// To SEE THIS RED: in `Admission::listener_removed`, delete the
    /// `self.accept_queue.retain(…)` statement, so that it purges
    /// `accept_ready` but not `accept_queue`; the assertion fails with
    /// "a socket accepted on a removed listener must not be served by the
    /// listener that reuses its token". Replacing that `retain` with
    /// `self.accept_queue.clear()` turns the second assertion red instead:
    /// "the socket queued by listener C, which was not removed, must become a
    /// session".
    #[test]
    fn a_socket_queued_for_a_removed_listener_is_not_served_by_the_listener_that_reuses_its_token()
    {
        use std::{net::TcpStream as StdTcpStream, time::Duration};

        let mut server = bare_server();

        let address_a = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let config_a = ListenerBuilder::new_http(address_a)
            .to_http(None)
            .expect("could not build the HTTP listener A configuration");
        server.notify_proxys(WorkerRequest {
            id: "test-add-a".to_owned(),
            content: RequestType::AddHttpListener(config_a).into(),
        });
        let token_a = server
            .http
            .borrow()
            .listener_token(&address_a.into())
            .expect("listener A must own a token");
        activate(&mut server, address_a, ListenerType::Http);

        // One real connection, accepted by listener A and parked in the queue:
        // the state a turn leaves behind when `create_sessions` has not run
        // yet, or stopped early.
        let _client = StdTcpStream::connect_timeout(&address_a.into(), Duration::from_secs(5))
            .expect("the activated HTTP listener A must complete a handshake");
        server.accept(ListenToken(token_a.0), Protocol::HTTPListen);
        assert_eq!(
            server.admission.accept_queue.len(),
            1,
            "premise: listener A must have accepted the connection into the queue"
        );

        // Listener C stays for the whole test: its queued socket must survive
        // the removal of A.
        let address_c = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let config_c = ListenerBuilder::new_http(address_c)
            .to_http(None)
            .expect("could not build the HTTP listener C configuration");
        server.notify_proxys(WorkerRequest {
            id: "test-add-c".to_owned(),
            content: RequestType::AddHttpListener(config_c).into(),
        });
        let token_c = server
            .http
            .borrow()
            .listener_token(&address_c.into())
            .expect("listener C must own a token");
        activate(&mut server, address_c, ListenerType::Http);
        let _client_c = StdTcpStream::connect_timeout(&address_c.into(), Duration::from_secs(5))
            .expect("the activated HTTP listener C must complete a handshake");
        server.accept(ListenToken(token_c.0), Protocol::HTTPListen);
        assert_eq!(
            server.admission.accept_queue.len(),
            2,
            "premise: listener C must have accepted its connection into the queue"
        );

        server.notify_proxys(WorkerRequest {
            id: "test-remove-a".to_owned(),
            content: RequestType::RemoveListener(RemoveListener {
                interface: None,
                address: address_a,
                proxy: ListenerType::Http as i32,
            })
            .into(),
        });
        assert!(
            server
                .http
                .borrow()
                .listener_token(&address_a.into())
                .is_none(),
            "premise: listener A must be gone from the HTTP proxy"
        );

        let address_b = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let config_b = ListenerBuilder::new_http(address_b)
            .to_http(None)
            .expect("could not build the HTTP listener B configuration");
        server.notify_proxys(WorkerRequest {
            id: "test-add-b".to_owned(),
            content: RequestType::AddHttpListener(config_b).into(),
        });
        let token_b = server
            .http
            .borrow()
            .listener_token(&address_b.into())
            .expect("listener B must own a token");
        assert_eq!(
            token_b, token_a,
            "premise: the slab must hand the token freed by the removal to the next listener"
        );

        let connections_before = server.sessions.borrow().nb_connections;
        server.create_sessions();

        assert!(
            server.sessions.borrow().nb_connections <= connections_before + 1,
            "a socket accepted on a removed listener must not be served by the listener that \
             reuses its token"
        );
        assert_eq!(
            server.sessions.borrow().nb_connections,
            connections_before + 1,
            "the socket queued by listener C, which was not removed, must become a session"
        );
    }

    /// A listener slab slot is not a connection. A worker holding more
    /// listeners than its whole accept budget (`10 + 2 * max_connections`,
    /// `SessionManager::accept_slab_threshold`) adds every one of them, on each
    /// of the four protocols, and still admits a connection.
    ///
    /// To SEE THIS RED: on the tree before the fix, the tenth listener is
    /// refused ("listener 9 of 13 must be added whatever the accept budget").
    /// With the fix but `SessionManager::at_capacity` comparing
    /// `self.slab.len()` with the gate again, every listener is added and the
    /// test fails with "a worker serving no connection must admit one,
    /// whatever its listener count".
    #[test]
    fn listener_slots_do_not_consume_the_accept_budget() {
        let mut server = bare_server();
        let max_connections = 1;
        server.sessions.borrow_mut().max_connections = max_connections;
        let budget = 10 + 2 * max_connections;

        for index in 0..=budget {
            let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let response = match index % 4 {
                0 => server.notify_add_http_listener(
                    "test-add-http",
                    ListenerBuilder::new_http(address)
                        .to_http(None)
                        .expect("could not build an HttpListenerConfig for the test"),
                ),
                1 => server.notify_add_https_listener(
                    "test-add-https",
                    ListenerBuilder::new_https(address)
                        .to_tls(None)
                        .expect("could not build an HttpsListenerConfig for the test"),
                ),
                2 => server.notify_add_tcp_listener(
                    "test-add-tcp",
                    ListenerBuilder::new_tcp(address)
                        .to_tcp(None)
                        .expect("could not build a TcpListenerConfig for the test"),
                ),
                _ => server.notify_add_udp_listener(
                    "test-add-udp",
                    ListenerBuilder::new_udp(address)
                        .to_udp(None)
                        .expect("could not build a UdpListenerConfig for the test"),
                ),
            };
            assert_eq!(
                response.status,
                ResponseStatus::Ok as i32,
                "listener {index} of {} must be added whatever the accept budget: {response:?}",
                budget + 1
            );
        }

        assert!(
            server.sessions.borrow().slab.len() > budget,
            "premise: the listener slots alone must outnumber the accept budget"
        );
        assert!(
            server.sessions.borrow_mut().check_limits(),
            "a worker serving no connection must admit one, whatever its listener count"
        );
    }

    /// The listener slot count follows the slots themselves: an added listener
    /// counts one and reserves a slot of capacity on top of the capacity sized
    /// for connections, a refused one counts none, and `RemoveListener` takes
    /// its one back. The session slots charged to the accept gate never move.
    ///
    /// To SEE THIS RED: drop the `self.slab.reserve(..)` call from
    /// `SessionManager::insert_listener_slot` — the first add then fails on
    /// "listener slots must be reserved on top of the capacity sized for
    /// connections" — or drop the decrement from
    /// `SessionManager::remove_listener_slot`, and the test fails with
    /// "RemoveListener must uncount the slot it releases".
    #[test]
    fn listener_slots_are_counted_from_add_to_remove() {
        let mut server = bare_server();
        let session_slots = server.sessions.borrow().session_slots();
        let session_capacity = server.sessions.borrow().session_capacity();
        assert_eq!(server.sessions.borrow().listener_slots(), 0);

        let mut addresses = Vec::new();
        for added in 1..=3 {
            let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let response = server.notify_add_tcp_listener(
                "test-add-tcp",
                ListenerBuilder::new_tcp(address)
                    .to_tcp(None)
                    .expect("could not build a TcpListenerConfig for the test"),
            );
            assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
            addresses.push(address);
            let sessions = server.sessions.borrow();
            assert_eq!(sessions.listener_slots(), added);
            assert_eq!(
                sessions.session_slots(),
                session_slots,
                "a listener slot must not be charged to the accept gate"
            );
            assert!(
                sessions.slab.capacity() >= session_capacity + added,
                "each listener must reserve its slot on top of the capacity sized for connections"
            );
        }

        // A listener its proxy refuses takes no slot and counts none.
        let mut refused =
            ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, provide_port()))
                .to_http(None)
                .expect("could not build an HttpListenerConfig for the test");
        refused
            .answers
            .insert("404".to_owned(), "not a valid http response".to_owned());
        let slab_len = server.sessions.borrow().slab.len();
        let response = server.notify_add_http_listener("test-add-refused", refused);
        assert_eq!(
            response.status,
            ResponseStatus::Failure as i32,
            "{response:?}"
        );
        assert_eq!(server.sessions.borrow().slab.len(), slab_len);
        assert_eq!(server.sessions.borrow().listener_slots(), 3);

        server.notify_proxys(WorkerRequest {
            id: "test-remove".to_owned(),
            content: RequestType::RemoveListener(RemoveListener {
                interface: None,
                address: addresses[0],
                proxy: ListenerType::Tcp as i32,
            })
            .into(),
        });
        let sessions = server.sessions.borrow();
        assert_eq!(
            sessions.listener_slots(),
            2,
            "RemoveListener must uncount the slot it releases"
        );
        assert_eq!(sessions.slab.len(), slab_len - 1);
        assert_eq!(sessions.session_slots(), session_slots);
    }

    /// Listener headroom grows independently from the room already reserved
    /// for sessions. The first listener therefore adds only listener headroom,
    /// and a later listener preserves a larger physical capacity that live
    /// sessions made the slab acquire.
    ///
    /// To SEE THIS RED: replace `Slab::reserve_exact` with `Slab::reserve` in
    /// `SessionManager::insert_listener_slot`. The first listener then doubles
    /// the whole session-sized allocation. Computing the target from
    /// `session_capacity` alone also leaves the second assertion red, because
    /// it spends capacity previously acquired under session load.
    #[test]
    fn listener_headroom_does_not_double_or_consume_session_capacity() {
        let sessions = SessionManager::new(Slab::with_capacity(64), 16, 0, 0, 0, 32, 128);
        let initial_capacity = sessions.borrow().slab.capacity();
        let first_listener = sessions
            .borrow_mut()
            .insert_listener_slot(Protocol::TCPListen);
        let first_listener_capacity = sessions.borrow().slab.capacity();
        assert!(
            first_listener_capacity > initial_capacity,
            "the first listener must add headroom beyond the session capacity"
        );
        assert!(
            first_listener_capacity < initial_capacity * 2,
            "the first listener must not double the whole session-sized allocation"
        );

        // Ordinary sessions fill the physical capacity and force the slab to
        // acquire a new high-water allocation. The next listener must preserve
        // all of that session room and add its own headroom above it.
        while sessions.borrow().slab.capacity() == first_listener_capacity {
            sessions
                .borrow_mut()
                .slab
                .insert(Rc::new(RefCell::new(ListenSession {
                    protocol: Protocol::TCP,
                })));
        }
        let expanded_session_capacity = sessions.borrow().slab.capacity();
        let second_listener = sessions
            .borrow_mut()
            .insert_listener_slot(Protocol::TCPListen);
        let second_listener_capacity = sessions.borrow().slab.capacity();
        assert!(
            second_listener_capacity > expanded_session_capacity,
            "listener headroom must preserve the slab capacity acquired under session load"
        );

        sessions.borrow_mut().remove_listener_slot(first_listener);
        sessions.borrow_mut().remove_listener_slot(second_listener);
        sessions
            .borrow_mut()
            .insert_listener_slot(Protocol::TCPListen);
        assert_eq!(
            sessions.borrow().slab.capacity(),
            second_listener_capacity,
            "add/remove churn must reuse the listener headroom already allocated"
        );
    }

    /// A listener is not refused because the worker is busy: with its session
    /// slots at the accept gate, a worker still takes a listener, and the
    /// listener leaves the gate where it was.
    ///
    /// To SEE THIS RED: put the former refusal back at the top of
    /// `Worker::notify_add_tcp_listener`
    /// (`if self.sessions.borrow().at_capacity() { return worker_response_error(req_id, "session list is full, cannot add a listener"); }`).
    /// The test then fails with "a worker at its accept gate must still take a
    /// listener".
    #[test]
    fn a_worker_at_its_accept_gate_still_takes_a_listener() {
        let mut server = bare_server();
        let threshold = server.sessions.borrow().accept_slab_threshold();
        // Stand-in sessions, inserted directly, fill the session slots up to
        // the gate.
        while server.sessions.borrow().session_slots() < threshold {
            server
                .sessions
                .borrow_mut()
                .slab
                .insert(Rc::new(RefCell::new(ListenSession {
                    protocol: Protocol::TCP,
                })));
        }
        assert!(
            server.sessions.borrow().at_capacity(),
            "premise: the session slots must sit at the accept gate"
        );
        let listener_slots = server.sessions.borrow().listener_slots();

        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let response = server.notify_add_tcp_listener(
            "test-add-tcp",
            ListenerBuilder::new_tcp(address)
                .to_tcp(None)
                .expect("could not build a TcpListenerConfig for the test"),
        );

        assert_eq!(
            response.status,
            ResponseStatus::Ok as i32,
            "a worker at its accept gate must still take a listener: {response:?}"
        );
        let sessions = server.sessions.borrow();
        assert_eq!(sessions.listener_slots(), listener_slots + 1);
        assert_eq!(
            sessions.session_slots(),
            threshold,
            "the listener must leave the session slots, and so the gate, where they were"
        );
    }
}

/// The main process keeps sending configuration orders to a worker that is
/// draining. The soft stop closes the listening sockets of that worker and
/// keeps its listeners, so an order about one is applied and answered like on
/// any other worker, and no order gives the worker a socket again.
#[cfg(test)]
mod draining_listener_tests {
    use std::io::{ErrorKind, Read};

    use sozu_command::{
        config::ListenerBuilder,
        proto::command::{
            ActivateListener, AddCertificate, CertificateAndKey, CloseSessions, DeactivateListener,
            HealthCheckConfig, ListenerType, PathRule, RemoveCertificate, RemoveListener,
            ReplaceCertificate, ReplaceHttpFrontend, RequestHttpFrontend, RequestTcpFrontend,
            RequestUdpFrontend, RulePosition, SetHealthCheck, SetMetricDetail, SocketAddress,
            SoftStop,
        },
    };

    use super::{listener_lifecycle_tests::bare_server, soft_stop_drain_tests::insert_pipe, *};
    use crate::{L7ListenerHandler, protocol::http::parser::Method, testing::provide_port};

    const PROTOCOLS: [ListenerType; 4] = [
        ListenerType::Http,
        ListenerType::Https,
        ListenerType::Tcp,
        ListenerType::Udp,
    ];

    /// Give `order` to the worker as the main process does, and return its answer.
    #[track_caller]
    fn ask(server: &mut Server, order: RequestType) -> WorkerResponse {
        server.notify(WorkerRequest {
            id: "test-order".to_owned(),
            content: order.into(),
        });
        let mut answers: Vec<WorkerResponse> = QUEUE.with(|queue| {
            queue
                .borrow_mut()
                .drain(..)
                .filter(|answer| answer.id == "test-order")
                .collect()
        });
        assert_eq!(answers.len(), 1, "one answer per order: {answers:?}");
        answers.remove(0)
    }

    #[track_caller]
    fn accepted(server: &mut Server, order: RequestType) {
        let answer = ask(server, order.to_owned());
        assert_eq!(
            answer.status,
            ResponseStatus::Ok as i32,
            "{order:?} must be answered ok: {answer:?}"
        );
    }

    fn add_listener_order(proxy: ListenerType, address: SocketAddress) -> RequestType {
        match proxy {
            ListenerType::Http => RequestType::AddHttpListener(
                ListenerBuilder::new_http(address).to_http(None).unwrap(),
            ),
            ListenerType::Https => RequestType::AddHttpsListener(
                ListenerBuilder::new_https(address).to_tls(None).unwrap(),
            ),
            ListenerType::Tcp => {
                RequestType::AddTcpListener(ListenerBuilder::new_tcp(address).to_tcp(None).unwrap())
            }
            ListenerType::Udp => {
                RequestType::AddUdpListener(ListenerBuilder::new_udp(address).to_udp(None).unwrap())
            }
        }
    }

    fn patch_order(proxy: ListenerType, address: SocketAddress) -> RequestType {
        match proxy {
            ListenerType::Http => RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                address,
                drain_timeout_seconds: Some(42),
                ..Default::default()
            }),
            ListenerType::Https => RequestType::UpdateHttpsListener(UpdateHttpsListenerConfig {
                address,
                drain_timeout_seconds: Some(42),
                ..Default::default()
            }),
            ListenerType::Tcp => RequestType::UpdateTcpListener(UpdateTcpListenerConfig {
                address,
                drain_timeout_seconds: Some(42),
                ..Default::default()
            }),
            ListenerType::Udp => RequestType::UpdateUdpListener(UpdateUdpListenerConfig {
                address,
                front_timeout: Some(42),
                ..Default::default()
            }),
        }
    }

    fn activate_order(proxy: ListenerType, address: SocketAddress) -> RequestType {
        RequestType::ActivateListener(ActivateListener {
            interface: None,
            address,
            proxy: proxy as i32,
            from_scm: false,
        })
    }

    fn deactivate_order(proxy: ListenerType, address: SocketAddress) -> RequestType {
        RequestType::DeactivateListener(DeactivateListener {
            interface: None,
            address,
            proxy: proxy as i32,
            to_scm: false,
        })
    }

    fn remove_order(proxy: ListenerType, address: SocketAddress) -> RequestType {
        RequestType::RemoveListener(RemoveListener {
            interface: None,
            address,
            proxy: proxy as i32,
        })
    }

    fn listener_token(
        server: &Server,
        proxy: ListenerType,
        address: SocketAddress,
    ) -> Option<Token> {
        server.listener_token(proxy, &address.into())
    }

    /// Whether anything of this worker is still bound to `address`. A socket
    /// that sets no `SO_REUSEPORT` cannot bind a UDP address that is taken, and
    /// the port reservation of the tests never listens on the TCP one.
    fn is_bound(proxy: ListenerType, address: SocketAddress) -> bool {
        let address: SocketAddr = address.into();
        match proxy {
            ListenerType::Udp => std::net::UdpSocket::bind(address).is_err(),
            _ => std::net::TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok(),
        }
    }

    fn order_soft_stop(server: &mut Server) {
        server.shutting_down = Some("test-soft-stop".to_owned());
        server.soft_stop_at = Some(Instant::now());
        let entries = server.sessions.borrow().slab.len();
        server.last_sessions_len = entries;
        server.notify_proxys(WorkerRequest {
            id: "test-soft-stop".to_owned(),
            content: RequestType::SoftStop(SoftStop {}).into(),
        });
    }

    /// A worker that served `proxy` at the returned address, and drains one
    /// session after its soft stop.
    fn draining_worker(proxy: ListenerType) -> (Server, SocketAddress, Token) {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        accepted(&mut server, add_listener_order(proxy, address));
        accepted(&mut server, activate_order(proxy, address));
        assert!(is_bound(proxy, address), "premise: the listener is active");
        let (session, _) = insert_pipe(
            &server,
            DrainedSession::Tcp,
            Some(Duration::from_secs(3600)),
        );
        order_soft_stop(&mut server);
        assert!(
            !server.shut_down_sessions(),
            "premise: a session holds the soft stop open"
        );
        assert!(!is_bound(proxy, address), "the soft stop closes the socket");
        (server, address, session)
    }

    /// The last session of `server` ends: the worker must answer its soft stop.
    #[track_caller]
    fn assert_the_drain_ends(server: &mut Server, session: Token) {
        assert!(!server.shut_down_sessions(), "a session is still open");
        server.shut_down_sessions_by_frontend_tokens(HashSet::from([session]));
        assert!(
            server.shut_down_sessions(),
            "the drain must end with the last session: slab.len() = {}, base_sessions_count = {}",
            server.sessions.borrow().slab.len(),
            server.base_sessions_count
        );
    }

    fn http_front(address: SocketAddress, cluster_id: &str) -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: Some(cluster_id.to_owned()),
            address,
            hostname: "drain.example".to_owned(),
            path: PathRule::prefix("/".to_owned()),
            position: RulePosition::Tree as i32,
            ..Default::default()
        }
    }

    /// The cluster that `listener` gives a request of the frontend above.
    fn route<L: L7ListenerHandler>(listener: &Rc<RefCell<L>>) -> Option<String> {
        listener
            .borrow()
            .frontend_from_request(
                "drain.example",
                "/",
                &Method::Get,
                &crate::router::NoHeaders,
            )
            .ok()?
            .cluster_id
            .map(|cluster_id| cluster_id.to_string())
    }

    /// The frontends change under the listener that the open sessions hold, so
    /// a request that is not routed yet follows them.
    ///
    /// To SEE THIS RED: clear `listeners` in `HttpProxy::soft_stop`. The patch
    /// is then answered "found no listener at".
    #[test]
    fn a_draining_worker_applies_the_orders_about_its_http_listener() {
        let (mut server, address, session) = draining_worker(ListenerType::Http);
        accepted(&mut server, patch_order(ListenerType::Http, address));
        accepted(
            &mut server,
            RequestType::AddHttpFrontend(http_front(address, "first")),
        );
        let token = listener_token(&server, ListenerType::Http, address).unwrap();
        let listener = server.http.borrow().get_listener(&token).unwrap();
        assert_eq!(
            listener.borrow().drain_timeout(),
            Some(Duration::from_secs(42))
        );
        assert_eq!(route(&listener).as_deref(), Some("first"));

        accepted(
            &mut server,
            RequestType::ReplaceHttpFrontend(ReplaceHttpFrontend {
                frontend: http_front(address, "second"),
                current_cluster_id: Some("first".to_owned()),
            }),
        );
        assert_eq!(route(&listener).as_deref(), Some("second"));

        accepted(
            &mut server,
            RequestType::RemoveHttpFrontend(http_front(address, "second")),
        );
        assert_eq!(route(&listener), None);
        assert_the_drain_ends(&mut server, session);
    }

    /// As for HTTP, and the certificates, which name a listener too.
    ///
    /// To SEE THIS RED: clear `listeners` in `HttpsProxy::soft_stop`.
    #[test]
    fn a_draining_worker_applies_the_orders_about_its_https_listener() {
        let (mut server, address, session) = draining_worker(ListenerType::Https);
        accepted(&mut server, patch_order(ListenerType::Https, address));
        accepted(
            &mut server,
            RequestType::AddHttpsFrontend(http_front(address, "first")),
        );
        let token = listener_token(&server, ListenerType::Https, address).unwrap();
        let listener = server.https.borrow().get_listener(&token).unwrap();
        assert_eq!(
            listener.borrow().drain_timeout(),
            Some(Duration::from_secs(42))
        );
        assert_eq!(route(&listener).as_deref(), Some("first"));

        accepted(
            &mut server,
            RequestType::ReplaceHttpsFrontend(ReplaceHttpFrontend {
                frontend: http_front(address, "second"),
                current_cluster_id: Some("first".to_owned()),
            }),
        );
        assert_eq!(route(&listener).as_deref(), Some("second"));

        accepted(
            &mut server,
            RequestType::RemoveHttpsFrontend(http_front(address, "second")),
        );
        assert_eq!(route(&listener), None);
        accepted(
            &mut server,
            RequestType::AddCertificate(AddCertificate {
                address,
                certificate: CertificateAndKey {
                    certificate: include_str!("../assets/local-certificate.pem").to_owned(),
                    key: include_str!("../assets/local-key.pem").to_owned(),
                    ..Default::default()
                },
                expired_at: None,
            }),
        );
        assert_the_drain_ends(&mut server, session);
    }

    /// To SEE THIS RED: clear `listeners` in the `SoftStop` arm of
    /// `TcpProxy::notify`.
    #[test]
    fn a_draining_worker_applies_the_orders_about_its_tcp_listener() {
        let (mut server, address, session) = draining_worker(ListenerType::Tcp);
        let front = RequestTcpFrontend {
            cluster_id: "first".to_owned(),
            address,
            ..Default::default()
        };
        accepted(&mut server, patch_order(ListenerType::Tcp, address));
        accepted(&mut server, RequestType::AddTcpFrontend(front.to_owned()));
        assert_eq!(
            server
                .tcp
                .borrow()
                .listener_cluster(&address.into())
                .as_deref(),
            Some("first")
        );

        accepted(&mut server, RequestType::RemoveTcpFrontend(front));
        assert_eq!(server.tcp.borrow().listener_cluster(&address.into()), None);
        assert_the_drain_ends(&mut server, session);
    }

    /// The flows of a UDP listener are closed by the soft stop and its flow
    /// manager admits no other, whatever an order changes in its settings.
    ///
    /// To SEE THIS RED: in the `SoftStop` arm of `UdpProxy::notify`, take the
    /// listeners out of the map, as the `HardStop` arm does.
    #[test]
    fn a_draining_worker_applies_the_orders_about_its_udp_listener() {
        let (mut server, address, session) = draining_worker(ListenerType::Udp);
        let front = RequestUdpFrontend {
            cluster_id: "first".to_owned(),
            address,
            ..Default::default()
        };
        accepted(&mut server, patch_order(ListenerType::Udp, address));
        accepted(&mut server, RequestType::AddUdpFrontend(front.to_owned()));
        assert_eq!(
            server
                .udp
                .borrow()
                .listener_cluster(&address.into())
                .as_deref(),
            Some("first")
        );
        let token = listener_token(&server, ListenerType::Udp, address).unwrap();
        let manager = server.udp.borrow().manager(token).unwrap();
        assert!(
            manager.borrow().is_draining(),
            "an order must not let a new flow in"
        );

        accepted(&mut server, RequestType::RemoveUdpFrontend(front));
        assert_eq!(server.udp.borrow().listener_cluster(&address.into()), None);
        assert_the_drain_ends(&mut server, session);
    }

    /// `RemoveListener` finds the listener, so it releases its slot and counts
    /// it out once. A second one finds nothing and leaves both alone, even when
    /// the slab has given the slot to someone else since.
    ///
    /// To SEE THIS RED: clear the listeners in any of the four soft stops.
    #[test]
    fn a_listener_removed_during_the_drain_gives_its_slot_back_once() {
        for proxy in PROTOCOLS {
            let (mut server, address, session) = draining_worker(proxy);
            let slab_len = server.sessions.borrow().slab.len();
            let base_sessions_count = server.base_sessions_count;
            let token = listener_token(&server, proxy, address)
                .unwrap_or_else(|| panic!("a draining worker keeps its {proxy:?} listener"));

            accepted(&mut server, remove_order(proxy, address));
            assert!(!server.sessions.borrow().slab.contains(token.0));
            assert_eq!(server.sessions.borrow().slab.len(), slab_len - 1);
            assert_eq!(server.base_sessions_count, base_sessions_count - 1);

            // The slab gives the slot to the next session, here a backend connection.
            let (reused, _) = insert_pipe(
                &server,
                DrainedSession::Tcp,
                Some(Duration::from_secs(3600)),
            );
            assert_eq!(reused, token, "premise: the slab gives the freed key first");
            ask(&mut server, remove_order(proxy, address));
            assert!(server.sessions.borrow().slab.contains(reused.0));
            assert_eq!(server.base_sessions_count, base_sessions_count - 1);

            server.shut_down_sessions_by_frontend_tokens(HashSet::from([reused]));
            assert_the_drain_ends(&mut server, session);
        }
    }

    /// Whatever is ordered about its listeners, a draining worker takes no
    /// client: the kernel would give it a share of those of the workers that
    /// replace it.
    ///
    /// To SEE THIS RED: remove the `shutting_down` guard of
    /// `Worker::notify_activate_listener`.
    #[test]
    fn no_order_gives_a_draining_worker_a_listening_socket() {
        for proxy in PROTOCOLS {
            let (mut server, address, session) = draining_worker(proxy);
            for order in [
                patch_order(proxy, address),
                activate_order(proxy, address),
                deactivate_order(proxy, address),
                activate_order(proxy, address),
                remove_order(proxy, address),
                add_listener_order(proxy, address),
                activate_order(proxy, address),
            ] {
                let is_refused = matches!(
                    order,
                    RequestType::ActivateListener(_) | RequestType::DeactivateListener(_)
                );
                let answer = ask(&mut server, order.to_owned());
                assert_eq!(
                    answer.status == ResponseStatus::Failure as i32,
                    is_refused,
                    "{order:?}: {answer:?}"
                );
                assert!(!is_bound(proxy, address), "{order:?} opened a socket");
                assert_eq!(
                    server.active_listener_fds(),
                    Listeners::default(),
                    "{order:?} left a socket to hand over"
                );
            }
            assert_the_drain_ends(&mut server, session);
        }
    }

    /// Every kind of order that a client has the main process send to all the workers.
    /// They succeed on a worker that has an active listener for `proxy` at `address`.
    fn orders_about(proxy: ListenerType, address: SocketAddress) -> Vec<RequestType> {
        let cluster = || Cluster {
            cluster_id: "first".to_owned(),
            ..Default::default()
        };
        let backend = AddBackend {
            cluster_id: "first".to_owned(),
            backend_id: "first-0".to_owned(),
            address: SocketAddress::new_v4(127, 0, 0, 1, 1),
            ..Default::default()
        };
        let http = http_front(address, "first");
        let replacement = ReplaceHttpFrontend {
            frontend: http.to_owned(),
            current_cluster_id: Some("first".to_owned()),
        };
        let tcp = RequestTcpFrontend {
            cluster_id: "first".to_owned(),
            address,
            ..Default::default()
        };
        let udp = RequestUdpFrontend {
            cluster_id: "first".to_owned(),
            address,
            ..Default::default()
        };
        let certificate = CertificateAndKey {
            certificate: include_str!("../assets/local-certificate.pem").to_owned(),
            key: include_str!("../assets/local-key.pem").to_owned(),
            ..Default::default()
        };
        let fingerprint =
            sozu_command::certificate::calculate_fingerprint(certificate.certificate.as_bytes())
                .map(hex::encode)
                .unwrap();
        let mut orders = vec![
            RequestType::AddCluster(cluster()),
            RequestType::SetHealthCheck(SetHealthCheck {
                cluster_id: "first".to_owned(),
                config: HealthCheckConfig {
                    uri: "/".to_owned(),
                    interval: 10,
                    timeout: 5,
                    healthy_threshold: 3,
                    unhealthy_threshold: 3,
                    ..Default::default()
                },
            }),
            RequestType::RemoveHealthCheck("first".to_owned()),
            RequestType::AddBackend(backend.to_owned()),
            RequestType::RemoveBackend(RemoveBackend {
                cluster_id: backend.cluster_id.to_owned(),
                backend_id: backend.backend_id.to_owned(),
                address: backend.address,
            }),
            RequestType::SetMaxConnectionsPerIp(10),
            RequestType::SetMaxConnectionsPerSubnet(10),
            RequestType::SetMaxConnectionAttempts(3),
            RequestType::ConfigureMetrics(MetricsConfiguration::Enabled as i32),
            RequestType::SetMetricDetail(SetMetricDetail {
                client_id: "top".to_owned(),
                detail: Some(MetricDetail::DetailBackend as i32),
                ..Default::default()
            }),
            RequestType::Logging("info".to_owned()),
            patch_order(proxy, address),
        ];
        orders.extend(match proxy {
            ListenerType::Http => vec![
                RequestType::AddHttpFrontend(http.to_owned()),
                RequestType::ReplaceHttpFrontend(replacement),
                RequestType::RemoveHttpFrontend(http.to_owned()),
                RequestType::AddHttpFrontend(http),
            ],
            ListenerType::Https => vec![
                RequestType::AddHttpsFrontend(http.to_owned()),
                RequestType::ReplaceHttpsFrontend(replacement),
                RequestType::RemoveHttpsFrontend(http.to_owned()),
                RequestType::AddHttpsFrontend(http),
                RequestType::AddCertificate(AddCertificate {
                    address,
                    certificate: certificate.to_owned(),
                    expired_at: None,
                }),
                RequestType::ReplaceCertificate(ReplaceCertificate {
                    address,
                    new_certificate: certificate,
                    old_fingerprint: fingerprint.to_owned(),
                    new_expired_at: None,
                }),
                RequestType::RemoveCertificate(RemoveCertificate {
                    address,
                    fingerprint,
                }),
            ],
            ListenerType::Tcp => vec![
                RequestType::AddTcpFrontend(tcp.to_owned()),
                RequestType::RemoveTcpFrontend(tcp.to_owned()),
                RequestType::AddTcpFrontend(tcp),
            ],
            ListenerType::Udp => vec![
                RequestType::AddUdpFrontend(udp.to_owned()),
                RequestType::RemoveUdpFrontend(udp.to_owned()),
                RequestType::AddUdpFrontend(udp),
            ],
        });
        // The cluster takes its last frontend with it.
        orders.extend([
            RequestType::RemoveCluster("first".to_owned()),
            deactivate_order(proxy, address),
            activate_order(proxy, address),
            remove_order(proxy, address),
            add_listener_order(proxy, address),
            RequestType::CloseSessions(CloseSessions {
                cluster_id: "first".to_owned(),
                ..Default::default()
            }),
        ]);
        orders
    }

    /// The main process tells a client that its order failed as soon as one worker refuses
    /// it, and asks the one that leaves too. That one refuses what is about its listening
    /// sockets, which the main process does not ask it (`Server::scatter_on`,
    /// `crates/bin/src/command/server.rs`), and nothing else.
    ///
    /// To SEE THIS RED: clear the listeners in any of the four soft stops.
    #[test]
    fn a_draining_worker_only_refuses_what_is_about_its_sockets() {
        for proxy in PROTOCOLS {
            let (mut draining, address, _) = draining_worker(proxy);
            let mut serving = bare_server();
            accepted(&mut serving, add_listener_order(proxy, address));
            accepted(&mut serving, activate_order(proxy, address));
            for order in orders_about(proxy, address) {
                accepted(&mut serving, order.to_owned());
                let is_about_socket = matches!(
                    order,
                    RequestType::ActivateListener(_) | RequestType::DeactivateListener(_)
                );
                let answer = ask(&mut draining, order.to_owned());
                assert_eq!(
                    answer.status == ResponseStatus::Failure as i32,
                    is_about_socket,
                    "{order:?}: {answer:?}"
                );
            }
            // `CloseSessions`, the last order, ended the session that held the drain open.
            assert!(draining.shut_down_sessions(), "the drain must end");
        }
    }

    /// A worker with a listener for `proxy`, whose `drain_timeout_seconds` is set, and a
    /// client that it accepted without giving it a session yet.
    fn worker_with_a_queued_client(
        proxy: ListenerType,
        expect_proxy: bool,
    ) -> (Server, std::net::TcpStream) {
        let mut server = bare_server();
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let mut listener = add_listener_order(proxy, address);
        match &mut listener {
            RequestType::AddHttpListener(its) => its.expect_proxy = expect_proxy,
            RequestType::AddHttpsListener(its) => its.expect_proxy = expect_proxy,
            _ => assert!(!expect_proxy, "a TCP listener is told so by its cluster"),
        }
        accepted(&mut server, listener);
        accepted(&mut server, activate_order(proxy, address));
        accepted(&mut server, patch_order(proxy, address));
        let protocol = match proxy {
            ListenerType::Http => Protocol::HTTPListen,
            ListenerType::Https => Protocol::HTTPSListen,
            _ => {
                let frontend = RequestTcpFrontend {
                    cluster_id: "first".to_owned(),
                    address,
                    ..Default::default()
                };
                accepted(&mut server, RequestType::AddTcpFrontend(frontend));
                Protocol::TCPListen
            }
        };
        let token = listener_token(&server, proxy, address).unwrap();
        let client = std::net::TcpStream::connect(SocketAddr::from(address)).unwrap();
        server.accept(ListenToken(token.0), protocol);
        assert_eq!(server.admission.accept_queue.len(), 1, "premise");
        (server, client)
    }

    /// Whether the worker closed the connection of `client`.
    fn is_closed(client: &mut std::net::TcpStream) -> bool {
        let patience = Some(Duration::from_secs(5));
        client.set_read_timeout(patience).unwrap();
        let read = client.read(&mut [0]);
        let waits = |error: &std::io::Error| {
            matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
        };
        !read.as_ref().is_err_and(waits)
    }

    /// A TCP connection accepted before the soft stop, and still without a session
    /// when it comes, is closed. With its listener kept, it could get a session, which
    /// `drain_timeout_seconds` would then hold open.
    ///
    /// To SEE THIS RED: remove the `shutting_down` arm of
    /// `Worker::create_sessions`.
    #[test]
    fn a_tcp_connection_queued_before_the_soft_stop_gets_no_session() {
        let (mut server, mut client) = worker_with_a_queued_client(ListenerType::Tcp, false);
        let slab_len = server.sessions.borrow().slab.len();

        order_soft_stop(&mut server);
        server.create_sessions();

        assert!(server.admission.accept_queue.is_empty());
        assert_eq!(
            server.sessions.borrow().slab.len(),
            slab_len,
            "a stopping worker must give no session to a TCP client"
        );
        assert!(is_closed(&mut client), "the connection must be closed");
        assert!(server.shut_down_sessions());
    }

    /// An HTTP or HTTPS client may have sent its request with its connection, and no wait
    /// has told it yet. It gets its session, and the worker waits for a moment.
    ///
    /// To SEE THIS RED: in `Worker::create_sessions`, let the `shutting_down` arm take every
    /// connection. Or in `Worker::shut_down_sessions`, leave while the accept queue has one.
    /// Or in the `awaits_first_request` of `HttpSession` (`crates/proto/src/http.rs`) or of
    /// `HttpsSession` (`crates/proto/src/https.rs`), answer `false` for one of the states
    /// that a session begins in.
    #[test]
    fn a_client_queued_before_the_soft_stop_gets_its_session() {
        use ListenerType::{Http, Https};
        for (proxy, expect_proxy) in [(Http, false), (Http, true), (Https, false), (Https, true)] {
            let case = format!("{proxy:?}, expect_proxy={expect_proxy}");
            let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
            let (mut server, mut client) = worker_with_a_queued_client(proxy, expect_proxy);
            let slab_len = server.sessions.borrow().slab.len();

            order_soft_stop(&mut server);
            assert!(!server.shut_down_sessions(), "{case}: a client waits");
            server.create_sessions();

            assert!(server.admission.accept_queue.is_empty());
            assert_eq!(server.sessions.borrow().slab.len(), slab_len + 1);
            assert!(!server.shut_down_sessions(), "{case}: it may speak");
            clock.advance(FIRST_BYTES_GRACE);
            server.heard = turn::Heard::as_of(clock::now());
            assert!(server.shut_down_sessions(), "{case}: it said nothing");
            assert!(is_closed(&mut client));
        }
    }
}

#[cfg(test)]
mod send_queue_tests {
    use std::{sync::mpsc, thread, time::Duration};

    use sozu_command::channel::ChannelError;

    use super::listener_lifecycle_tests::{bare_server, bare_server_with_command_channel};
    use super::*;

    /// Wall-clock budget `send_queue` gets to return. A correct `send_queue`
    /// returns in microseconds (it writes into a buffer and, at most, one
    /// socket); the budget is only there so that a wedged one fails the test
    /// instead of hanging it.
    const SEND_QUEUE_DEADLINE: Duration = Duration::from_secs(5);

    /// A worker response whose encoding exceeds the worker channel's
    /// `max_buffer_size` can never be written: `Channel::write_delimited_message`
    /// refuses it with `MessageTooLarge` before it buffers a single byte, and
    /// the refusal is permanent (an empty back buffer is already as large as it
    /// may grow). `send_queue` must not keep such a response at the head of the
    /// queue and retry it forever: the worker has one thread, and a
    /// `send_queue` that never returns never goes back to `epoll_wait`.
    ///
    /// `Server` is not `Send` and `QUEUE` is thread-local, so the server is
    /// built, fed and driven on one spawned thread; the test thread only waits
    /// for the answer, with a deadline. On the unfixed code that thread spins
    /// for the remaining lifetime of the test process; it is left behind on
    /// purpose, there is no way to interrupt it.
    ///
    /// To SEE THIS RED: in `Worker::send_queue`, replace
    /// `self.refuse_oversized_response(&resp, message_len, max, &mut queue);`
    /// in the `MessageTooLarge` arm with `queue.push_front(resp);`, as it was
    /// before the fix. The loop then retries the response for good and the
    /// test panics with "send_queue did not return within 5s".
    #[test]
    fn a_response_larger_than_the_channel_ceiling_does_not_wedge_send_queue() {
        let (setup_tx, setup_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        thread::Builder::new()
            .name("send-queue-oversized-response".to_owned())
            .spawn(move || {
                let mut server = bare_server();
                // `send_queue` only runs while the channel is writable, which
                // is the steady state of a worker whose socket is not full.
                server.channel.readiness.insert(Ready::WRITABLE);

                // 50 kB against the 10 kB ceiling `bare_server` gives its
                // channel. Prove the premise instead of assuming it: this very
                // write is refused for its size, and refused for good.
                let oversized = WorkerResponse::error("test-oversized", "x".repeat(50_000));
                match server.channel.write_message(&oversized) {
                    Err(ChannelError::MessageTooLarge { .. }) => {}
                    other => panic!("the premise of the test is broken: {other:?}"),
                }
                push_queue(oversized);
                setup_tx
                    .send(())
                    .expect("the test thread must still be waiting for the setup");

                server.send_queue();

                let still_queued = QUEUE.with(|queue| queue.borrow().len());
                let _ = done_tx.send(still_queued);
            })
            .expect("could not spawn the send_queue thread");

        // A closed channel here means the thread panicked while preparing the
        // test: a harness failure, not the defect under test.
        setup_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the send_queue thread must finish its setup");

        let still_queued = done_rx
            .recv_timeout(SEND_QUEUE_DEADLINE)
            .unwrap_or_else(|error| {
                panic!(
                    "send_queue did not return within {SEND_QUEUE_DEADLINE:?} on a response larger \
                 than the channel's max_buffer_size ({error}): the worker's only thread is stuck \
                 re-queueing a message the channel will never accept"
                )
            });
        assert_eq!(
            still_queued, 0,
            "a response the channel can never carry must be dropped or replaced, not kept at \
             the head of the queue"
        );
    }

    /// A worker response whose encoding is far over any channel ceiling.
    fn oversized_response(id: &str) -> WorkerResponse {
        WorkerResponse::error(id, "x".repeat(50_000))
    }

    /// Queues `responses` on a worker whose channel has the given sizes, runs
    /// `send_queue`, and returns how many responses are still queued and the
    /// `answers_expected` responses the main process's end of the channel reads.
    ///
    /// `Server` is not `Send` and `QUEUE` is thread-local, so everything runs on
    /// one spawned thread, and the test thread waits with a deadline: a
    /// `send_queue` that wedges fails the test instead of hanging it.
    fn run_send_queue(
        buffer_size: u64,
        max_buffer_size: u64,
        responses: Vec<WorkerResponse>,
        answers_expected: usize,
    ) -> (usize, Vec<WorkerResponse>) {
        let (setup_tx, setup_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        thread::Builder::new()
            .name("send-queue-answers".to_owned())
            .spawn(move || {
                let (mut server, mut command_channel) =
                    bare_server_with_command_channel(buffer_size, max_buffer_size);
                server.channel.readiness.insert(Ready::WRITABLE);
                for response in responses {
                    push_queue(response);
                }
                setup_tx
                    .send(())
                    .expect("the test thread must still be waiting for the setup");

                server.send_queue();

                let still_queued = QUEUE.with(|queue| queue.borrow().len());
                let answers = (0..answers_expected)
                    .map(|_| {
                        command_channel
                            .read_message_blocking_timeout(Some(Duration::from_secs(2)))
                            .expect("the main process's end of the channel must read the answer")
                    })
                    .collect();
                let _ = done_tx.send((still_queued, answers));
            })
            .expect("could not spawn the send_queue thread");

        // Building the server is not what is under test, and a loaded machine
        // may take a while: it gets its own, generous, budget. A closed channel
        // here means the thread panicked while preparing the test.
        setup_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the send_queue thread must finish its setup");

        done_rx
            .recv_timeout(SEND_QUEUE_DEADLINE)
            .unwrap_or_else(|error| {
                panic!(
                    "send_queue did not finish within {SEND_QUEUE_DEADLINE:?}, or its thread \
                     died ({error})"
                )
            })
    }

    /// The main process waits for an answer to every request it scattered, and
    /// only a response carrying that request's id satisfies the wait. Dropping
    /// a response the channel can never carry would strand the task that asked
    /// for it, so the worker answers the same id with a short failure, and the
    /// responses queued behind it still go out, in order.
    #[test]
    fn an_oversized_response_is_answered_with_a_failure_for_the_same_request() {
        let (still_queued, answers) = run_send_queue(
            1000,
            10000,
            vec![
                oversized_response("test-oversized"),
                WorkerResponse::ok("test-behind-oversized"),
            ],
            2,
        );

        assert_eq!(still_queued, 0, "both responses must have left the queue");
        assert_eq!(answers[0].id, "test-oversized");
        assert_eq!(
            answers[0].status,
            ResponseStatus::Failure as i32,
            "the stand-in for a response that cannot be sent is a failure: {:?}",
            answers[0]
        );
        assert!(
            answers[0].message.contains("max_command_buffer_size"),
            "the failure must name the setting that caused it: {:?}",
            answers[0]
        );
        assert_eq!(answers[1].id, "test-behind-oversized");
        assert_eq!(answers[1].status, ResponseStatus::Ok as i32);
    }

    /// Only a terminal answer is owed to the main process. An oversized
    /// progress report (or an event, which answers no request at all) is
    /// dropped with the log and nothing in its place: a `Failure` for its id
    /// would finish a request that is still waiting for its real answer.
    #[test]
    fn an_oversized_progress_response_is_dropped_without_a_stand_in() {
        let mut progress = WorkerResponse::processing("test-progress");
        progress.message = "x".repeat(50_000);

        let (still_queued, answers) = run_send_queue(
            1000,
            10000,
            vec![progress, WorkerResponse::ok("test-behind-progress")],
            1,
        );

        assert_eq!(still_queued, 0, "neither response may stay queued");
        assert_eq!(
            answers[0].id, "test-behind-progress",
            "the first thing the main process reads must be the response behind the dropped \
             progress report, not a failure for its id: {:?}",
            answers[0]
        );
        assert_eq!(answers[0].status, ResponseStatus::Ok as i32);
    }

    /// The stand-in failure is itself a frame. With a ceiling too small even
    /// for that, it is dropped and never queued again: replacing it in turn
    /// would restart the very loop this guards against. The response queued
    /// behind them still goes out.
    #[test]
    fn a_ceiling_too_small_for_the_failure_drops_it_instead_of_looping() {
        let (still_queued, answers) = run_send_queue(
            64,
            64,
            vec![
                oversized_response("test-oversized"),
                WorkerResponse::ok("test-behind"),
            ],
            1,
        );

        assert_eq!(
            still_queued, 0,
            "neither the response nor its stand-in may stay queued"
        );
        assert_eq!(
            answers[0].id, "test-behind",
            "the only response that fits is the one queued behind: {:?}",
            answers[0]
        );
    }
}

#[cfg(test)]
mod command_channel_read_tests {
    use std::io::Write;

    use mio::Events;
    use sozu_command::{
        channel::delimiter_size,
        proto::command::{HardStop, QueryCapabilities, SoftStop, Status},
    };

    use super::listener_lifecycle_tests::bare_server_with_command_channel;
    use super::*;

    /// A length that no frame can have: it is shorter than the length prefix.
    fn short_prefix() -> Vec<u8> {
        5usize.to_le_bytes().into()
    }

    /// A frame of a valid length, whose payload is not a message.
    fn undecodable_frame() -> Vec<u8> {
        let payload = [0xFF; 4];
        let mut frame: Vec<u8> = (delimiter_size() + payload.len()).to_le_bytes().into();
        frame.extend_from_slice(&payload);
        frame
    }

    /// The frame that the main process writes for a `SoftStop`.
    fn soft_stop(id: &str) -> Vec<u8> {
        order(id, RequestType::SoftStop(SoftStop {}))
    }

    fn order(id: &str, request: RequestType) -> Vec<u8> {
        let (mut main, _worker) =
            Channel::<WorkerRequest, WorkerResponse>::generate_nonblocking(1000, 10000)
                .expect("could not generate a test channel");
        main.write_message(&WorkerRequest {
            id: id.to_owned(),
            content: request.into(),
        })
        .expect("the buffer has room");
        main.back_buf.data().to_owned()
    }

    /// Gives each of `writes` to a worker in one write, with one readable event
    /// behind it as the edge-triggered poller reports it, and returns the
    /// `SoftStop` that the worker has treated after each.
    fn stops_read_after(writes: &[Vec<u8>]) -> Vec<Option<String>> {
        let (mut server, mut main) = bare_server_with_command_channel(1000, 10000);
        assert!(!server.channel.is_blocking(), "as in `Server::run`");
        writes
            .iter()
            .map(|bytes| {
                main.sock.write_all(bytes).expect("the socket has room");
                server.channel.handle_events(Ready::READABLE);
                assert!(!server.read_channel_messages_and_notify());
                server.shutting_down.to_owned()
            })
            .collect()
    }

    /// The loop leaves when a stop is over, and when the main process can not reach the
    /// worker any more: no event would ever come for it. It goes on in every other case,
    /// also when the channel only has room for an answer.
    ///
    /// To SEE THIS RED: in `Worker::turn`, answer `AfterTurn::Wait` in one of these
    /// cases.
    #[test]
    fn a_turn_ends_the_loop_with_a_stop_or_with_the_channel() {
        let hard_stop = || order("hard", RequestType::HardStop(HardStop {}));
        let status = || order("status", RequestType::Status(Status {}));
        let cases = [
            ("nothing", vec![], Ready::EMPTY, AfterTurn::Wait),
            ("room to write", vec![], Ready::WRITABLE, AfterTurn::Wait),
            ("an order", status(), Ready::READABLE, AfterTurn::Wait),
            ("a hard stop", hard_stop(), Ready::READABLE, AfterTurn::Stop),
            (
                "a soft stop",
                soft_stop("soft"),
                Ready::READABLE,
                AfterTurn::Stop,
            ),
            ("the other end closed", vec![], Ready::HUP, AfterTurn::Stop),
            ("a reset", vec![], Ready::ERROR, AfterTurn::Stop),
        ];
        for (case, bytes, ready, after) in cases {
            let (mut server, mut main) = bare_server_with_command_channel(1000, 10000);
            server.start();
            assert_eq!(server.turn([]), AfterTurn::Wait, "{case}: before it");
            main.sock.write_all(&bytes).expect("the socket has room");
            assert_eq!(server.turn([(Token(0), ready)]), after, "{case}");
        }
    }

    /// A worker says what it knows, and says it before it answers the order behind. The
    /// main process takes the answer to that order for the last word of a worker
    /// (`crates/bin/src/command/capabilities.rs`).
    ///
    /// To SEE THIS RED: in `Worker::notify`, remove the arm of `QueryCapabilities`. The
    /// worker only answers the second order.
    #[test]
    fn a_worker_says_what_it_knows_before_it_answers_the_next_order() {
        let (mut server, mut main) = bare_server_with_command_channel(1000, 10000);
        server.start();
        for orders in [
            order(
                "question",
                RequestType::QueryCapabilities(QueryCapabilities {}),
            ),
            order("behind", RequestType::Status(Status {})),
        ] {
            main.sock.write_all(&orders).expect("the socket has room");
        }
        let ready = Ready::READABLE | Ready::WRITABLE;
        assert_eq!(server.turn([(Token(0), ready)]), AfterTurn::Wait);

        let limit = Some(Duration::from_secs(5));
        let mut answer = || {
            main.read_message_blocking_timeout(limit)
                .expect("an answer")
        };
        let first = answer();
        assert_eq!(
            (&*first.id, first.status()),
            ("question", ResponseStatus::Ok)
        );
        let content = first.content.and_then(|content| content.content_type);
        let Some(ContentType::Capabilities(capabilities)) = content else {
            panic!("the answer holds no capabilities");
        };
        assert_eq!(capabilities, Capabilities::of_this_build());
        assert_eq!(answer().id, "behind");
    }

    /// An event that a turn makes leaves with that turn. A worker without traffic only
    /// starts the next one when its wait runs out, one second later.
    ///
    /// To SEE THIS RED: in `Worker::turn`, drop the last call of `Worker::send_queue`.
    #[test]
    fn an_event_leaves_with_the_turn_that_makes_it() {
        let (mut server, mut main) = bare_server_with_command_channel(1000, 10000);
        server.start();
        server.channel.handle_events(Ready::WRITABLE);
        assert_eq!(server.turn([]), AfterTurn::Wait);
        // `Worker::turn` reads what the sockets report behind its first `send_queue`.
        let while_served = std::iter::from_fn(|| {
            push_event(Event {
                kind: EventKind::HealthCheckUnhealthy as i32,
                ..Default::default()
            });
            None
        });
        assert_eq!(server.turn(while_served), AfterTurn::Wait);
        assert!(QUEUE.with(|queue| queue.borrow().is_empty()));
        let limit = Some(Duration::from_secs(5));
        let event = main.read_message_blocking_timeout(limit);
        assert_eq!(event.expect("the event").id, "EVENT");
    }

    /// The network of a worker watches neither its channel nor its statsd socket: who
    /// runs it does, under the tokens that `Worker::turn` knows.
    ///
    /// To SEE THIS RED: in `Server::watch`, leave out one of the two registrations.
    #[test]
    fn a_server_waits_for_its_channel_and_for_its_statsd_socket() {
        // The metrics belong to the thread.
        let waits = std::thread::spawn(|| {
            let collector = std::net::UdpSocket::bind("127.0.0.1:0").expect("a free port");
            let collector = collector.local_addr().expect("a bound socket");
            let detail = MetricDetailLevel::Cluster;
            crate::metrics::setup(&collector, "test", false, None, detail).expect("a collector");

            let (mut server, _main) = bare_server_with_command_channel(1000, 10000);
            let mut events = Events::with_capacity(8);
            let patience = Some(Duration::from_secs(5));
            server.poll.poll(&mut events, patience).expect("a wait");
            let events = events.iter().filter(|event| event.is_writable());
            let mut tokens: Vec<usize> = events.map(|event| event.token().0).collect();
            tokens.sort_unstable();
            tokens
        });
        assert_eq!(waits.join().expect("no panic"), [0, 2]);
    }

    /// To SEE THIS RED: in `Worker::read_channel_messages_and_notify`, remove
    /// the branch that goes on after a refused frame. The order then stays in
    /// the front buffer, and no event comes for it.
    #[test]
    fn an_order_behind_a_short_length_prefix_is_read_in_the_same_turn() {
        let bytes = [short_prefix(), soft_stop("stop")].concat();
        assert_eq!(stops_read_after(&[bytes]), [Some("stop".to_owned())]);
    }

    /// Same as above, for the other frame that `Channel::read_message` refuses
    /// and consumes.
    #[test]
    fn an_order_behind_an_undecodable_frame_is_read_in_the_same_turn() {
        let bytes = [undecodable_frame(), soft_stop("stop")].concat();
        assert_eq!(stops_read_after(&[bytes]), [Some("stop".to_owned())]);
    }

    #[test]
    fn an_order_behind_several_refused_frames_is_read_in_the_same_turn() {
        let bytes = [
            short_prefix(),
            undecodable_frame(),
            short_prefix(),
            short_prefix(),
            soft_stop("stop"),
        ]
        .concat();
        assert_eq!(stops_read_after(&[bytes]), [Some("stop".to_owned())]);
    }

    /// The worker goes on after a refused frame, but it does not wait for the
    /// rest of an incomplete one: that rest brings an event of its own.
    #[test]
    fn an_incomplete_order_behind_a_refused_frame_waits_for_its_rest() {
        let order = soft_stop("stop");
        let (start, rest) = order.split_at(order.len() / 2);
        let first = [short_prefix(), start.to_owned()].concat();
        assert_eq!(
            stops_read_after(&[first, rest.to_owned()]),
            [None, Some("stop".to_owned())]
        );
    }

    /// Gives `bytes` to a worker in one write, and returns whether they end its
    /// event loop and the `SoftStop` that it has treated.
    fn end_after(bytes: &[u8]) -> (bool, Option<String>) {
        let (mut server, mut main) = bare_server_with_command_channel(1000, 10000);
        main.sock.write_all(bytes).expect("the socket has room");
        server.channel.handle_events(Ready::READABLE);
        let ends = server.read_channel_messages_and_notify();
        (ends, server.shutting_down.to_owned())
    }

    /// A length over the ceiling is refused without being consumed, because the
    /// bytes behind it may be its payload: nothing there is taken for an order,
    /// and no later order can be read. The worker leaves, so that the main
    /// process replaces it.
    ///
    /// To SEE THIS RED: in `Worker::read_channel_messages_and_notify`, remove
    /// the arm of `ChannelError::MessageTooLarge`.
    #[test]
    fn a_length_over_the_ceiling_ends_the_worker() {
        let too_long: Vec<u8> = 10_001usize.to_le_bytes().into();
        let bytes = [too_long.to_owned(), soft_stop("behind")].concat();
        assert_eq!(end_after(&bytes), (true, None));
        let bytes = [soft_stop("ahead"), too_long].concat();
        assert_eq!(end_after(&bytes), (true, Some("ahead".to_owned())));
    }

    /// Nothing sends the queue once the worker has left its event loop.
    ///
    /// To SEE THIS RED: in the arm of `ChannelError::MessageTooLarge` of
    /// `Worker::read_channel_messages_and_notify`, remove the call to
    /// `Worker::send_queue`.
    #[test]
    fn the_orders_ahead_of_a_length_over_the_ceiling_are_answered() {
        let (mut server, mut main) = bare_server_with_command_channel(1000, 10000);
        let too_long: Vec<u8> = 10_001usize.to_le_bytes().into();
        let status = |id| order(id, RequestType::Status(Status {}));
        let bytes = [
            status("first"),
            status("second"),
            too_long,
            status("behind"),
        ]
        .concat();
        main.sock.write_all(&bytes).expect("the socket has room");
        server
            .channel
            .handle_events(Ready::READABLE | Ready::WRITABLE);
        assert!(server.read_channel_messages_and_notify());
        drop(server);
        let answers = std::iter::from_fn(|| {
            let limit = Some(Duration::from_secs(5));
            main.read_message_blocking_timeout(limit).ok()
        });
        let answers: Vec<_> = answers.map(|answer| (answer.id, answer.status)).collect();
        let ok = ResponseStatus::Ok as i32;
        assert_eq!(
            answers,
            [("first".to_owned(), ok), ("second".to_owned(), ok)]
        );
    }

    /// The longest frame that the channel takes is waited for as any other.
    #[test]
    fn a_length_at_the_ceiling_does_not_end_the_worker() {
        let longest: Vec<u8> = 10_000usize.to_le_bytes().into();
        assert_eq!(end_after(&longest), (false, None));
    }
}

#[cfg(test)]
mod add_cluster_validation_tests {
    use sozu_command::proto::command::{LoadBalancingParams, ShardMode};

    use super::listener_lifecycle_tests::bare_server;
    use super::*;
    use crate::{backends::ShardOutcome, load_balancing::affinity_key_from_ip};

    const CLUSTER: &str = "sharded";
    const ADD_CLUSTER_ID: &str = "test-add-invalid-shard";

    /// The worker mirrors `validate_shuffle_sharding` on `AddCluster`
    /// (#524): an `AddCluster` that reaches the worker without the master's
    /// check, as a TOML reload or a `LoadState` can, with `shard_percent`
    /// outside `1..=100` is answered with an error and leaves the cluster
    /// unsharded.
    ///
    /// TO SEE THIS RED: delete the `validate_shuffle_sharding` check from the
    /// `AddCluster` arm of `Worker::notify_proxys`; the worker then answers
    /// `Ok` and arms a shard of two over the four backends.
    #[test]
    fn an_add_cluster_with_an_invalid_shard_percent_is_refused_and_unsharded() {
        let mut server = bare_server();
        // The cluster exists unsharded before the refused update: a backend
        // belongs to its cluster, and one of a cluster the worker does not
        // hold is refused (`ConfigState::add_backend`).
        server.notify_proxys(WorkerRequest {
            id: "test-add-unsharded-cluster".to_owned(),
            content: RequestType::AddCluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                load_balancing: LoadBalancingAlgorithms::RoundRobin as i32,
                ..Default::default()
            })
            .into(),
        });
        server.notify_proxys(WorkerRequest {
            id: ADD_CLUSTER_ID.to_owned(),
            content: RequestType::AddCluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                load_balancing: LoadBalancingAlgorithms::RoundRobin as i32,
                // The only invalid knob: `shard_min_backends` and
                // `shard_mode` are valid on their own.
                shard_percent: Some(0),
                shard_min_backends: Some(2),
                shard_mode: Some(ShardMode::Strict as i32),
                ..Default::default()
            })
            .into(),
        });
        let response = QUEUE
            .with(|queue| {
                queue
                    .borrow()
                    .iter()
                    .find(|response| response.id == ADD_CLUSTER_ID)
                    .cloned()
            })
            .expect("the worker must answer the AddCluster");
        assert_eq!(
            response.status,
            ResponseStatus::Failure as i32,
            "an invalid shard_percent must be refused: {response:?}"
        );
        assert_eq!(response.message, "shard_percent must lie in 1..=100");

        for index in 0..4u16 {
            server.notify_proxys(WorkerRequest {
                id: format!("test-add-backend-{index}"),
                content: RequestType::AddBackend(AddBackend {
                    cluster_id: CLUSTER.to_owned(),
                    backend_id: format!("{CLUSTER}-{index}"),
                    address: SocketAddr::from(([127, 0, 0, 1], 23_000 + index)).into(),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    sticky_id: None,
                    backup: None,
                    unix_path: None,
                    max_connections: None,
                })
                .into(),
            });
        }
        let key = affinity_key_from_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let mut backends = server.backends.borrow_mut();
        let list = backends
            .backends
            .get_mut(CLUSTER)
            .expect("the backends must have created the cluster's list");
        assert_eq!(
            list.select_with_key(Some(key), Instant::now()).1,
            ShardOutcome::Unsharded,
            "a refused AddCluster must not arm a shard"
        );
    }

    /// The worker's answer to the order with id `id`.
    fn response_to(id: &str) -> WorkerResponse {
        QUEUE
            .with(|queue| {
                queue
                    .borrow()
                    .iter()
                    .find(|response| response.id == id)
                    .cloned()
            })
            .expect("the worker must answer the order")
    }

    /// #1985: the worker mirrors `validate_passive_detection` on
    /// `AddCluster`, refusing `mark_down` without the health check that alone
    /// lifts a mark, and applies an accepted detection to the backends the
    /// cluster already has.
    ///
    /// TO SEE THIS RED: delete the `validate_passive_detection` check from
    /// the `AddCluster` arm of `Worker::notify_proxys` (the worker answers
    /// `Ok`), or the `set_passive_detection_for_cluster` call from
    /// `Worker::add_cluster` (the backend keeps the default detection).
    #[test]
    fn an_add_cluster_applies_or_refuses_its_passive_detection() {
        use crate::backends::PassiveDetection;
        use sozu_command::proto::command::{ObserveMode, OnError};

        const PASSIVE: &str = "passive";
        let mut server = bare_server();
        server.notify_proxys(WorkerRequest {
            id: "test-add-passive-plain".to_owned(),
            content: RequestType::AddCluster(Cluster {
                cluster_id: PASSIVE.to_owned(),
                ..Default::default()
            })
            .into(),
        });
        server.notify_proxys(WorkerRequest {
            id: "test-add-passive-backend".to_owned(),
            content: RequestType::AddBackend(AddBackend {
                cluster_id: PASSIVE.to_owned(),
                backend_id: format!("{PASSIVE}-0"),
                address: SocketAddr::from(([127, 0, 0, 1], 23_100)).into(),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                sticky_id: None,
                backup: None,
                unix_path: None,
                max_connections: None,
            })
            .into(),
        });
        let detection = |server: &Server| {
            server.backends.borrow().backends[PASSIVE].backends[0]
                .borrow()
                .passive_detection()
        };
        assert_eq!(detection(&server), PassiveDetection::default());

        server.notify_proxys(WorkerRequest {
            id: "test-add-passive-refused".to_owned(),
            content: RequestType::AddCluster(Cluster {
                cluster_id: PASSIVE.to_owned(),
                on_error: Some(OnError::MarkDown as i32),
                ..Default::default()
            })
            .into(),
        });
        let response = response_to("test-add-passive-refused");
        assert_eq!(
            response.status,
            ResponseStatus::Failure as i32,
            "{response:?}"
        );
        assert_eq!(
            response.message,
            sozu_command::config::MARK_DOWN_REQUIRES_HEALTH_CHECK
        );
        assert_eq!(
            detection(&server),
            PassiveDetection::default(),
            "a refused AddCluster changes nothing"
        );

        server.notify_proxys(WorkerRequest {
            id: "test-add-passive-applied".to_owned(),
            content: RequestType::AddCluster(Cluster {
                cluster_id: PASSIVE.to_owned(),
                error_limit: Some(3),
                observe: Some(ObserveMode::Layer7 as i32),
                ..Default::default()
            })
            .into(),
        });
        assert_eq!(
            detection(&server),
            PassiveDetection {
                error_limit: 3,
                on_error: OnError::Backoff,
                observe: ObserveMode::Layer7,
            },
            "an accepted AddCluster reaches the backend the cluster already has"
        );
    }
}

/// A health check `port` targets a backend IP and a `unix_path` backend has
/// none: the worker refuses the pair in either order before its state, its
/// `BackendMap` or its `HealthChecker` change.
#[cfg(test)]
mod health_check_port_unix_tests {
    use sozu_command::{
        config::HEALTH_CHECK_PORT_UNIX_REFUSED,
        proto::command::{HealthCheckConfig, HealthCheckMode, SetHealthCheck, SocketAddress},
    };

    use super::listener_lifecycle_tests::bare_server;
    use super::*;

    const CLUSTER: &str = "port-unix-cluster";

    fn probe(port: Option<u32>) -> HealthCheckConfig {
        HealthCheckConfig {
            interval: 10,
            timeout: 5,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            mode: HealthCheckMode::Tcp as i32,
            port,
            ..Default::default()
        }
    }

    fn cluster(health_check: Option<HealthCheckConfig>) -> RequestType {
        RequestType::AddCluster(Cluster {
            cluster_id: CLUSTER.to_owned(),
            health_check,
            ..Default::default()
        })
    }

    fn unix_backend() -> RequestType {
        RequestType::AddUnixBackend(AddBackend {
            cluster_id: CLUSTER.to_owned(),
            backend_id: format!("{CLUSTER}-0"),
            address: SocketAddress::new_v4(127, 0, 0, 1, 1),
            unix_path: Some("/run/app.sock".to_owned()),
            ..Default::default()
        })
    }

    fn send(server: &mut Server, request: RequestType) -> Vec<WorkerResponse> {
        server.notify_proxys(WorkerRequest {
            id: "test-request".to_owned(),
            content: request.into(),
        });
        QUEUE.with(|queue| {
            queue
                .borrow_mut()
                .drain(..)
                .filter(|response| response.id != "EVENT")
                .collect()
        })
    }

    /// What the refusal must leave alone: the persisted state, the
    /// `BackendMap` (backend incarnations by allocation, probe configs) and
    /// the probes in flight.
    fn snapshot(server: &Server) -> (String, Vec<*const RefCell<Backend>>, Vec<String>, usize) {
        let backends = server.backends.borrow();
        (
            format!(
                "{:?}{:?}",
                server.config_state.clusters, server.config_state.backends
            ),
            backends
                .backends
                .get(CLUSTER)
                .map(|list| list.backends.iter().map(Rc::as_ptr).collect())
                .unwrap_or_default(),
            backends
                .health_check_configs
                .values()
                .map(|config| format!("{config:?}"))
                .collect(),
            server.health_checker.in_flight_len(),
        )
    }

    fn assert_refused(server: &mut Server, request: RequestType) {
        let before = snapshot(server);
        let responses = send(server, request);
        assert_eq!(responses.len(), 1, "one answer expected: {responses:?}");
        assert_eq!(responses[0].status, ResponseStatus::Failure as i32);
        assert!(
            responses[0]
                .message
                .contains(HEALTH_CHECK_PORT_UNIX_REFUSED),
            "the answer names the refusal: {responses:?}"
        );
        assert_eq!(before, snapshot(server), "a refusal changes nothing");
    }

    #[test]
    fn a_probe_port_already_set_refuses_a_unix_backend() {
        let mut server = bare_server();
        send(&mut server, cluster(Some(probe(Some(8081)))));
        assert_refused(&mut server, unix_backend());
        assert!(snapshot(&server).1.is_empty(), "no backend was added");
    }

    #[test]
    fn a_unix_backend_already_there_refuses_a_probe_port() {
        let mut server = bare_server();
        send(&mut server, cluster(Some(probe(None))));
        send(&mut server, unix_backend());
        assert_eq!(snapshot(&server).1.len(), 1, "test setup: the unix backend");

        assert_refused(
            &mut server,
            RequestType::SetHealthCheck(SetHealthCheck {
                cluster_id: CLUSTER.to_owned(),
                config: probe(Some(8081)),
            }),
        );
        assert_refused(&mut server, cluster(Some(probe(Some(8081)))));
        assert_eq!(
            server.backends.borrow().health_check_configs[CLUSTER].port,
            None,
            "the previous probe config stays"
        );
    }
}

/// A probe has no timer: the worker must turn at its deadline by itself. If it slept
/// until its next look, up to a second later, it would take an answer that came
/// after the deadline for one that waited while the worker was held up.
#[cfg(test)]
mod health_probe_deadline_tests {
    use sozu_command::proto::command::{
        HealthCheckConfig, HealthCheckMode, UdpClusterConfig, UdpHealthConfig,
    };

    use super::listener_lifecycle_tests::bare_server;
    use super::*;

    /// To SEE THIS RED: leave `HealthChecker::next_deadline` or
    /// `UdpProxy::next_health_deadline` out of `Worker::before_wait`, or the probes of
    /// either out of `Worker::sockets`.
    #[test]
    fn a_worker_wakes_at_the_deadline_of_its_probes() {
        let seconds = 40;
        let check = HealthCheckConfig {
            interval: 100,
            timeout: seconds,
            healthy_threshold: 3,
            unhealthy_threshold: 3,
            mode: HealthCheckMode::Tcp as i32,
            ..Default::default()
        };
        let udp = UdpClusterConfig {
            health: Some(UdpHealthConfig {
                probe_interval_seconds: Some(100),
                probe_timeout_seconds: Some(seconds),
                ..Default::default()
            }),
            ..Default::default()
        };
        for (health_check, udp) in [(Some(check), None), (None, Some(udp))] {
            let case = format!("{health_check:?}, {udp:?}");
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut server = bare_server();
            // Nothing else wakes this worker.
            server.poll_timeout = None;
            server.start();
            let cluster_id = "probed".to_owned();
            let cluster = Cluster {
                cluster_id: cluster_id.to_owned(),
                health_check,
                udp,
                ..Default::default()
            };
            let backend = AddBackend {
                backend_id: "b".to_owned(),
                address: listener.local_addr().unwrap().into(),
                cluster_id,
                ..Default::default()
            };
            for order in [
                RequestType::AddCluster(cluster),
                RequestType::AddBackend(backend),
            ] {
                server.notify_proxys(WorkerRequest {
                    id: "order".to_owned(),
                    content: order.into(),
                });
            }
            let before = Instant::now();
            let without_probe = server.sockets();
            assert_eq!(server.turn([]), AfterTurn::Wait);
            assert_eq!(server.sockets(), without_probe + 1, "{case}");
            let wait = server.before_wait().expect("a probe is in flight");
            let timeout = Duration::from_secs(seconds.into());
            assert!(
                wait <= timeout && wait >= timeout.saturating_sub(before.elapsed()),
                "{case}: it waits {wait:?}"
            );
        }
    }
}

/// A worker that was held up reads what its peers sent before it judges their
/// deadlines.
#[cfg(test)]
mod held_up_worker_tests {
    use std::time::SystemTime;

    use super::listener_lifecycle_tests::bare_server;
    use super::*;
    use crate::{clock::GivenClock, timer::TimeoutContainer, turn::EVENTS_PER_TURN};

    const TIMEOUT: Duration = Duration::from_secs(3);
    const HOLD_UP: Duration = Duration::from_secs(5);
    const TURN: Duration = Duration::from_millis(100);

    /// Each run of it takes `costs`. A client that has a deadline moves it when it is
    /// read.
    struct Client {
        token: Token,
        costs: Duration,
        deadline: Option<TimeoutContainer>,
        clock: Rc<GivenClock>,
        said: Rc<RefCell<Vec<&'static str>>>,
    }

    impl ProxySession for Client {
        fn protocol(&self) -> Protocol {
            Protocol::HTTP
        }
        fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
            self.clock.advance(self.costs);
            if let Some(deadline) = &mut self.deadline {
                deadline.reset();
                self.said.borrow_mut().push("read");
            }
            false
        }
        fn shutting_down(&mut self) -> SessionIsToBeClosed {
            true
        }
        fn update_readiness(&mut self, _token: Token, _events: Ready) {}
        fn close(&mut self) {}
        fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
            self.said.borrow_mut().push("timeout");
            if let Some(deadline) = &mut self.deadline {
                deadline.triggered();
            }
            false
        }
        fn last_event(&self) -> Instant {
            clock::now()
        }
        fn print_session(&self) {}
        fn frontend_token(&self) -> Token {
            self.token
        }
    }

    struct Scene {
        server: Server,
        clock: Rc<GivenClock>,
        /// What the client with a deadline lived.
        said: Rc<RefCell<Vec<&'static str>>>,
        client: Token,
    }

    impl Scene {
        /// A worker with one client that has [`TIMEOUT`] to say something.
        fn new() -> Self {
            let start = Instant::now();
            let clock = Rc::new(GivenClock::new(start, SystemTime::now()));
            TIMER.set(crate::timer::Builder::default().build_at(start));
            let mut server = bare_server();
            server.sessions.borrow_mut().max_connections = 4 * EVENTS_PER_TURN;
            server.start();
            let mut scene = Scene {
                server,
                clock,
                said: Rc::default(),
                client: Token(0),
            };
            scene.client = scene.insert(Duration::ZERO, true);
            scene.turn([]);
            scene
        }

        fn insert(&mut self, costs: Duration, has_deadline: bool) -> Token {
            let mut sessions = self.server.sessions.borrow_mut();
            let entry = sessions.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(Client {
                token,
                costs,
                deadline: has_deadline.then(|| TimeoutContainer::new(TIMEOUT, token)),
                clock: self.clock.clone(),
                said: self.said.clone(),
            })));
            sessions.incr();
            token
        }

        fn insert_many(&mut self, clients: usize) -> Vec<Token> {
            let insert = |_| self.insert(Duration::ZERO, false);
            (0..clients).map(insert).collect()
        }

        fn turn(&mut self, readable: impl IntoIterator<Item = Token>) {
            let events = readable.into_iter().map(|token| (token, Ready::READABLE));
            let events = events.collect::<Vec<_>>();
            assert_eq!(self.server.turn(events), AfterTurn::Wait);
        }

        /// The client was held up, and its bytes are in the events of the next wait.
        fn assert_reads_first(mut self, case: &str) {
            assert_eq!(*self.said.borrow(), [""; 0], "{case}: judged unread");
            assert_eq!(
                self.server.before_wait(),
                Some(Duration::ZERO),
                "{case}: a deadline that elapsed is not slept on"
            );
            self.turn([self.client]);
            self.server.before_wait();
            self.turn([]);
            assert_eq!(*self.said.borrow(), ["read"], "{case}");
        }
    }

    /// To SEE THIS RED: judge deadlines as of `clock::now()` in `Worker::turn`, or only
    /// those behind the first, leave the count of the events out of it, or filter out of
    /// `turn::wait` a deadline that elapsed.
    #[test]
    fn a_client_that_spoke_in_time_is_read_before_its_deadline_is_judged() {
        let case = "another session took all the turn";
        let mut scene = Scene::new();
        let slow = scene.insert(HOLD_UP, false);
        scene.server.before_wait();
        scene.turn([slow]);
        scene.assert_reads_first(case);

        let case = "no CPU when the wait ends";
        let mut scene = Scene::new();
        scene.server.before_wait();
        scene.clock.advance(HOLD_UP);
        scene.turn([]);
        scene.assert_reads_first(case);

        let case = "the worker judges another client meanwhile";
        let mut scene = Scene::new();
        let silent = scene.insert(Duration::ZERO, false);
        TIMER.with_borrow_mut(|timer| {
            timer.set_timeout_from(clock::now(), TIMEOUT / 3, silent);
        });
        scene.server.before_wait();
        scene.turn([]);
        scene.clock.advance(TIMEOUT / 2);
        scene.server.before_wait();
        scene.clock.advance(HOLD_UP);
        scene.turn([]);
        let said = scene.said.take();
        assert_eq!(said, ["timeout"], "{case}: only the silent one is");
        scene.assert_reads_first(case);

        let case = "more sockets are ready than one wait reports";
        let mut scene = Scene::new();
        let others = scene.insert_many(3 * EVENTS_PER_TURN);
        scene.clock.advance(HOLD_UP);
        for others in others.chunks(EVENTS_PER_TURN) {
            scene.server.before_wait();
            scene.turn(others.iter().copied());
            // It takes the worker a while to come to the client.
            scene.clock.advance(TURN);
        }
        scene.assert_reads_first(case);
    }

    /// The protection against a silent client holds: it is judged by the first turn that
    /// can tell. When the others keep more sockets ready than one wait reports, the worker
    /// goes round all of them once before that, or has two turns if these are long.
    ///
    /// To SEE THIS RED: leave the count of the sockets out of `Heard::serve`, or give it no
    /// time for the turn.
    #[test]
    fn a_silent_client_is_judged_however_busy_the_others_are() {
        let mut scene = Scene::new();
        scene.clock.advance(TIMEOUT);
        scene.server.before_wait();
        scene.turn([]);
        assert_eq!(*scene.said.borrow(), ["timeout"]);
        drop(scene);

        // The deadline elapses in one turn, and is judged that many after it.
        for (turn, turns_after) in [(TURN, 4), (6 * TURN, 2)] {
            let mut scene = Scene::new();
            let others = scene.insert_many(3 * EVENTS_PER_TURN);
            let slow = scene.insert(turn, false);
            let start = clock::now();
            let mut ready = others.iter().copied().cycle();
            while scene.said.borrow().is_empty() {
                assert!(clock::now() - start < 2 * TIMEOUT, "it is never judged");
                scene.server.before_wait();
                let others = ready.by_ref().take(EVENTS_PER_TURN - 1);
                scene.turn(std::iter::once(slow).chain(others));
            }
            let late = clock::now() - start - TIMEOUT;
            assert!(late > TURN, "the others never left the worker behind");
            assert!(late <= (turns_after + 1) * turn, "{late:?} late");
            assert_eq!(*scene.said.borrow(), ["timeout"]);
        }
    }
}

/// Clearing a cluster's health check resets the backends a probe marked DOWN
/// (#1811): no probe will ever mark them UP again.
#[cfg(test)]
mod remove_health_check_tests {
    use sozu_command::proto::command::{HealthCheckConfig, LoadBalancingParams};

    use super::listener_lifecycle_tests::bare_server;
    use super::*;

    const CLUSTER: &str = "health-checked";

    fn health_check() -> HealthCheckConfig {
        HealthCheckConfig {
            uri: "/livez".to_owned(),
            interval: 1,
            timeout: 1,
            healthy_threshold: 1,
            unhealthy_threshold: 1,
            ..Default::default()
        }
    }

    fn add_cluster(server: &mut Server, health_check: Option<HealthCheckConfig>) {
        server.notify_proxys(WorkerRequest {
            id: "test-add-cluster".to_owned(),
            content: RequestType::AddCluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                health_check,
                ..Default::default()
            })
            .into(),
        });
    }

    /// A server whose cluster carries a health check and one backend a probe
    /// marked DOWN.
    fn server_with_down_backend() -> Server {
        let mut server = bare_server();
        add_cluster(&mut server, Some(health_check()));
        server.notify_proxys(WorkerRequest {
            id: "test-add-backend".to_owned(),
            content: RequestType::AddBackend(AddBackend {
                cluster_id: CLUSTER.to_owned(),
                backend_id: format!("{CLUSTER}-0"),
                address: SocketAddr::from(([127, 0, 0, 1], 23_100)).into(),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                sticky_id: None,
                backup: None,
                unix_path: None,
                max_connections: None,
            })
            .into(),
        });
        server.backends.borrow().backends[CLUSTER].backends[0]
            .borrow_mut()
            .health
            .record_failure(1);
        assert!(!backend_is_healthy(&server), "test setup: backend DOWN");
        server
    }

    fn backend_is_healthy(server: &Server) -> bool {
        server.backends.borrow().backends[CLUSTER].backends[0]
            .borrow()
            .health
            .is_healthy()
    }

    /// TO SEE THIS RED: make `HealthChecker::stop_checking` remove the
    /// cluster from `health_check_configs` directly instead of calling
    /// `set_health_check_config(cluster_id, None)`; the backend stays DOWN.
    #[test]
    fn remove_health_check_resets_a_backend_marked_down() {
        let mut server = server_with_down_backend();
        server.notify_proxys(WorkerRequest {
            id: "test-remove-health-check".to_owned(),
            content: RequestType::RemoveHealthCheck(CLUSTER.to_owned()).into(),
        });
        assert!(
            !server
                .backends
                .borrow()
                .health_check_configs
                .contains_key(CLUSTER),
            "RemoveHealthCheck must forget the cluster's configuration"
        );
        assert!(
            backend_is_healthy(&server),
            "RemoveHealthCheck must reset a backend a probe marked DOWN"
        );
    }

    /// An `AddCluster` upsert without a health check clears it the same way.
    ///
    /// TO SEE THIS RED: delete the `set_health_check_config` call from
    /// `Worker::add_cluster`; the backend stays DOWN. The in-flight probes the
    /// `AddCluster` arm drops are not covered: that needs a live probe socket.
    #[test]
    fn add_cluster_without_health_check_resets_a_backend_marked_down() {
        let mut server = server_with_down_backend();
        add_cluster(&mut server, None);
        assert!(
            !server
                .backends
                .borrow()
                .health_check_configs
                .contains_key(CLUSTER),
            "an AddCluster without a health check must forget the configuration"
        );
        assert!(
            backend_is_healthy(&server),
            "an AddCluster without a health check must reset a backend marked DOWN"
        );
    }

    /// An idempotent reload re-sends the same `AddCluster` (health check
    /// `port` included) and the same `AddBackend`: the DOWN backend and its
    /// failure counters must survive, only a `None` health check resets them.
    ///
    /// TO SEE THIS RED: make `Worker::add_cluster` pass `None` to
    /// `set_health_check_config`; the counters are cleared.
    #[test]
    fn an_idempotent_reload_keeps_a_backend_marked_down_and_its_counters() {
        let ported = HealthCheckConfig {
            port: Some(8081),
            ..health_check()
        };
        let mut server = bare_server();
        add_cluster(&mut server, Some(ported.clone()));
        let add_backend = || WorkerRequest {
            id: "test-add-backend".to_owned(),
            content: RequestType::AddBackend(AddBackend {
                cluster_id: CLUSTER.to_owned(),
                backend_id: format!("{CLUSTER}-0"),
                address: SocketAddr::from(([127, 0, 0, 1], 23_100)).into(),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                sticky_id: None,
                backup: None,
                unix_path: None,
                max_connections: None,
            })
            .into(),
        };
        server.notify_proxys(add_backend());
        {
            let backends = server.backends.borrow();
            let mut backend = backends.backends[CLUSTER].backends[0].borrow_mut();
            // thresholds above the failure count keep the status stable; two
            // failures leave a nonzero streak, the third marks it DOWN
            for _ in 0..3 {
                backend.health.record_failure(3);
            }
        }
        let before = server.backends.borrow().backends[CLUSTER].backends[0]
            .borrow()
            .health
            .clone();
        assert!(!before.is_healthy(), "test setup: backend DOWN");
        assert_eq!(before.consecutive_failures, 3, "test setup: counters");

        // the order a reload sends: the cluster first, then its backend
        add_cluster(&mut server, Some(ported.clone()));
        server.notify_proxys(add_backend());

        let after = server.backends.borrow().backends[CLUSTER].backends[0]
            .borrow()
            .health
            .clone();
        assert_eq!(after, before, "a reload must not reset the runtime health");
        assert_eq!(
            server.backends.borrow().health_check_configs[CLUSTER],
            ported,
            "the health check configuration stays"
        );
    }

    /// This UDP cluster carries no `health_check`: its health lives in
    /// `udp.health` and is owned by the UDP prober, which keeps probing across
    /// an `AddCluster` and writes the verdict into the same shared
    /// `Backend.health`. The reset an `AddCluster` without a `health_check`
    /// performs (`add_cluster_without_health_check_resets_a_backend_marked_down`)
    /// assumes nobody probes the cluster any more; for a UDP cluster with an
    /// active `udp.health` that assumption is false, and the reset would
    /// erase the prober's rise/fall hysteresis: the backend the prober marked
    /// DOWN turns healthy again, with zeroed counters, without a single
    /// successful probe.
    ///
    /// To SEE THIS RED: in `Worker::add_cluster`, pass `false` instead of
    /// `crate::udp::udp_health_settings(cluster).is_some()` to
    /// `set_udp_health_prober`, so that the reset of the upsert applies; the
    /// assertion fails with "re-sending an AddCluster must not reset a backend
    /// the UDP prober marked DOWN", the backend read back `Healthy`.
    #[test]
    fn add_cluster_of_a_udp_cluster_with_udp_health_keeps_a_backend_marked_down() {
        use sozu_command::proto::command::{UdpClusterConfig, UdpHealthConfig, UdpHealthMode};

        let udp_cluster = || WorkerRequest {
            id: "test-add-udp-cluster".to_owned(),
            content: RequestType::AddCluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                health_check: None,
                udp: Some(UdpClusterConfig {
                    health: Some(UdpHealthConfig {
                        mode: Some(UdpHealthMode::TcpProbe as i32),
                        fall: Some(3),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .into(),
        };

        let mut server = bare_server();
        server.notify_proxys(udp_cluster());
        server.notify_proxys(WorkerRequest {
            id: "test-add-backend".to_owned(),
            content: RequestType::AddBackend(AddBackend {
                cluster_id: CLUSTER.to_owned(),
                backend_id: format!("{CLUSTER}-0"),
                address: SocketAddr::from(([127, 0, 0, 1], 23_100)).into(),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                sticky_id: None,
                backup: None,
                unix_path: None,
                max_connections: None,
            })
            .into(),
        });
        {
            // what the UDP prober does after `fall` consecutive failed probes
            let backends = server.backends.borrow();
            let mut backend = backends.backends[CLUSTER].backends[0].borrow_mut();
            for _ in 0..3 {
                backend.health.record_failure(3);
            }
        }
        let before = server.backends.borrow().backends[CLUSTER].backends[0]
            .borrow()
            .health
            .clone();
        assert!(!before.is_healthy(), "test setup: backend DOWN");
        assert_eq!(before.consecutive_failures, 3, "test setup: counters");

        // the same AddCluster again, as a reload whose diff marks the cluster
        // Added or Changed sends it
        server.notify_proxys(udp_cluster());

        let after = server.backends.borrow().backends[CLUSTER].backends[0]
            .borrow()
            .health
            .clone();
        assert_eq!(
            after, before,
            "re-sending an AddCluster must not reset a backend the UDP prober marked DOWN"
        );
    }

    /// A UDP cluster with a `udp.health` block and the given `mode`, and a
    /// backend its prober (or an earlier HTTP/TCP probe) marked DOWN.
    fn udp_cluster_with_down_backend(mode: sozu_command::proto::command::UdpHealthMode) -> Server {
        use sozu_command::proto::command::{UdpClusterConfig, UdpHealthConfig};

        let mut server = bare_server();
        server.notify_proxys(WorkerRequest {
            id: "test-add-udp-cluster".to_owned(),
            content: RequestType::AddCluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                health_check: None,
                udp: Some(UdpClusterConfig {
                    health: Some(UdpHealthConfig {
                        mode: Some(mode as i32),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .into(),
        });
        server.notify_proxys(WorkerRequest {
            id: "test-add-backend".to_owned(),
            content: RequestType::AddBackend(AddBackend {
                cluster_id: CLUSTER.to_owned(),
                backend_id: format!("{CLUSTER}-0"),
                address: SocketAddr::from(([127, 0, 0, 1], 23_100)).into(),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                sticky_id: None,
                backup: None,
                unix_path: None,
                max_connections: None,
            })
            .into(),
        });
        server.backends.borrow().backends[CLUSTER].backends[0]
            .borrow_mut()
            .health
            .record_failure(1);
        assert!(!backend_is_healthy(&server), "test setup: backend DOWN");
        server
    }

    /// `RemoveHealthCheck` reaches the same reset as an `AddCluster` without a
    /// `health_check`, and a UDP cluster has none to remove: the prober that
    /// marked its backend DOWN keeps running, so the order must leave the
    /// backend to it, as the upsert does.
    ///
    /// To SEE THIS RED: make `BackendMap::reset_cluster_health` ignore
    /// `udp_probed_clusters`; the backend turns healthy.
    #[test]
    fn remove_health_check_of_a_udp_cluster_with_udp_health_keeps_a_backend_marked_down() {
        use sozu_command::proto::command::UdpHealthMode;

        let mut server = udp_cluster_with_down_backend(UdpHealthMode::TcpProbe);
        server.notify_proxys(WorkerRequest {
            id: "test-remove-health-check".to_owned(),
            content: RequestType::RemoveHealthCheck(CLUSTER.to_owned()).into(),
        });
        assert!(
            !backend_is_healthy(&server),
            "RemoveHealthCheck must not reset a backend the UDP prober marked DOWN"
        );
    }

    /// The guard follows the armed prober, not the presence of a `udp` block:
    /// `HEALTH_OFF` arms no UDP prober (`udp_health_settings` in
    /// `crates/proto/src/udp.rs`), nothing is left to mark the backend UP again, and
    /// the reset of an upsert without a
    /// `health_check` applies as it does for any other cluster.
    ///
    /// To SEE THIS RED: in `Worker::add_cluster`, pass
    /// `cluster.udp.as_ref().is_some_and(|udp| udp.health.is_some())` instead
    /// of `udp_health_settings(cluster).is_some()` to `set_udp_health_prober`;
    /// the backend stays DOWN.
    #[test]
    fn add_cluster_of_a_udp_cluster_with_health_off_resets_a_backend_marked_down() {
        use sozu_command::proto::command::{UdpClusterConfig, UdpHealthConfig, UdpHealthMode};

        let mut server = udp_cluster_with_down_backend(UdpHealthMode::TcpProbe);
        server.notify_proxys(WorkerRequest {
            id: "test-add-udp-cluster-health-off".to_owned(),
            content: RequestType::AddCluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                health_check: None,
                udp: Some(UdpClusterConfig {
                    health: Some(UdpHealthConfig {
                        mode: Some(UdpHealthMode::HealthOff as i32),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .into(),
        });
        assert!(
            backend_is_healthy(&server),
            "the prober is switched off: nothing would mark the backend UP again, the reset must apply"
        );
    }
}

/// `Cluster.fail_open` reaches the worker's backend list on every
/// `AddCluster`, falls back on the legacy `udp.health.fail_open` of a UDP
/// cluster, and survives the initial state a new worker replays
/// (sozu-proxy/sozu#1986).
#[cfg(test)]
mod fail_open_tests {
    use sozu_command::{
        proto::command::{
            AddBackend, HealthCheckConfig, LoadBalancingParams, UdpClusterConfig, UdpHealthConfig,
            UdpHealthMode,
        },
        state::ConfigState,
    };

    use super::listener_lifecycle_tests::bare_server;
    use super::*;
    use crate::protocol::udp::BackendSource;

    const CLUSTER: &str = "fail-closed";

    /// A cluster with `fail_open`, and a `udp` block whose health carries
    /// `legacy` when `udp` is set. Without a `udp` block it carries an HTTP
    /// health check, as a cluster that refuses on its verdict does: an
    /// upsert without one would reset the backends a probe marked down
    /// (#1811), and the selections below would succeed for that reason.
    fn cluster(fail_open: Option<bool>, udp: Option<Option<bool>>) -> Cluster {
        let health_check = udp.is_none().then(|| HealthCheckConfig {
            uri: "/livez".to_owned(),
            interval: 1,
            timeout: 1,
            healthy_threshold: 1,
            unhealthy_threshold: 1,
            ..Default::default()
        });
        Cluster {
            cluster_id: CLUSTER.to_owned(),
            fail_open,
            health_check,
            udp: udp.map(|legacy| UdpClusterConfig {
                health: Some(UdpHealthConfig {
                    mode: Some(UdpHealthMode::TcpProbe as i32),
                    fail_open: legacy,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn add_cluster_request(cluster: Cluster) -> WorkerRequest {
        WorkerRequest {
            id: "test-add-cluster".to_owned(),
            content: RequestType::AddCluster(cluster).into(),
        }
    }

    fn add_backend_request() -> WorkerRequest {
        WorkerRequest {
            id: "test-add-backend".to_owned(),
            content: RequestType::AddBackend(AddBackend {
                cluster_id: CLUSTER.to_owned(),
                backend_id: format!("{CLUSTER}-0"),
                address: SocketAddr::from(([127, 0, 0, 1], 23_200)).into(),
                load_balancing_parameters: Some(LoadBalancingParams::default()),
                sticky_id: None,
                backup: None,
                unix_path: None,
                max_connections: None,
            })
            .into(),
        }
    }

    /// Mark the cluster's backend down, as a probe does.
    fn mark_down(server: &Server) {
        server.backends.borrow().backends[CLUSTER].backends[0]
            .borrow_mut()
            .health
            .record_failure(1);
    }

    fn worker_fail_open(server: &Server) -> bool {
        server.backends.borrow().backends[CLUSTER].fail_open()
    }

    fn backend_is_down(server: &Server) -> bool {
        !server.backends.borrow().backends[CLUSTER].backends[0]
            .borrow()
            .health
            .is_healthy()
    }

    /// Whether a selection of the cluster finds a backend: the mux's
    /// reservation, released at once.
    fn selects(server: &Server) -> bool {
        let reserved = server
            .backends
            .borrow_mut()
            .reserve_backend(CLUSTER, None, Instant::now());
        reserved
            .map(|backend| {
                backend.borrow_mut().dec_connections();
            })
            .is_ok()
    }

    /// Every `AddCluster` sets the switch: `false` refuses with every backend
    /// down, and an upsert that drops the field restores fail-open.
    ///
    /// TO SEE THIS RED: delete the `set_fail_open_for_cluster` call from
    /// `Worker::add_cluster`; the first assertion fails.
    #[test]
    fn add_cluster_sets_fail_open_and_an_upsert_without_it_restores_the_default() {
        let mut server = bare_server();
        server.notify_proxys(add_cluster_request(cluster(Some(false), None)));
        server.notify_proxys(add_backend_request());
        mark_down(&server);
        assert!(!worker_fail_open(&server), "AddCluster sets false");
        assert!(!selects(&server), "fail-closed refuses");

        server.notify_proxys(add_cluster_request(cluster(None, None)));
        assert!(
            backend_is_down(&server),
            "the upsert keeps the probe's verdict"
        );
        assert!(worker_fail_open(&server), "unset is true");
        assert!(selects(&server), "fail-open routes again");

        server.notify_proxys(add_cluster_request(cluster(Some(false), None)));
        assert!(!selects(&server));
        server.notify_proxys(add_cluster_request(cluster(Some(true), None)));
        assert!(backend_is_down(&server));
        assert!(selects(&server), "explicit true routes");
    }

    /// A UDP cluster without the cluster key follows the legacy
    /// `udp.health.fail_open`, the cluster key wins over it, and an unset
    /// legacy value means `true`. The UDP datapath selects through
    /// `BackendSource for BackendMap`, which sees the same switch.
    #[test]
    fn a_udp_cluster_falls_back_on_the_legacy_udp_health_fail_open() {
        let cases = [
            (None, Some(false), false),
            (None, Some(true), true),
            (None, None, true),
            (Some(true), Some(false), true),
            (Some(false), Some(true), false),
            (Some(false), None, false),
        ];
        for (fail_open, legacy, expected) in cases {
            let mut server = bare_server();
            server.notify_proxys(add_cluster_request(cluster(fail_open, Some(legacy))));
            server.notify_proxys(add_backend_request());
            mark_down(&server);
            assert_eq!(
                worker_fail_open(&server),
                expected,
                "Cluster.fail_open {fail_open:?}, udp.health.fail_open {legacy:?}"
            );
            let flow = BackendSource::select(
                &mut *server.backends.borrow_mut(),
                CLUSTER,
                Some(7),
                Instant::now(),
            );
            assert_eq!(
                flow.is_some(),
                expected,
                "a new UDP flow is admitted only when the cluster fails open \
                 ({fail_open:?}, {legacy:?})"
            );
        }
    }

    /// A worker started later, or a replacement after a crash, is configured
    /// from the main process's `InitialState`: the field rides in its
    /// `AddCluster`.
    ///
    /// TO SEE THIS RED: drop the field in `Worker::add_cluster` (pass `true`
    /// to `set_fail_open_for_cluster`); the replayed worker fails open.
    #[test]
    fn a_new_worker_replays_fail_open_from_the_initial_state() {
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddCluster(cluster(Some(false), None)).into())
            .expect("the cluster is valid");
        state
            .dispatch(&add_backend_request().content)
            .expect("the backend is valid");
        let initial_state = state.produce_initial_state();

        let mut server = bare_server();
        server
            .replay_initial_state(initial_state)
            .expect("the new worker replays the state");
        assert!(
            !worker_fail_open(&server),
            "the replayed cluster keeps fail_open = false"
        );
        mark_down(&server);
        assert!(!selects(&server));
    }
}

/// The SCM hand-off a worker upgrade performs: the retiring worker's listening
/// sockets travel to the new worker over the SCM socket, and the new worker
/// must ADOPT them instead of binding fresh ones.
/// `RemoveCluster` removes the cluster's frontends and backends from the
/// worker's proxies, the way `ConfigState::remove_cluster`
/// (`crates/command/src/state.rs`) removes them from the state.
/// Per-backend connection caps reach the worker's `BackendMap` through
/// `AddCluster` and `AddBackend`, and survive a new worker's replay of the
/// initial state (sozu-proxy/sozu#1984).
#[cfg(test)]
mod max_connections_tests {
    use sozu_command::{proto::command::LoadBalancingParams, state::ConfigState};

    use super::listener_lifecycle_tests::bare_server;
    use super::*;

    const CLUSTER: &str = "capped";

    fn cluster(max_connections_per_backend: Option<u32>) -> Request {
        RequestType::AddCluster(Cluster {
            cluster_id: CLUSTER.to_owned(),
            max_connections_per_backend,
            ..Default::default()
        })
        .into()
    }

    fn backend(index: u16, max_connections: Option<u32>) -> Request {
        RequestType::AddBackend(AddBackend {
            cluster_id: CLUSTER.to_owned(),
            backend_id: format!("{CLUSTER}-{index}"),
            address: SocketAddr::from(([127, 0, 0, 1], 23_400 + index)).into(),
            load_balancing_parameters: Some(LoadBalancingParams::default()),
            sticky_id: None,
            backup: None,
            unix_path: None,
            max_connections,
        })
        .into()
    }

    fn send(server: &mut Server, request: Request) {
        server.notify_proxys(WorkerRequest {
            id: "test-max-connections".to_owned(),
            content: request,
        });
    }

    fn cluster_default(server: &Server) -> Option<u32> {
        server.backends.borrow().backends[CLUSTER].max_connections_per_backend()
    }

    /// The own cap of each backend of the cluster, in registration order.
    fn backend_caps(server: &Server) -> Vec<Option<u32>> {
        server.backends.borrow().backends[CLUSTER]
            .backends()
            .iter()
            .map(|backend| backend.borrow().max_connections)
            .collect()
    }

    /// TO SEE THIS RED: drop the `set_max_connections_per_backend_for_cluster`
    /// call from `Worker::add_cluster`.
    #[test]
    fn add_cluster_sets_the_default_and_an_upsert_without_it_restores_unlimited() {
        let mut server = bare_server();
        send(&mut server, cluster(Some(3)));
        assert_eq!(cluster_default(&server), Some(3));
        send(&mut server, cluster(Some(0)));
        assert_eq!(
            cluster_default(&server),
            Some(0),
            "0 is carried as unlimited"
        );
        send(&mut server, cluster(Some(5)));
        send(&mut server, cluster(None));
        assert_eq!(
            cluster_default(&server),
            None,
            "an AddCluster upsert without the field leaves the backends unlimited"
        );
    }

    #[test]
    fn add_backend_carries_its_own_cap_and_an_upsert_replaces_it() {
        let mut server = bare_server();
        send(&mut server, cluster(None));
        send(&mut server, backend(0, Some(2)));
        send(&mut server, backend(1, Some(0)));
        assert_eq!(backend_caps(&server), vec![Some(2), Some(0)]);
        send(&mut server, backend(0, None));
        assert_eq!(
            backend_caps(&server),
            vec![None, Some(0)],
            "an upsert replaces the cap of the backend in place"
        );
    }

    #[test]
    fn a_new_worker_replays_both_caps_from_the_initial_state() {
        let mut state = ConfigState::new();
        for request in [
            cluster(Some(4)),
            backend(0, None),
            backend(1, Some(0)),
            backend(2, Some(7)),
        ] {
            state
                .dispatch(&request)
                .expect("the main state accepts the order");
        }

        let mut server = bare_server();
        server
            .replay_initial_state(state.produce_initial_state())
            .expect("the replay succeeds");
        assert_eq!(cluster_default(&server), Some(4));
        assert_eq!(backend_caps(&server), vec![None, Some(0), Some(7)]);
        let limits: Vec<Option<usize>> = server.backends.borrow().backends[CLUSTER]
            .backends()
            .iter()
            .map(|backend| backend.borrow().connection_limit(Some(4)))
            .collect();
        assert_eq!(limits, vec![Some(4), None, Some(7)]);
    }
}

#[cfg(test)]
mod remove_cluster_cascade_tests {
    use sozu_command::{
        config::ListenerBuilder,
        proto::command::{
            LoadBalancingParams, PathRule, ReplaceHttpFrontend, RequestHttpFrontend,
            RequestTcpFrontend, RequestUdpFrontend, RulePosition, SocketAddress,
        },
        state::ClusterId,
    };

    use super::listener_lifecycle_tests::bare_server;
    use super::*;
    use crate::{
        L7ListenerHandler, protocol::http::parser::Method, router::NoHeaders, testing::provide_port,
    };

    const REMOVED: &str = "cascade_removed";
    const KEPT: &str = "cascade_kept";

    /// The answers the worker queues for `request`. Events it queues along
    /// the way (a removed backend's, for instance) are not answers and are
    /// left out.
    fn send(server: &mut Server, id: &str, request: RequestType) -> Vec<WorkerResponse> {
        server.notify_proxys(WorkerRequest {
            id: id.to_owned(),
            content: request.into(),
        });
        QUEUE.with(|queue| {
            queue
                .borrow_mut()
                .drain(..)
                .filter(|response| response.id != "EVENT")
                .collect()
        })
    }

    fn http_front(cluster_id: Option<&str>, hostname: &str, path: &str) -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: cluster_id.map(str::to_owned),
            hostname: hostname.to_owned(),
            path: PathRule::prefix(path.to_owned()),
            address: SocketAddress::new_v4(127, 0, 0, 1, 0),
            ..Default::default()
        }
    }

    /// A listener of each type at `address`, in the state of the worker and not in its
    /// proxies: they refuse what the state accepts at this address.
    fn hold_listeners_that_no_proxy_has(server: &mut Server, address: SocketAddress) {
        let http = ListenerBuilder::new_http(address).to_http(None);
        let https = ListenerBuilder::new_https(address).to_tls(None);
        let tcp = ListenerBuilder::new_tcp(address).to_tcp(None);
        let udp = ListenerBuilder::new_udp(address).to_udp(None);
        for add in [
            RequestType::AddHttpListener(http.expect("an HTTP listener")),
            RequestType::AddHttpsListener(https.expect("an HTTPS listener")),
            RequestType::AddTcpListener(tcp.expect("a TCP listener")),
            RequestType::AddUdpListener(udp.expect("a UDP listener")),
        ] {
            let held = server.config_state.dispatch(&add.into());
            held.expect("the listener must enter the worker state");
        }
    }

    /// A proxy can reject an order after the worker's `ConfigState` accepted
    /// it. The worker must then restore its state, or `QueryClusterById`
    /// reports an object the runtime never installed and disagrees with the
    /// main process after its own rollback.
    #[test]
    fn a_proxy_rejection_rolls_back_reversible_worker_state() {
        let cluster_id = "worker-rollback";
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let http = http_front(Some(cluster_id), "rollback.test", "/");

        let requests = [
            RequestType::AddHttpFrontend(RequestHttpFrontend {
                address,
                ..http.clone()
            }),
            RequestType::AddHttpsFrontend(RequestHttpFrontend { address, ..http }),
            RequestType::AddTcpFrontend(RequestTcpFrontend {
                cluster_id: cluster_id.to_owned(),
                address,
                ..Default::default()
            }),
            RequestType::AddUdpFrontend(RequestUdpFrontend {
                cluster_id: cluster_id.to_owned(),
                address,
                ..Default::default()
            }),
        ];

        for (index, request) in requests.into_iter().enumerate() {
            let mut server = bare_server();
            for response in send(
                &mut server,
                &format!("cluster-{index}"),
                RequestType::AddCluster(Cluster {
                    cluster_id: cluster_id.to_owned(),
                    ..Default::default()
                }),
            ) {
                assert_eq!(response.status, ResponseStatus::Ok as i32);
            }

            let responses = send(&mut server, &format!("frontend-{index}"), request);
            assert_eq!(
                responses
                    .iter()
                    .map(|response| response.status)
                    .collect::<Vec<_>>(),
                vec![ResponseStatus::Failure as i32],
                "a frontend with no listener must be refused: {responses:?}"
            );

            let cluster = server
                .config_state
                .cluster_state(cluster_id)
                .expect("the setup cluster must stay in worker state");
            assert!(
                cluster.http_frontends.is_empty()
                    && cluster.https_frontends.is_empty()
                    && cluster.tcp_frontends.is_empty()
                    && cluster.udp_frontends.is_empty(),
                "a refused frontend must not remain in worker ConfigState: {cluster:?}"
            );
        }
    }

    /// Removing a frontend is keyed by only its routing identity. If the
    /// runtime refuses the removal after `ConfigState` accepted it, rollback
    /// must restore the complete stored frontend rather than manufacture an
    /// `Add` from the removal selector and lose metadata.
    #[test]
    fn a_refused_frontend_removal_restores_the_exact_stored_frontend() {
        let cluster_id = "worker-remove-rollback";
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let tags = std::collections::BTreeMap::from([("owner".to_owned(), "preserved".to_owned())]);
        let mut http = http_front(Some(cluster_id), "remove.test", "/api");
        http.address = address;
        http.method = Some("POST".to_owned());
        http.position = RulePosition::Post.into();
        http.tags = tags.clone();
        http.rewrite_host = Some("internal.test".to_owned());

        let mut http_selector = http.clone();
        http_selector.position = RulePosition::Tree.into();
        http_selector.tags.clear();
        http_selector.rewrite_host = None;

        let mut https = http.clone();
        https.hostname = "secure-remove.test".to_owned();
        let mut https_selector = https.clone();
        https_selector.position = RulePosition::Tree.into();
        https_selector.tags.clear();
        https_selector.rewrite_host = None;

        let tcp = RequestTcpFrontend {
            cluster_id: cluster_id.to_owned(),
            address,
            tags: tags.clone(),
            sni: Some("REMOVE.TEST".to_owned()),
            alpn: vec!["http/1.1".to_owned(), "h2".to_owned()],
        };
        let tcp_selector = RequestTcpFrontend {
            tags: Default::default(),
            sni: Some("remove.test".to_owned()),
            alpn: vec!["h2".to_owned(), "http/1.1".to_owned()],
            ..tcp.clone()
        };

        let udp = RequestUdpFrontend {
            cluster_id: cluster_id.to_owned(),
            address,
            tags,
        };

        let cases = [
            (
                "http",
                RequestType::AddHttpFrontend(http),
                RequestType::RemoveHttpFrontend(http_selector),
            ),
            (
                "https",
                RequestType::AddHttpsFrontend(https),
                RequestType::RemoveHttpsFrontend(https_selector),
            ),
            (
                "tcp",
                RequestType::AddTcpFrontend(tcp),
                RequestType::RemoveTcpFrontend(tcp_selector),
            ),
            (
                "udp",
                RequestType::AddUdpFrontend(udp.clone()),
                RequestType::RemoveUdpFrontend(udp),
            ),
        ];

        for (protocol, add, remove) in cases {
            let mut server = bare_server();
            hold_listeners_that_no_proxy_has(&mut server, address);
            server
                .config_state
                .dispatch(
                    &RequestType::AddCluster(Cluster {
                        cluster_id: cluster_id.to_owned(),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("the setup cluster must enter worker state");
            server
                .config_state
                .dispatch(&add.into())
                .unwrap_or_else(|error| {
                    panic!("the {protocol} setup frontend must be stored: {error}")
                });
            let before = server
                .config_state
                .cluster_state(cluster_id)
                .expect("the setup cluster must expose its frontend");

            let responses = send(&mut server, &format!("remove-{protocol}"), remove);
            assert_eq!(
                responses
                    .iter()
                    .map(|response| response.status)
                    .collect::<Vec<_>>(),
                vec![ResponseStatus::Failure as i32],
                "a frontend removal with no runtime listener must be refused: {responses:?}"
            );
            assert_eq!(
                server.config_state.cluster_state(cluster_id),
                Some(before),
                "a refused {protocol} removal must restore the complete stored frontend"
            );
        }
    }

    /// A listener added back gets the rules of its address in the order of the worker's
    /// state, and the first `PRE` rule that matches answers. A proxy that does not have the
    /// listener refuses to remove the first one: that rule stays ahead of the other one.
    ///
    /// TO SEE THIS RED: in `Worker::finish_proxy_order`, give the inverse alone to the
    /// state: `self.config_state.dispatch(&rollback.request)`.
    #[test]
    fn a_refused_frontend_removal_keeps_the_order_of_the_rules() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let rule = |hostname: &str| RequestHttpFrontend {
            position: RulePosition::Pre.into(),
            address,
            ..http_front(None, hostname, "/")
        };
        let [ahead, behind] = ["protected.test", "*.test"].map(rule);
        let mut server = bare_server();
        hold_listeners_that_no_proxy_has(&mut server, address);
        for front in [&ahead, &behind] {
            for add in [
                RequestType::AddHttpFrontend(front.to_owned()),
                RequestType::AddHttpsFrontend(front.to_owned()),
            ] {
                let stored = server.config_state.dispatch(&add.into());
                stored.expect("the setup frontend must be stored");
            }
        }

        for removal in [
            RequestType::RemoveHttpFrontend(ahead.to_owned()),
            RequestType::RemoveHttpsFrontend(ahead.to_owned()),
        ] {
            let responses = send(&mut server, "remove-ahead", removal);
            let statuses: Vec<i32> = responses.iter().map(|response| response.status).collect();
            assert_eq!(statuses, [ResponseStatus::Failure as i32], "{responses:?}");
        }
        let state = &server.config_state;
        let http = state.http_fronts_in_replay_order(None);
        let https = state.https_fronts_in_replay_order(None);
        let http: Vec<&str> = http.map(|front| front.hostname.as_str()).collect();
        let https: Vec<&str> = https.map(|front| front.hostname.as_str()).collect();
        let expected = [ahead.hostname, behind.hostname];
        assert_eq!(http, expected);
        assert_eq!(https, expected);
    }

    /// A proxy finds a rule by its route alone: a replacement that the state refuses,
    /// here for its cluster, stops there. One that the state accepts and the proxy
    /// refuses (here it does not have the listener) leaves the frontend and its place as
    /// they were (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `Worker::notify_proxys_inner`, drop the early answer to a
    /// refused replacement: the proxy answers in its place. Or in
    /// `Worker::finish_proxy_order`, do not undo.
    #[test]
    fn a_refused_frontend_replacement_stops_at_the_state_or_is_undone() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let rule = |hostname: &str| RequestHttpFrontend {
            position: RulePosition::Pre.into(),
            required_auth: Some(true),
            address,
            ..http_front(Some("held"), hostname, "/")
        };
        let ahead = rule("protected.test");
        let mut server = bare_server();
        hold_listeners_that_no_proxy_has(&mut server, address);
        for front in [&ahead, &rule("*.test")] {
            for add in [
                RequestType::AddHttpFrontend(front.to_owned()),
                RequestType::AddHttpsFrontend(front.to_owned()),
            ] {
                let stored = server.config_state.dispatch(&add.into());
                stored.expect("the setup frontend must be stored");
            }
        }
        let fronts = |server: &Server| -> Vec<_> {
            let state = &server.config_state;
            let http = state.http_fronts_in_replay_order(None);
            let https = state.https_fronts_in_replay_order(None);
            http.chain(https).cloned().collect()
        };
        let before = fronts(&server);

        for verb in [
            RequestType::ReplaceHttpFrontend,
            RequestType::ReplaceHttpsFrontend,
        ] {
            for (current, by_the_state) in [("another", true), ("held", false)] {
                let order = verb(ReplaceHttpFrontend {
                    frontend: RequestHttpFrontend {
                        cluster_id: Some("new".to_owned()),
                        required_auth: None,
                        priority: Some(-1),
                        ..ahead.to_owned()
                    },
                    current_cluster_id: Some(current.to_owned()),
                });
                let responses = send(&mut server, "replace", order);
                assert_eq!(responses.len(), 1, "{responses:?}");
                assert_eq!(responses[0].status, ResponseStatus::Failure as i32);
                assert_eq!(
                    responses[0]
                        .message
                        .starts_with("Could not execute order on config state"),
                    by_the_state,
                    "{current}: {responses:?}"
                );
                assert_eq!(fronts(&server), before, "{current}");
            }
        }
    }

    /// A cluster keeps its own limit when the global one is turned off, and what it
    /// counted with it: a client that is at that limit is still refused. The order
    /// forgot the connections that were open, those of every cluster, and the
    /// client got as many again.
    ///
    /// TO SEE THIS RED: in `Server::notify`, clear `connections_per_cluster_ip` or
    /// `connections_per_cluster_subnet` of the sessions when the limit is 0.
    #[test]
    fn turning_a_global_limit_off_forgets_no_connection_of_a_cluster_with_its_own() {
        for order in [
            RequestType::SetMaxConnectionsPerIp(0),
            RequestType::SetMaxConnectionsPerSubnet(0),
        ] {
            let mut server = bare_server();
            let (cluster, ip) = ("api", IpAddr::from([203, 0, 113, 9]));
            let sessions = server.sessions.clone();
            let refused = |token| {
                let sessions = sessions.borrow();
                sessions.cluster_connection_at_limit(token, cluster, &ip, Some(1), Some(0))
                    && sessions.cluster_connection_at_limit(token, cluster, &ip, Some(0), Some(1))
            };
            sessions
                .borrow_mut()
                .track_cluster_connection(Token(1), cluster.into(), ip, Some(1));
            assert!(refused(Token(2)), "premise: the client is at its limit");

            server.notify(WorkerRequest {
                id: "limit-off".to_owned(),
                content: order.into(),
            });

            assert!(refused(Token(2)), "its connection is still open");
            sessions.borrow_mut().untrack_all_cluster_ip(Token(1));
            assert!(!refused(Token(2)), "its connection has closed");
        }
    }

    /// What the state of a worker refuses to add must not reach its proxies:
    /// they took it and answered ok, so a second listener shared the address of
    /// the first, and a frontend routed where the state did not say. The main
    /// process heard ok, and nothing removed the surplus.
    ///
    /// TO SEE THIS RED: in `Worker::notify_proxys_inner`, drop the early answer
    /// to a refused addition.
    #[test]
    fn an_addition_that_the_state_refuses_never_reaches_the_proxies() {
        let address = || SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let (http, https, tcp, udp) = (address(), address(), address(), address());
        let rule = |cluster: &str, address, position: RulePosition| RequestHttpFrontend {
            position: position.into(),
            address,
            ..http_front(Some(cluster), "example.com", "/")
        };
        let udp_rule = |cluster: &str| RequestUdpFrontend {
            cluster_id: cluster.to_owned(),
            address: udp,
            tags: Default::default(),
        };
        let listeners = [
            RequestType::AddHttpListener(ListenerBuilder::new_http(http).to_http(None).unwrap()),
            RequestType::AddHttpsListener(ListenerBuilder::new_https(https).to_tls(None).unwrap()),
            RequestType::AddTcpListener(ListenerBuilder::new_tcp(tcp).to_tcp(None).unwrap()),
            RequestType::AddUdpListener(ListenerBuilder::new_udp(udp).to_udp(None).unwrap()),
        ];
        let mut server = bare_server();
        let order = |server: &mut Server, order: RequestType| -> (i32, String) {
            let mut responses = send(server, "order", order);
            assert_eq!(responses.len(), 1, "{responses:?}");
            let response = responses.remove(0);
            (response.status, response.message)
        };
        let (ok, failure) = (ResponseStatus::Ok as i32, ResponseStatus::Failure as i32);
        for listener in &listeners {
            assert_eq!(order(&mut server, listener.to_owned()).0, ok);
        }
        for front in [
            RequestType::AddHttpFrontend(rule("held", http, RulePosition::Tree)),
            RequestType::AddHttpsFrontend(rule("held", https, RulePosition::Tree)),
            RequestType::AddUdpFrontend(udp_rule("held")),
        ] {
            assert_eq!(order(&mut server, front).0, ok);
        }
        let slots = server.sessions.borrow().slab.len();
        let (listening, state) = (server.base_sessions_count, server.config_state.to_owned());

        let refused = [
            RequestType::AddHttpFrontend(rule("held", http, RulePosition::Pre)),
            RequestType::AddHttpsFrontend(rule("held", https, RulePosition::Pre)),
            RequestType::AddUdpFrontend(udp_rule("other")),
        ];
        for addition in listeners.into_iter().chain(refused) {
            let what = format!("{addition:?}");
            let (status, message) = order(&mut server, addition);
            assert_eq!(status, failure, "{what}");
            assert!(
                message.starts_with("Could not execute order on config state"),
                "{what}: {message}"
            );
        }
        assert_eq!(server.sessions.borrow().slab.len(), slots);
        assert_eq!(server.base_sessions_count, listening);
        assert_eq!(server.config_state.hash_state(), state.hash_state());

        // The frontend that is there already changes nothing: still ok.
        let again = RequestType::AddUdpFrontend(udp_rule("held"));
        assert_eq!(order(&mut server, again).0, ok);
    }

    /// A frontend with a priority, an answer, a redirect or header predicates comes under an
    /// order of its own (`RequestType::add_http_frontend`). The worker refuses each of them
    /// for a route that its state has, and goes on routing as the state says.
    ///
    /// TO SEE THIS RED: in `is_refused_addition`, look at the orders `AddHttpFrontend` and
    /// `AddHttpsFrontend` rather than at the error.
    #[test]
    fn no_order_adds_a_second_frontend_to_a_route() {
        type Verb = fn(RequestHttpFrontend) -> RequestType;
        let http_verbs: [Verb; 6] = [
            RequestType::AddHttpFrontend,
            RequestType::AddHttpFrontendWithHeaderPredicates,
            RequestType::AddHttpFrontendWithSilentClose,
            RequestType::AddHttpFrontendWithAnswer,
            RequestType::AddHttpFrontendWithExtendedRedirect,
            RequestType::AddHttpFrontendWithPriority,
        ];
        let https_verbs: [Verb; 6] = [
            RequestType::AddHttpsFrontend,
            RequestType::AddHttpsFrontendWithHeaderPredicates,
            RequestType::AddHttpsFrontendWithSilentClose,
            RequestType::AddHttpsFrontendWithAnswer,
            RequestType::AddHttpsFrontendWithExtendedRedirect,
            RequestType::AddHttpsFrontendWithPriority,
        ];
        let address = || SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let (http, https) = (address(), address());
        let rule = |cluster: &str, address, position: RulePosition| RequestHttpFrontend {
            position: position.into(),
            address,
            ..http_front(Some(cluster), "example.com", "/")
        };
        let mut server = bare_server();
        for order in [
            RequestType::AddHttpListener(ListenerBuilder::new_http(http).to_http(None).unwrap()),
            RequestType::AddHttpsListener(ListenerBuilder::new_https(https).to_tls(None).unwrap()),
            RequestType::AddHttpFrontend(rule("held", http, RulePosition::Tree)),
            RequestType::AddHttpsFrontend(rule("held", https, RulePosition::Tree)),
        ] {
            for response in send(&mut server, "setup", order) {
                assert!(!response.is_failure(), "{response:?}");
            }
        }

        // The router looks at the `PRE` rules first: one more would answer for the route.
        let again = [(http, http_verbs), (https, https_verbs)].map(|(address, verbs)| {
            verbs.map(|verb| verb(rule("other", address, RulePosition::Pre)))
        });
        for order in again.into_iter().flatten() {
            let what = format!("{order:?}");
            let responses = send(&mut server, "again", order);
            let [response] = &responses[..] else {
                panic!("{what}: {responses:?}");
            };
            assert!(response.is_failure(), "{what}: {response:?}");
            let refusal = "Could not execute order on config state";
            assert!(
                response.message.starts_with(refusal),
                "{what}: {response:?}"
            );
        }
        let route = http_route(&server, http, "example.com", "/");
        assert_eq!(route, Some(Some("held".to_owned())));
    }

    /// A request-only inverse is safe only after the corresponding `Add`
    /// entered `ConfigState`. A duplicate is rejected before mutation; if the
    /// runtime then refuses it too, applying the inverse would delete the
    /// frontend that predated the request.
    #[test]
    fn a_refused_duplicate_frontend_add_preserves_the_preexisting_frontend() {
        let cluster_id = "worker-add-rollback";
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let tags =
            std::collections::BTreeMap::from([("owner".to_owned(), "preexisting".to_owned())]);
        let mut http = http_front(Some(cluster_id), "duplicate.test", "/api");
        http.address = address;
        http.method = Some("PATCH".to_owned());
        http.position = RulePosition::Pre.into();
        http.tags = tags.clone();

        let mut https = http.clone();
        https.hostname = "secure-duplicate.test".to_owned();
        let tcp = RequestTcpFrontend {
            cluster_id: cluster_id.to_owned(),
            address,
            tags: tags.clone(),
            sni: Some("duplicate.test".to_owned()),
            alpn: vec!["h2".to_owned()],
        };
        let udp = RequestUdpFrontend {
            cluster_id: cluster_id.to_owned(),
            address,
            tags,
        };

        let cases = [
            ("http", RequestType::AddHttpFrontend(http)),
            ("https", RequestType::AddHttpsFrontend(https)),
            ("tcp", RequestType::AddTcpFrontend(tcp)),
            ("udp", RequestType::AddUdpFrontend(udp)),
        ];

        for (protocol, add) in cases {
            let mut server = bare_server();
            server
                .config_state
                .dispatch(
                    &RequestType::AddCluster(Cluster {
                        cluster_id: cluster_id.to_owned(),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("the setup cluster must enter worker state");
            server
                .config_state
                .dispatch(&add.clone().into())
                .unwrap_or_else(|error| {
                    panic!("the {protocol} setup frontend must be stored: {error}")
                });
            let before = server
                .config_state
                .cluster_state(cluster_id)
                .expect("the setup cluster must expose its frontend");

            let responses = send(&mut server, &format!("duplicate-{protocol}"), add);
            assert_eq!(
                responses
                    .iter()
                    .map(|response| response.status)
                    .collect::<Vec<_>>(),
                vec![ResponseStatus::Failure as i32],
                "a duplicate frontend with no runtime listener must be refused: {responses:?}"
            );
            assert_eq!(
                server.config_state.cluster_state(cluster_id),
                Some(before),
                "a refused duplicate {protocol} add must preserve the preexisting frontend"
            );
        }
    }

    /// Listener adds are request-invertible only on the vacant state path. A
    /// duplicate state error must leave rollback unarmed when the runtime also
    /// refuses the order.
    #[test]
    fn a_refused_duplicate_listener_add_preserves_the_preexisting_listener() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let mut listener = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("the test HTTP listener configuration must build");
        // An answer template the runtime cannot parse makes it refuse the
        // duplicate too (`HttpListener::new`); `ConfigState` does not parse
        // templates, so the setup listener still enters the worker state.
        listener
            .answers
            .insert("404".to_owned(), "not a valid http response".to_owned());
        let mut server = bare_server();
        server
            .config_state
            .dispatch(&RequestType::AddHttpListener(listener.clone()).into())
            .expect("the setup listener must enter worker state");
        let before = server.config_state.http_listeners.clone();

        let responses = send(
            &mut server,
            "duplicate-listener",
            RequestType::AddHttpListener(listener),
        );
        assert_eq!(
            responses
                .iter()
                .map(|response| response.status)
                .collect::<Vec<_>>(),
            vec![ResponseStatus::Failure as i32],
            "the runtime must refuse the duplicate listener: {responses:?}"
        );
        assert_eq!(
            server.config_state.http_listeners, before,
            "a refused duplicate listener add must preserve the preexisting listener"
        );
    }

    fn backend(cluster_id: &str, port: u16) -> AddBackend {
        AddBackend {
            cluster_id: cluster_id.to_owned(),
            backend_id: format!("{cluster_id}-0"),
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            load_balancing_parameters: Some(LoadBalancingParams::default()),
            ..Default::default()
        }
    }

    /// Admission leases belong to live frontend-session tokens, not to the
    /// current cluster configuration object. Removing a cluster therefore
    /// leaves the old session's contribution in both counters; re-adding the
    /// same id lets a new session contribute alongside it; closing either
    /// session releases exactly that token's contribution.
    ///
    /// To SEE THIS RED: change `untrack_all_cluster_ip`'s per-IP decrement from
    /// `saturating_sub(1)` to `saturating_sub(0)`. The old lease then remains at
    /// two and the post-close assertion fails, proving this observes release
    /// rather than only reconfiguration.
    #[test]
    fn remove_then_readd_same_cluster_id_preserves_and_releases_live_admission_leases() {
        let mut server = bare_server();
        let cluster_id = ClusterId::from(REMOVED);
        let source: IpAddr = "203.0.113.9".parse().expect("test address must parse");
        let subnet = server.sessions.borrow().subnet_key(&source);
        let old_token = Token(60_001);
        let new_token = Token(60_002);

        for response in send(
            &mut server,
            "add-old-incarnation",
            RequestType::AddCluster(Cluster {
                cluster_id: REMOVED.to_owned(),
                max_connections_per_ip: Some(2),
                max_connections_per_subnet: Some(2),
                ..Default::default()
            }),
        ) {
            assert_eq!(response.status, ResponseStatus::Ok as i32);
        }
        server.sessions.borrow_mut().track_cluster_connection(
            old_token,
            cluster_id.clone(),
            source,
            Some(2),
        );

        for response in send(
            &mut server,
            "remove-old-incarnation",
            RequestType::RemoveCluster(REMOVED.to_owned()),
        ) {
            assert_eq!(response.status, ResponseStatus::Ok as i32);
        }
        for response in send(
            &mut server,
            "add-new-incarnation",
            RequestType::AddCluster(Cluster {
                cluster_id: REMOVED.to_owned(),
                max_connections_per_ip: Some(2),
                max_connections_per_subnet: Some(2),
                ..Default::default()
            }),
        ) {
            assert_eq!(response.status, ResponseStatus::Ok as i32);
        }

        {
            let mut sessions = server.sessions.borrow_mut();
            assert_eq!(sessions.connections_per_cluster_ip[REMOVED][&source], 1);
            assert_eq!(sessions.connections_per_cluster_subnet[REMOVED][&subnet], 1);
            sessions.track_cluster_connection(new_token, cluster_id, source, Some(2));
            assert_eq!(sessions.connections_per_cluster_ip[REMOVED][&source], 2);
            assert_eq!(sessions.connections_per_cluster_subnet[REMOVED][&subnet], 2);

            sessions.untrack_all_cluster_ip(old_token);
            assert_eq!(sessions.connections_per_cluster_ip[REMOVED][&source], 1);
            assert_eq!(sessions.connections_per_cluster_subnet[REMOVED][&subnet], 1);
            assert!(sessions.cluster_ip_tracks.contains_key(&new_token));
            assert!(sessions.cluster_subnet_tracks.contains_key(&new_token));

            sessions.untrack_all_cluster_ip(new_token);
            assert!(!sessions.connections_per_cluster_ip.contains_key(REMOVED));
            assert!(
                !sessions
                    .connections_per_cluster_subnet
                    .contains_key(REMOVED)
            );
        }
    }

    /// The route an HTTP request to `hostname` + `path` resolves to on the
    /// worker's only HTTP listener, as a cluster id (`Some(None)` for a route
    /// that names no cluster), or `None` when nothing routes it.
    fn http_route(
        server: &Server,
        address: SocketAddress,
        hostname: &str,
        path: &str,
    ) -> Option<Option<String>> {
        let http = server.http.borrow();
        let token = http
            .listener_token(&SocketAddr::from(address).into())
            .expect("the test HTTP listener must own a token");
        let listener = http
            .get_listener(&token)
            .expect("the test HTTP listener must exist");
        listener
            .borrow()
            .frontend_from_request(hostname, path, &Method::Get, &crate::router::NoHeaders)
            .ok()
            .map(|route| route.cluster_id.map(|id| id.to_string()))
    }

    /// A cluster that shares requests stays, with its routes: the worker answers an error
    /// to its removal and touches no proxy. Once a replacement no longer names it, it
    /// goes, and the route of the others stays (sozu-proxy/sozu#2009).
    ///
    /// TO SEE THIS RED: in `Worker::notify_proxys_inner`, drop the early answer to
    /// `StateError::ClusterSharesFrontends`: the worker answers ok. Or drop
    /// `ReplaceHttpFrontendWithWeightedClusters` from `HttpProxy::notify`.
    #[test]
    fn a_worker_keeps_a_cluster_that_shares_requests() {
        use sozu_command::proto::command::WeightedCluster;

        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let mut server = bare_server();
        let shared = |targets: &[(&str, u32)]| RequestHttpFrontend {
            address,
            weighted_clusters: targets
                .iter()
                .map(|(cluster_id, weight)| WeightedCluster::new(*cluster_id, *weight))
                .collect(),
            ..http_front(None, "shared.test", "/")
        };
        let listener = ListenerBuilder::new_http(address).to_http(None);
        let mut orders = vec![RequestType::AddHttpListener(
            listener.expect("an HTTP listener"),
        )];
        for cluster_id in ["blue", "green"] {
            orders.push(RequestType::AddCluster(Cluster {
                cluster_id: cluster_id.to_owned(),
                ..Default::default()
            }));
        }
        orders.push(RequestType::add_http_frontend(shared(&[
            ("blue", 95),
            ("green", 5),
        ])));
        let mut ask = |order: RequestType| {
            let answers = send(&mut server, "order", order);
            let refused = answers.iter().any(|answer| answer.is_failure());
            let http = server.http.borrow();
            let token = http
                .listener_token(&SocketAddr::from(address).into())
                .expect("the listener has a token");
            let listener = http.get_listener(&token).expect("the listener exists");
            let route = listener.borrow().frontend_from_request(
                "shared.test",
                "/",
                &Method::Get,
                &crate::router::NoHeaders,
            );
            let shares = route.ok().and_then(|route| route.weighted_clusters);
            let is_known = server.config_state.clusters.contains_key("green");
            (refused, shares.is_some(), is_known)
        };
        for order in orders {
            assert!(!ask(order).0);
        }

        let removal = || RequestType::RemoveCluster("green".to_owned());
        assert_eq!(ask(removal()), (true, true, true));
        let blue = ReplaceHttpFrontend {
            frontend: shared(&[("blue", 1)]),
            current_cluster_id: None,
        };
        let order = RequestType::replace_http_frontend(blue);
        assert_eq!(ask(order), (false, true, true));
        assert_eq!(ask(removal()), (false, true, false));
    }

    /// A worker applies a replacement to its state and to its listener together: the
    /// next request on that listener gets the new rule. An order that the state
    /// refuses, for its cluster, or that the router refuses, for its rewrite, changes
    /// neither, place in the state included (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `Worker::notify_proxys_inner`, drop the early answer to a
    /// refused replacement: the listener takes the frontend of another cluster. Or in
    /// `Worker::finish_proxy_order`, do not undo. Or drop the replacement from
    /// `HttpProxy::notify` or `HttpsProxy::notify`.
    #[test]
    fn a_frontend_replacement_changes_the_state_and_the_listener_or_neither() {
        type Verb = fn(ReplaceHttpFrontend) -> RequestType;
        for https in [false, true] {
            let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let mut server = bare_server();
            let (listener, add, verb): (_, fn(_) -> _, Verb) = if https {
                let config = ListenerBuilder::new_https(address).to_tls(None);
                let config = config.expect("an HTTPS listener");
                (
                    RequestType::AddHttpsListener(config),
                    RequestType::AddHttpsFrontend,
                    RequestType::ReplaceHttpsFrontend,
                )
            } else {
                let config = ListenerBuilder::new_http(address).to_http(None);
                let config = config.expect("an HTTP listener");
                (
                    RequestType::AddHttpListener(config),
                    RequestType::AddHttpFrontend,
                    RequestType::ReplaceHttpFrontend,
                )
            };
            let rule = |cluster: &str, hostname: &str| RequestHttpFrontend {
                position: RulePosition::Pre.into(),
                address,
                ..http_front(Some(cluster), hostname, "/")
            };
            // Both match `protected.test`, and the first one answers.
            let held = rule("held", "protected.test");
            for order in [listener, add(held.clone()), add(rule("open", "*.test"))] {
                for response in send(&mut server, "setup", order) {
                    assert!(!response.is_failure(), "{response:?}");
                }
            }
            let route = |server: &Server| {
                let at = SocketAddr::from(address);
                let ask = |listener: &dyn L7ListenerHandler| {
                    listener.frontend_from_request("protected.test", "/", &Method::Get, &NoHeaders)
                };
                let route = if https {
                    let listeners = server.https.borrow().listeners_at(at);
                    ask(&*listeners.expect("a listener")[0].borrow())
                } else {
                    let proxy = server.http.borrow();
                    let token = proxy.listener_token(&at.into()).expect("a listener");
                    let listener = proxy.get_listener(&token).expect("a listener");
                    ask(&*listener.borrow())
                };
                let route = route.expect("two rules match");
                let cluster = route.cluster_id.map(|cluster| cluster.to_string());
                (cluster.expect("a cluster"), route.required_auth)
            };
            let stored = |server: &Server| -> Vec<_> {
                let state = &server.config_state;
                let http = state.http_fronts_in_replay_order(None);
                let https = state.https_fronts_in_replay_order(None);
                http.chain(https).cloned().collect()
            };
            let before = stored(&server);
            let new = RequestHttpFrontend {
                cluster_id: Some("new".to_owned()),
                required_auth: Some(true),
                ..held
            };

            // The priority would put the rule behind the other one.
            let behind = RequestHttpFrontend {
                priority: Some(-1),
                ..new.clone()
            };
            let wrong = RequestHttpFrontend {
                rewrite_path: Some("/$PATH[9]".to_owned()),
                ..behind.clone()
            };
            for (current, frontend) in [("another", behind), ("held", wrong)] {
                let order = verb(ReplaceHttpFrontend {
                    frontend,
                    current_cluster_id: Some(current.to_owned()),
                });
                let responses = send(&mut server, "refused", order);
                assert_eq!(responses.len(), 1, "{responses:?}");
                assert!(responses[0].is_failure(), "{responses:?}");
                assert_eq!(stored(&server), before, "{current}, https: {https}");
                assert_eq!(route(&server), ("held".to_owned(), false), "{current}");
            }

            let order = verb(ReplaceHttpFrontend {
                frontend: new.clone(),
                current_cluster_id: Some("held".to_owned()),
            });
            let responses = send(&mut server, "accepted", order);
            assert_eq!(responses.len(), 1, "{responses:?}");
            assert!(!responses[0].is_failure(), "{responses:?}");
            assert_eq!(route(&server), ("new".to_owned(), true), "https: {https}");
            let new = new.to_frontend().expect("a frontend");
            assert_eq!(stored(&server), [new, before[1].to_owned()]);
        }
    }

    /// A removed cluster's HTTP routes and backends are gone from the worker,
    /// while another cluster's and a route that names no cluster stay. The
    /// worker answers the `RemoveCluster` once, and a removal of one of the
    /// cluster's objects sent afterwards (what a main process that predates
    /// the cascade still sends) answers ok instead of failing on a route the
    /// cascade already removed.
    #[test]
    fn remove_cluster_removes_its_routes_and_backends_from_the_worker() {
        let mut server = bare_server();
        let http_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let tcp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());

        let mut removed_front = http_front(Some(REMOVED), "removed.test", "/");
        removed_front.address = http_address;
        // A pre-rule: unlike a tree rule, removing it twice is an error in
        // `Router::remove_pre_rule` (`crates/proto/src/router/mod.rs`).
        removed_front.position = RulePosition::Pre.into();
        let mut deny_front = http_front(None, "removed.test", "/deny");
        deny_front.address = http_address;
        let mut kept_front = http_front(Some(KEPT), "kept.test", "/");
        kept_front.address = http_address;
        let removed_tcp_front = RequestTcpFrontend {
            cluster_id: REMOVED.to_owned(),
            address: tcp_address,
            ..Default::default()
        };

        let setup = vec![
            RequestType::AddHttpListener(
                ListenerBuilder::new_http(http_address)
                    .to_http(None)
                    .expect("could not build the test HTTP listener config"),
            ),
            RequestType::AddTcpListener(
                ListenerBuilder::new_tcp(tcp_address)
                    .to_tcp(None)
                    .expect("could not build the test TCP listener config"),
            ),
            RequestType::AddCluster(Cluster {
                cluster_id: REMOVED.to_owned(),
                ..Default::default()
            }),
            RequestType::AddCluster(Cluster {
                cluster_id: KEPT.to_owned(),
                ..Default::default()
            }),
            RequestType::AddHttpFrontend(removed_front.clone()),
            RequestType::AddHttpFrontend(deny_front),
            RequestType::AddHttpFrontend(kept_front),
            RequestType::AddTcpFrontend(removed_tcp_front.clone()),
            RequestType::AddBackend(backend(REMOVED, 1026)),
            RequestType::AddBackend(backend(KEPT, 1027)),
        ];
        for (index, request) in setup.into_iter().enumerate() {
            for response in send(&mut server, &format!("setup-{index}"), request) {
                assert_eq!(
                    response.status,
                    ResponseStatus::Ok as i32,
                    "setup must succeed: {response:?}"
                );
            }
        }
        assert_eq!(
            http_route(&server, http_address, "removed.test", "/"),
            Some(Some(REMOVED.to_owned())),
            "premise: the removed cluster's hostname routes to it"
        );

        let responses = send(
            &mut server,
            "remove-cluster",
            RequestType::RemoveCluster(REMOVED.to_owned()),
        );
        assert_eq!(
            responses.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["remove-cluster"],
            "the worker must answer the RemoveCluster exactly once: {responses:?}"
        );
        assert_eq!(
            responses[0].status,
            ResponseStatus::Ok as i32,
            "RemoveCluster must succeed: {responses:?}"
        );

        assert_eq!(
            http_route(&server, http_address, "removed.test", "/"),
            None,
            "the removed cluster's hostname must no longer route"
        );
        assert_eq!(
            http_route(&server, http_address, "removed.test", "/deny"),
            Some(None),
            "a route that names no cluster must survive the removal of a cluster on its hostname"
        );
        assert_eq!(
            http_route(&server, http_address, "kept.test", "/"),
            Some(Some(KEPT.to_owned())),
            "another cluster's route must stay"
        );
        let backends = server.backends.borrow();
        assert!(
            !backends.backends.contains_key(REMOVED),
            "the removed cluster's backends must be gone from the BackendMap"
        );
        assert!(
            backends.backends.contains_key(KEPT),
            "another cluster's backends must stay"
        );
        drop(backends);

        for (index, request) in [
            RequestType::RemoveHttpFrontend(removed_front),
            RequestType::RemoveTcpFrontend(removed_tcp_front),
            RequestType::RemoveBackend(RemoveBackend {
                cluster_id: REMOVED.to_owned(),
                backend_id: format!("{REMOVED}-0"),
                address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
            }),
        ]
        .into_iter()
        .enumerate()
        {
            let responses = send(&mut server, &format!("follow-up-{index}"), request);
            assert!(
                !responses.is_empty()
                    && responses
                        .iter()
                        .all(|r| r.status == ResponseStatus::Ok as i32),
                "a removal the cascade already performed must answer ok: {responses:?}"
            );
        }
    }

    /// A backend belongs to its cluster: the worker refuses an `AddBackend`
    /// for a cluster it does not hold, never added or already removed, and
    /// never adds it to its `BackendMap`, where it would outlive its cluster.
    #[test]
    fn a_backend_of_an_unknown_cluster_is_refused_by_the_worker() {
        const ORPHAN: &str = "orphan";
        let mut server = bare_server();
        let assert_refused = |server: &mut Server, id: &str, port: u16| {
            let responses = send(server, id, RequestType::AddBackend(backend(ORPHAN, port)));
            assert!(
                !responses.is_empty()
                    && responses
                        .iter()
                        .all(|r| r.status == ResponseStatus::Failure as i32),
                "a backend of an unknown cluster must be refused: {responses:?}"
            );
            assert!(
                !server.backends.borrow().backends.contains_key(ORPHAN),
                "a refused backend must not reach the BackendMap"
            );
        };

        assert_refused(&mut server, "never-added", 1026);

        for (index, request) in [
            RequestType::AddCluster(Cluster {
                cluster_id: ORPHAN.to_owned(),
                ..Default::default()
            }),
            RequestType::AddBackend(backend(ORPHAN, 1026)),
            RequestType::RemoveCluster(ORPHAN.to_owned()),
        ]
        .into_iter()
        .enumerate()
        {
            for response in send(&mut server, &format!("step-{index}"), request) {
                assert_eq!(
                    response.status,
                    ResponseStatus::Ok as i32,
                    "step must succeed: {response:?}"
                );
            }
        }

        assert_refused(&mut server, "removed", 1027);
    }

    /// The route key names no cluster, so cluster B can take the key cluster
    /// A's frontend used. A removal of A's frontend arriving afterwards must
    /// leave B's route in the worker's router, whether A is gone (the removal
    /// answers ok: A's frontend went with A) or still there (refused).
    #[test]
    fn a_stale_frontend_removal_never_removes_another_clusters_route() {
        let http_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let route = |cluster_id: &str| {
            let mut front = http_front(Some(cluster_id), "reused.test", "/");
            front.address = http_address;
            front
        };
        let cluster = |cluster_id: &str| {
            RequestType::AddCluster(Cluster {
                cluster_id: cluster_id.to_owned(),
                ..Default::default()
            })
        };
        let listener = || {
            RequestType::AddHttpListener(
                ListenerBuilder::new_http(http_address)
                    .to_http(None)
                    .expect("could not build the test HTTP listener config"),
            )
        };

        for (a_is_gone, setup, expected_status) in [
            (
                true,
                vec![
                    listener(),
                    cluster("stale_a"),
                    RequestType::AddHttpFrontend(route("stale_a")),
                    RequestType::RemoveCluster("stale_a".to_owned()),
                    cluster("stale_b"),
                    RequestType::AddHttpFrontend(route("stale_b")),
                ],
                ResponseStatus::Ok,
            ),
            (
                false,
                vec![
                    listener(),
                    cluster("stale_a"),
                    cluster("stale_b"),
                    RequestType::AddHttpFrontend(route("stale_b")),
                ],
                ResponseStatus::Failure,
            ),
        ] {
            let mut server = bare_server();
            for (index, request) in setup.into_iter().enumerate() {
                for response in send(&mut server, &format!("setup-{index}"), request) {
                    assert_eq!(
                        response.status,
                        ResponseStatus::Ok as i32,
                        "setup must succeed: {response:?}"
                    );
                }
            }
            assert_eq!(
                http_route(&server, http_address, "reused.test", "/"),
                Some(Some("stale_b".to_owned())),
                "premise: cluster B owns the route"
            );

            let responses = send(
                &mut server,
                "stale-removal",
                RequestType::RemoveHttpFrontend(route("stale_a")),
            );
            assert_eq!(
                responses.iter().map(|r| r.status).collect::<Vec<_>>(),
                vec![expected_status as i32],
                "A gone: {a_is_gone}, answers: {responses:?}"
            );
            assert_eq!(
                http_route(&server, http_address, "reused.test", "/"),
                Some(Some("stale_b".to_owned())),
                "cluster B's route must survive a stale removal naming cluster A (A gone: {a_is_gone})"
            );
        }
    }

    /// TCP and UDP frontends are removed from their listener by address,
    /// whatever cluster owns it. Cluster A frees address X, B takes X, and A
    /// comes back with a frontend on Y. A stale removal of A's frontend on X
    /// then finds A's frontend list but no match in it (`NoChange`, not
    /// `NotFound`), and must still leave B's listener on X alone.
    #[test]
    fn a_stale_tcp_or_udp_frontend_removal_never_unmaps_another_clusters_listener() {
        let cluster = |cluster_id: &str| {
            RequestType::AddCluster(Cluster {
                cluster_id: cluster_id.to_owned(),
                ..Default::default()
            })
        };
        for udp in [false, true] {
            let x = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let y = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let listener = |address: SocketAddress| {
                if udp {
                    RequestType::AddUdpListener(
                        ListenerBuilder::new_udp(address)
                            .to_udp(None)
                            .expect("could not build the test UDP listener config"),
                    )
                } else {
                    RequestType::AddTcpListener(
                        ListenerBuilder::new_tcp(address)
                            .to_tcp(None)
                            .expect("could not build the test TCP listener config"),
                    )
                }
            };
            let front = |cluster_id: &str, address: SocketAddress| {
                if udp {
                    (
                        RequestType::AddUdpFrontend(RequestUdpFrontend {
                            cluster_id: cluster_id.to_owned(),
                            address,
                            ..Default::default()
                        }),
                        RequestType::RemoveUdpFrontend(RequestUdpFrontend {
                            cluster_id: cluster_id.to_owned(),
                            address,
                            ..Default::default()
                        }),
                    )
                } else {
                    (
                        RequestType::AddTcpFrontend(RequestTcpFrontend {
                            cluster_id: cluster_id.to_owned(),
                            address,
                            ..Default::default()
                        }),
                        RequestType::RemoveTcpFrontend(RequestTcpFrontend {
                            cluster_id: cluster_id.to_owned(),
                            address,
                            ..Default::default()
                        }),
                    )
                }
            };
            let owner = |server: &Server| {
                let key = SocketAddr::from(x).into();
                if udp {
                    server.udp.borrow().listener_cluster(&key)
                } else {
                    server.tcp.borrow().listener_cluster(&key)
                }
                .map(|id| id.to_string())
            };

            let mut server = bare_server();
            for (index, request) in [
                listener(x),
                listener(y),
                cluster("stale_a"),
                front("stale_a", x).0,
                RequestType::RemoveCluster("stale_a".to_owned()),
                cluster("stale_b"),
                front("stale_b", x).0,
                cluster("stale_a"),
                front("stale_a", y).0,
            ]
            .into_iter()
            .enumerate()
            {
                for response in send(&mut server, &format!("setup-{index}"), request) {
                    assert_eq!(
                        response.status,
                        ResponseStatus::Ok as i32,
                        "setup must succeed (udp: {udp}): {response:?}"
                    );
                }
            }
            assert_eq!(
                owner(&server).as_deref(),
                Some("stale_b"),
                "premise: cluster B owns the listener on X (udp: {udp})"
            );

            let responses = send(&mut server, "stale-removal", front("stale_a", x).1);
            assert_eq!(
                responses.iter().map(|r| r.status).collect::<Vec<_>>(),
                vec![ResponseStatus::Failure as i32],
                "the stale removal must be refused (udp: {udp}): {responses:?}"
            );
            assert_eq!(
                owner(&server).as_deref(),
                Some("stale_b"),
                "cluster B must keep the listener on X after a stale removal naming A (udp: {udp})"
            );
        }
    }
}

#[cfg(test)]
mod scm_listener_handoff_tests {
    use std::{
        net::{TcpStream as StdTcpStream, UdpSocket as StdUdpSocket},
        os::fd::{AsRawFd, IntoRawFd, RawFd},
    };

    use sozu_command::{config::ListenerBuilder, proto::command::SocketAddress};

    use super::*;
    use crate::{
        Interest, ProxyError,
        socket::{register, server_bind, udp_bind},
        testing::{ServerParts, prebuild_server, provide_port},
    };

    #[test]
    fn replacement_listener_handoff_waits_to_read_its_inherited_queues() {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            client_scm_socket,
            server_scm_socket,
            mut server_config,
            ..
        } = prebuild_server(16, 16384, false).expect("prebuild replacement");
        let (_command, proxy_channel) =
            Channel::generate(1000, 10000).expect("replacement command channel");
        let [http, https, tcp, udp] =
            std::array::from_fn(|_| SocketAddress::new_v4(127, 0, 0, 1, provide_port()));
        let tcp_socket = server_bind(tcp.into(), None).expect("source TCP socket");
        let udp_socket = udp_bind(udp.into(), None).expect("source UDP socket");
        let tcp_client = StdTcpStream::connect(SocketAddr::from(tcp)).expect("queued TCP connect");
        let udp_client = StdUdpSocket::bind("127.0.0.1:0").expect("UDP client");
        udp_client
            .send_to(QUEUED_DATAGRAM, SocketAddr::from(udp))
            .expect("queued datagram");

        let listeners = Listeners {
            tcp: vec![(tcp.into(), tcp_socket.as_raw_fd())],
            udp: vec![(udp.into(), udp_socket.as_raw_fd())],
            ..Listeners::default()
        };
        client_scm_socket
            .send_listeners(&listeners)
            .expect("copy listeners");
        client_scm_socket
            .send_listeners(&Listeners::default())
            .expect("SCM terminator");
        let transfer_id = "replacement-test";
        server_config.listener_scm_batches = Some(true);
        server_config.paused_listener_transfer = Some(transfer_id.to_owned());
        let mut replacement = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            Some(state_with_four_active_listeners(http, https, tcp, udp).produce_initial_state()),
            false,
        )
        .expect("replay replacement state");
        let udp_token = replacement.udp.borrow().listener_session_tokens()[0];
        replacement.ready(udp_token, Ready::READABLE);
        replacement.handle_remaining_readiness();
        let mut contents = [0; 64];
        let queued = udp_socket
            .peek_from(&mut contents)
            .map(|(n, _)| &contents[..n]);
        assert!(
            replacement.admission.accept_queue.is_empty()
                && queued.as_ref().is_ok_and(|bytes| *bytes == QUEUED_DATAGRAM),
            "replacement consumed traffic before authorization: TCP accepted={}, UDP={queued:?}",
            replacement.admission.accept_queue.len()
        );

        let response = replacement.handle_listener_handoff(
            "activate",
            &ListenerHandoff {
                transfer_id: transfer_id.to_owned(),
                batch: None,
                prepare: Some(false),
                resume: Some(true),
            },
        );
        assert!(!response.is_failure(), "{response:?}");
        // No new poll edge or inbound packet is required to read either queue.
        replacement.handle_remaining_readiness();
        let [(_, _, Protocol::TCPListen, _, peer)] =
            replacement.admission.accept_queue.make_contiguous()
        else {
            panic!("expected one inherited TCP connection");
        };
        assert_eq!(*peer, tcp_client.local_addr().expect("TCP client address"));
        assert_eq!(
            udp_socket
                .peek_from(&mut contents)
                .expect_err("UDP queue was drained")
                .kind(),
            std::io::ErrorKind::WouldBlock,
        );
    }

    /// A worker that refuses its initial state owns the sockets it was given, of every
    /// protocol, and closes them. Its process then ends, but the sockets of a runtime
    /// that shares one with others would stay open behind it.
    ///
    /// TO SEE THIS RED: leave one of the two loops out of
    /// `Worker::close_inherited_sockets`.
    #[test]
    fn a_refused_initial_state_closes_the_sockets_that_came_with_it() {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            client_scm_socket,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, false).expect("prebuild replacement");
        let (_command, proxy_channel) =
            Channel::generate(1000, 10000).expect("replacement command channel");
        let addresses: [SocketAddress; 4] =
            std::array::from_fn(|_| SocketAddress::new_v4(127, 0, 0, 1, provide_port()));
        let [http, https, tcp, udp] = addresses;
        // Without `SO_REUSEPORT`: nobody binds these addresses while one copy is open.
        let bind = |address: SocketAddress| std::net::TcpListener::bind(SocketAddr::from(address));
        let bind_udp = || StdUdpSocket::bind(SocketAddr::from(udp));
        let listening = [http, https, tcp].map(|address| bind(address).expect("a free port"));
        let datagrams = bind_udp().expect("a free port");
        let [http_fd, https_fd, tcp_fd] =
            [0, 1, 2].map(|index: usize| listening[index].as_raw_fd());
        client_scm_socket
            .send_listeners(&Listeners {
                http: vec![(http.into(), http_fd)],
                tls: vec![(https.into(), https_fd)],
                tcp: vec![(tcp.into(), tcp_fd)],
                udp: vec![(udp.into(), datagrams.as_raw_fd())],
            })
            .expect("copy listeners");
        drop((listening, datagrams));

        let refused = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            Some(InitialState {
                requests: vec![WorkerRequest {
                    id: "empty-order".to_owned(),
                    content: Request::default(),
                }],
            }),
            false,
        );
        assert!(matches!(
            refused,
            Err(ServerError::InitialStateReplay { .. })
        ));

        for address in [http, https, tcp] {
            assert!(bind(address).is_ok(), "{address:?} is still open");
        }
        assert!(bind_udp().is_ok(), "{udp:?} is still open");
    }

    /// A `ConfigState` holding one ACTIVE listener per protocol, i.e. what the
    /// main process carries into `produce_initial_state` for a worker upgrade.
    fn state_with_four_active_listeners(
        http_address: SocketAddress,
        https_address: SocketAddress,
        tcp_address: SocketAddress,
        udp_address: SocketAddress,
    ) -> ConfigState {
        let mut state = ConfigState::new();
        let adds: Vec<(Request, SocketAddress, ListenerType)> = vec![
            (
                RequestType::AddHttpListener(
                    ListenerBuilder::new_http(http_address)
                        .to_http(None)
                        .expect("could not build the test HTTP listener config"),
                )
                .into(),
                http_address,
                ListenerType::Http,
            ),
            (
                RequestType::AddHttpsListener(
                    ListenerBuilder::new_https(https_address)
                        .to_tls(None)
                        .expect("could not build the test HTTPS listener config"),
                )
                .into(),
                https_address,
                ListenerType::Https,
            ),
            (
                RequestType::AddTcpListener(
                    ListenerBuilder::new_tcp(tcp_address)
                        .to_tcp(None)
                        .expect("could not build the test TCP listener config"),
                )
                .into(),
                tcp_address,
                ListenerType::Tcp,
            ),
            (
                RequestType::AddUdpListener(
                    ListenerBuilder::new_udp(udp_address)
                        .to_udp(None)
                        .expect("could not build the test UDP listener config"),
                )
                .into(),
                udp_address,
                ListenerType::Udp,
            ),
        ];
        for (add, address, proxy) in adds {
            state.dispatch(&add).expect("could not add the listener");
            state
                .dispatch(
                    &RequestType::ActivateListener(ActivateListener {
                        interface: None,
                        address,
                        proxy: proxy.into(),
                        from_scm: false,
                    })
                    .into(),
                )
                .expect("could not mark the listener active");
        }
        state
    }

    /// The SCM table for `label`, so a test can assert on retention per protocol.
    fn inherited_table<'a>(server: &'a Server, label: &str) -> &'a Vec<(ListenerKey, RawFd)> {
        let scm_listeners = server
            .scm_listeners
            .as_ref()
            .expect("scm_listeners must be present");
        match label {
            "HTTP" => &scm_listeners.http,
            "HTTPS" => &scm_listeners.tls,
            "TCP" => &scm_listeners.tcp,
            "UDP" => &scm_listeners.udp,
            other => panic!("unknown protocol label {other}"),
        }
    }

    /// Whether `fd` is still the listening socket bound to `port`.
    ///
    /// Deliberately identity-aware rather than a bare "is it open" check: the
    /// test binary runs its tests in parallel, so a descriptor closed here can
    /// be handed straight back out to an unrelated file opened by another test
    /// and a liveness-only probe would call that "still open". Every port in
    /// these tests comes from `provide_port()` and is therefore unique to one
    /// test, so `getsockname` answering with that exact port is proof the
    /// descriptor is still the same socket.
    fn descriptor_is_socket_on_port(fd: RawFd, port: u16) -> bool {
        let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut length = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        // SAFETY: `getsockname` writes at most `length` bytes into `storage`
        // and updates `length`; both outlive the call. A closed, reused or
        // non-socket descriptor answers -1, which is the answer under test.
        let result = unsafe {
            libc::getsockname(
                fd,
                (&raw mut storage).cast::<libc::sockaddr>(),
                &raw mut length,
            )
        };
        if result != 0 || storage.ss_family != libc::AF_INET as libc::sa_family_t {
            return false;
        }
        // SAFETY: the family check above proves the kernel filled a
        // `sockaddr_in`, which `sockaddr_storage` is aligned and sized for.
        let inet = unsafe { &*(&raw const storage).cast::<libc::sockaddr_in>() };
        u16::from_be(inet.sin_port) == port
    }

    /// The datagram queued on the inherited UDP socket before the hand-off.
    const QUEUED_DATAGRAM: &[u8] = b"queued-before-the-handoff";

    /// A worker that inherits its predecessor's listening sockets must adopt
    /// them, not bind its own and leave the inherited descriptors unused.
    ///
    /// `fork_main_into_worker` (`crates/bin/src/worker.rs`) sends the retiring
    /// worker's descriptors over the SCM socket immediately after the fork,
    /// before the main process sends anything else, and
    /// `ConfigState::produce_initial_state` carries one `ActivateListener` per
    /// active listener. `Server::new` must therefore have received those
    /// descriptors BEFORE it applies the initial state: otherwise every
    /// `ActivateListener` takes the `server_bind` / `udp_bind` branch — which
    /// succeeds only because of `SO_REUSEPORT` — and the inherited descriptor
    /// is dropped unused, discarding the accept backlog (TCP/HTTP/HTTPS) and
    /// the receive buffer (UDP) the hand-off exists to preserve.
    ///
    /// The three TCP-family assertions read `accept_queue`, which
    /// `notify_activate_listener` fills through `Worker::accept` right after a
    /// successful activation; the UDP assertion reads the listener's own
    /// socket, since UDP has no accept path.
    ///
    /// To SEE THIS RED: in `Server::new`, move the `receive_listeners()` block
    /// back below the `if let Some(state) = initial_state` block. All four
    /// assertions fail — each listener binds its own socket, and the queued
    /// connections and datagram stay on the abandoned descriptors.
    ///
    /// The `TCP_NODELAY` assertions guard the backlog drain of
    /// sozu-proxy/sozu#1586. To SEE THEM RED: have
    /// `ListenSockets::open` (`crates/proto/src/listen_socket.rs`) start a socket with
    /// `nodelay_backlog: false`. The listener still gets the flag, but the connection
    /// queued before it did is accepted without it.
    #[test]
    fn inherited_listener_sockets_are_adopted_by_the_initial_activation() {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            client_scm_socket,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, false).expect("could not prebuild a test server");
        let (_command_channel, proxy_channel) =
            Channel::generate(1000, 10000).expect("could not generate a test channel");

        let http_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let https_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let tcp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let udp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());

        // The retiring worker's sockets, bound exactly the way a live worker
        // binds them.
        let http_listener = server_bind(http_address.into(), None)
            .expect("could not bind the inherited HTTP socket");
        let https_listener = server_bind(https_address.into(), None)
            .expect("could not bind the inherited HTTPS socket");
        let tcp_listener =
            server_bind(tcp_address.into(), None).expect("could not bind the inherited TCP socket");
        let udp_socket =
            udp_bind(udp_address.into(), None).expect("could not bind the inherited UDP socket");

        // Queue on each inherited socket exactly what the hand-off exists to
        // preserve: a completed connection in the accept backlog, and a
        // datagram in the receive buffer. The clients stay alive for the whole
        // test so the connections are not closed from under the backlog.
        let http_client = StdTcpStream::connect::<SocketAddr>(http_address.into())
            .expect("could not queue a connection on the inherited HTTP socket");
        let https_client = StdTcpStream::connect::<SocketAddr>(https_address.into())
            .expect("could not queue a connection on the inherited HTTPS socket");
        let tcp_client = StdTcpStream::connect::<SocketAddr>(tcp_address.into())
            .expect("could not queue a connection on the inherited TCP socket");
        let datagram_sender =
            StdUdpSocket::bind("127.0.0.1:0").expect("could not bind the test datagram sender");
        datagram_sender
            .send_to(QUEUED_DATAGRAM, SocketAddr::from(udp_address))
            .expect("could not queue a datagram on the inherited UDP socket");

        // The main process's side of the hand-off: send the descriptors, then
        // close its own copies, exactly as `fork_main_into_worker` does.
        let listeners = Listeners {
            http: vec![(http_address.into(), http_listener.into_raw_fd())],
            tls: vec![(https_address.into(), https_listener.into_raw_fd())],
            tcp: vec![(tcp_address.into(), tcp_listener.into_raw_fd())],
            udp: vec![(udp_address.into(), udp_socket.into_raw_fd())],
        };
        client_scm_socket
            .send_listeners(&listeners)
            .expect("could not send the inherited listeners");
        listeners.close();

        // The state the main process writes for the new worker. Built through
        // `ConfigState` and `produce_initial_state` rather than hand-rolled, so
        // the emission order under test is the real generator's: this breaks if
        // `generate_requests` ever stops pairing each `AddXxxListener` with the
        // `ActivateListener` that follows it.
        let initial_state =
            state_with_four_active_listeners(http_address, https_address, tcp_address, udp_address)
                .produce_initial_state();
        assert_eq!(
            initial_state.requests.len(),
            8,
            "the generator must emit one Add and one Activate per active listener"
        );

        let server = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            Some(initial_state),
            false,
        )
        .expect("could not build the test server");

        let accepted: Vec<Protocol> = server
            .admission
            .accept_queue
            .iter()
            .map(|(_, _, protocol, _, _)| *protocol)
            .collect();
        assert!(
            accepted.contains(&Protocol::HTTPListen),
            "the connection queued on the inherited HTTP socket must survive the hand-off, got {accepted:?}"
        );
        assert!(
            accepted.contains(&Protocol::HTTPSListen),
            "the connection queued on the inherited HTTPS socket must survive the hand-off, got {accepted:?}"
        );
        assert!(
            accepted.contains(&Protocol::TCPListen),
            "the connection queued on the inherited TCP socket must survive the hand-off, got {accepted:?}"
        );

        // What those queued connections are handed to the sessions with. They
        // completed their handshake BEFORE the new worker set `TCP_NODELAY` on
        // the inherited socket, and a socket inherits the flag when its
        // handshake completes, not when it is accepted, so the listener alone
        // cannot have given it to them: the first accept drain after an
        // activation must. And the peer address queued with each one is the
        // one `accept(2)` returned, which is the client's own address.
        for (protocol, client) in [
            (Protocol::HTTPListen, &http_client),
            (Protocol::HTTPSListen, &https_client),
            (Protocol::TCPListen, &tcp_client),
        ] {
            let (sock, _, _, _, peer) = server
                .admission
                .accept_queue
                .iter()
                .find(|(_, _, queued, _, _)| *queued == protocol)
                .expect("the queued connection was asserted above");
            assert_eq!(
                socket2::SockRef::from(sock).tcp_nodelay().ok(),
                Some(true),
                "a {protocol:?} connection queued before the hand-off must carry TCP_NODELAY"
            );
            assert_eq!(
                *peer,
                client.local_addr().expect("the test client has an address"),
                "the {protocol:?} peer address must be the client's"
            );
        }

        let (_, adopted_udp_socket) = server
            .udp
            .borrow_mut()
            .give_back_listeners()
            .pop()
            .expect("the UDP listener must hold a socket after activation");
        let mut buffer = [0u8; 64];
        let received = adopted_udp_socket.recv_from(&mut buffer);
        match received {
            Ok((length, _)) => assert_eq!(
                &buffer[..length],
                QUEUED_DATAGRAM,
                "the datagram queued on the inherited UDP socket must survive the hand-off"
            ),
            Err(error) => panic!(
                "the datagram queued on the inherited UDP socket must survive the hand-off, got {error:?}"
            ),
        }
    }

    /// An `ActivateListener` for a listener that is ALREADY active must dispose
    /// of the inherited descriptor deliberately, not leave it in the table.
    ///
    /// The activation of an active listener changes nothing, so nothing adopts that
    /// descriptor while the listener holds the address — a deactivate plus
    /// reactivate would, which is why `InheritedSocketFate::Refused` documents
    /// the close as a trade rather than an impossibility. Leaving it in the SCM
    /// table is not neutral either: it is the retiring worker's listening
    /// socket, still bound with `SO_REUSEPORT` and registered with no event
    /// loop, which is expected to keep taking a share of new connections that
    /// nothing accepts. Nothing here measures that expectation — the assertion
    /// below checks only that the descriptor is gone from the table and closed.
    ///
    /// Receiving the SCM listeners before the initial state means the ordinary
    /// upgrade no longer reaches this state, so the test constructs it directly.
    ///
    /// To SEE THIS RED: make any arm's `InheritedSocketFate::Refused` branch
    /// return `None` without discarding — that protocol's descriptor stays in the
    /// table and open, and both assertions below fail. This guards the
    /// retain-everything regression; the ORIGINAL defect closed the descriptor
    /// here too, by dropping the wrapper, and is guarded by
    /// `inherited_listener_sockets_are_adopted_by_the_initial_activation`
    /// instead.
    #[test]
    fn a_repeated_activation_closes_the_descriptor_it_cannot_adopt_now() {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");
        let (_command_channel, proxy_channel) =
            Channel::generate(1000, 10000).expect("could not generate a test channel");

        let http_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let https_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let tcp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let udp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());

        // A worker whose four listeners are up on their OWN sockets: the initial
        // state activates them and `scm_listeners` is empty, every ordinary start.
        let initial_state =
            state_with_four_active_listeners(http_address, https_address, tcp_address, udp_address)
                .produce_initial_state();
        let mut server = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            Some(initial_state),
            false,
        )
        .expect("could not build the test server");

        // Now hand that already-active worker a descriptor per address.
        let http_fd = server_bind(http_address.into(), None)
            .expect("could not bind the spare HTTP socket")
            .into_raw_fd();
        let https_fd = server_bind(https_address.into(), None)
            .expect("could not bind the spare HTTPS socket")
            .into_raw_fd();
        let tcp_fd = server_bind(tcp_address.into(), None)
            .expect("could not bind the spare TCP socket")
            .into_raw_fd();
        let udp_fd = udp_bind(udp_address.into(), None)
            .expect("could not bind the spare UDP socket")
            .into_raw_fd();
        {
            let scm_listeners = server
                .scm_listeners
                .as_mut()
                .expect("Server::new must have populated scm_listeners");
            scm_listeners.http.push((http_address.into(), http_fd));
            scm_listeners.tls.push((https_address.into(), https_fd));
            scm_listeners.tcp.push((tcp_address.into(), tcp_fd));
            scm_listeners.udp.push((udp_address.into(), udp_fd));
        }

        for (address, proxy) in [
            (http_address, ListenerType::Http),
            (https_address, ListenerType::Https),
            (tcp_address, ListenerType::Tcp),
            (udp_address, ListenerType::Udp),
        ] {
            let response = server.notify_activate_listener(
                "test-repeat",
                &ActivateListener {
                    interface: None,
                    address,
                    proxy: proxy.into(),
                    from_scm: false,
                },
            );
            assert_eq!(
                response.status,
                ResponseStatus::Ok as i32,
                "a repeated {proxy:?} activation must still answer ok: {response:?}"
            );
        }

        let scm_listeners = server
            .scm_listeners
            .as_ref()
            .expect("scm_listeners must still be present");
        for (label, table, fd, port) in [
            (
                "HTTP",
                &scm_listeners.http,
                http_fd,
                http_address.port as u16,
            ),
            (
                "HTTPS",
                &scm_listeners.tls,
                https_fd,
                https_address.port as u16,
            ),
            ("TCP", &scm_listeners.tcp, tcp_fd, tcp_address.port as u16),
            ("UDP", &scm_listeners.udp, udp_fd, udp_address.port as u16),
        ] {
            assert!(
                !table.iter().any(|(_, entry)| *entry == fd),
                "the inherited {label} descriptor this activation cannot adopt must leave the SCM table"
            );
            assert!(
                !descriptor_is_socket_on_port(fd, port),
                "the inherited {label} descriptor this activation cannot adopt must be closed, \
                 not left bound in the address's SO_REUSEPORT group, where it is expected — \
                 inferred, not measured here — to go on taking a share of new connections"
            );
        }
    }

    /// An inherited descriptor whose address has NO listener yet must stay in
    /// the SCM table, and a later `AddListener` + `ActivateListener` must adopt
    /// it — backlog and all.
    ///
    /// This is a real upgrade shape, not a hypothetical: `Worker::upgrade`
    /// (`crates/testing/e2e/src/sozu/worker.rs`) hands the new worker a state whose listeners
    /// are inactive and sends `generate_activate_requests()` afterwards, and
    /// `UpgradeWorkerTask` (`crates/bin/src/command/upgrade.rs`) scatters those
    /// requests only once `Server::new` has returned. Closing leftovers at the
    /// end of the initial state would destroy exactly this case, which is why
    /// `InheritedSocketFate::Unclaimed` keeps them.
    ///
    /// To SEE THIS RED: make any arm's `InheritedSocketFate::Unclaimed` branch
    /// take the descriptor out of the table like the other two — the first
    /// activation consumes and closes it, so the listener added afterwards binds
    /// its own socket and that protocol's assertions fail.
    #[test]
    fn an_inherited_descriptor_with_no_listener_yet_is_adopted_by_a_later_activation() {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");
        let (_command_channel, proxy_channel) =
            Channel::generate(1000, 10000).expect("could not generate a test channel");

        let http_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let https_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let tcp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let udp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());

        let mut server = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            None,
            false,
        )
        .expect("could not build the test server");

        // Four inherited descriptors and no listener anywhere. The TCP-family
        // ones each carry a completed connection so the adoption can be shown to
        // preserve the backlog, not merely the descriptor.
        let http_listener = server_bind(http_address.into(), None)
            .expect("could not bind the inherited HTTP socket");
        let https_listener = server_bind(https_address.into(), None)
            .expect("could not bind the inherited HTTPS socket");
        let tcp_listener =
            server_bind(tcp_address.into(), None).expect("could not bind the inherited TCP socket");
        let udp_socket =
            udp_bind(udp_address.into(), None).expect("could not bind the inherited UDP socket");
        let _http_client = StdTcpStream::connect::<SocketAddr>(http_address.into())
            .expect("could not queue a connection on the inherited HTTP socket");
        let _https_client = StdTcpStream::connect::<SocketAddr>(https_address.into())
            .expect("could not queue a connection on the inherited HTTPS socket");
        let _tcp_client = StdTcpStream::connect::<SocketAddr>(tcp_address.into())
            .expect("could not queue a connection on the inherited TCP socket");
        let (http_fd, https_fd, tcp_fd, udp_fd) = (
            http_listener.into_raw_fd(),
            https_listener.into_raw_fd(),
            tcp_listener.into_raw_fd(),
            udp_socket.into_raw_fd(),
        );
        {
            let scm_listeners = server
                .scm_listeners
                .as_mut()
                .expect("Server::new must have populated scm_listeners");
            scm_listeners.http.push((http_address.into(), http_fd));
            scm_listeners.tls.push((https_address.into(), https_fd));
            scm_listeners.tcp.push((tcp_address.into(), tcp_fd));
            scm_listeners.udp.push((udp_address.into(), udp_fd));
        }

        let add_requests =
            state_with_four_active_listeners(http_address, https_address, tcp_address, udp_address);
        let cases = [
            ("HTTP", http_address, ListenerType::Http, http_fd),
            ("HTTPS", https_address, ListenerType::Https, https_fd),
            ("TCP", tcp_address, ListenerType::Tcp, tcp_fd),
            ("UDP", udp_address, ListenerType::Udp, udp_fd),
        ];

        // No listener at any of the addresses: every activation fails, and every
        // descriptor must survive it untouched.
        for (label, address, proxy, fd) in cases {
            let response = server.notify_activate_listener(
                "test-early",
                &ActivateListener {
                    interface: None,
                    address,
                    proxy: proxy.into(),
                    from_scm: false,
                },
            );
            assert_ne!(
                response.status,
                ResponseStatus::Ok as i32,
                "activating {label} with no listener must fail: {response:?}"
            );
            assert!(
                inherited_table(&server, label)
                    .iter()
                    .any(|(_, e)| *e == fd),
                "the {label} descriptor must stay in the SCM table while no listener owns \
                 its address"
            );
            assert!(
                descriptor_is_socket_on_port(fd, address.port as u16),
                "the {label} descriptor must stay open while no listener owns its address"
            );
        }

        // The listeners arrive, then their activations: every descriptor is
        // adopted, so nothing is left in the table and nothing was closed unused.
        for request in add_requests.produce_initial_state().requests {
            server.notify_proxys(request);
        }
        for (label, _address, _proxy, fd) in cases {
            assert!(
                !inherited_table(&server, label)
                    .iter()
                    .any(|(_, e)| *e == fd),
                "the retained {label} descriptor must be adopted by the later activation"
            );
        }
        let accepted: Vec<Protocol> = server
            .admission
            .accept_queue
            .iter()
            .map(|(_, _, protocol, _, _)| *protocol)
            .collect();
        for expected in [
            Protocol::HTTPListen,
            Protocol::HTTPSListen,
            Protocol::TCPListen,
        ] {
            assert!(
                accepted.contains(&expected),
                "the connection queued on the retained {expected:?} descriptor must be served \
                 by the later activation, got {accepted:?}"
            );
        }
    }

    /// A socket parked by a failed registration must not be mistaken for a
    /// live, registered one.
    ///
    /// Every consumer of a socket in service takes it for "registered and live":
    /// `give_back_listener` hands it back as an activated socket and answers `Ok`,
    /// `soft_stop` / `hard_stop` deregister it and fold a failure into
    /// `ProxyError::SoftStop` / `HardStop`, `accept` accepts on it. Parking there
    /// made a listener that had simply never come up look activated — and, for a
    /// registration failure that leaves the socket unregistered, made `deregister`
    /// answer `ENOENT` and report a failed shutdown. A parked socket therefore has a
    /// state of its own, `State::Parked` (`crates/proto/src/listen_socket.rs`), or a
    /// field of its own for UDP, `UdpListener::parked_socket`, which nothing but the
    /// next activation takes.
    ///
    /// `give_back_listener` is the assertion that falsifies the mutation:
    /// `ProxyError::UnactivatedListener` keys on no socket being in service,
    /// so parking one as such turns the answer into `Ok`. The stop assertions ride
    /// along to pin the shutdown behaviour, but they cannot redden on this
    /// repro — the EEXIST it uses means the descriptor IS registered (under
    /// another token), so `deregister` succeeds either way.
    ///
    /// To SEE THIS RED: in `ListenSockets::open`, keep the socket of a failed
    /// registration as `State::Serving`, or in `UdpListener::activate` replace
    /// `self.parked_socket = Some(socket)` with `self.socket = Some(socket)` — the
    /// `give_back_listener` assertion of the three TCP protocols, or of UDP, fails.
    #[test]
    fn a_socket_parked_by_a_failed_registration_is_not_mistaken_for_a_live_one() {
        let ServerParts {
            registry,
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");

        let token_for = |protocol: Protocol| {
            let mut manager = sessions.borrow_mut();
            let entry = manager.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(ListenSession { protocol })));
            token
        };
        // A socket whose descriptor is already registered on the same epoll
        // instance, so the activation's own `register` answers EEXIST and parks.
        let pre_registered = |address: SocketAddress| {
            let mut socket = server_bind(address.into(), None)
                .expect("could not bind the test listening socket");
            register(
                &registry,
                &mut socket,
                Token(usize::MAX - 2),
                Interest::READABLE,
            )
            .expect("could not pre-register the test socket");
            socket
        };

        let http_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let mut http_proxy = http::HttpProxy::new(
            registry.try_clone().expect("could not clone the registry"),
            sessions.clone(),
            pool.clone(),
            backends.clone(),
        );
        http_proxy
            .add_listener(
                ListenerBuilder::new_http(http_address)
                    .to_http(None)
                    .expect("could not build the test HTTP listener config"),
                token_for(Protocol::HTTPListen),
            )
            .expect("could not add the test HTTP listener");
        assert!(
            http_proxy
                .activate_listener(&http_address.into(), Some(pre_registered(http_address)))
                .is_err(),
            "the pre-registered descriptor must make the HTTP registration fail"
        );
        assert!(
            matches!(
                http_proxy.give_back_listener(&http_address.into()),
                Err(ProxyError::UnactivatedListener)
            ),
            "an HTTP listener holding only a parked socket must not answer as activated"
        );
        assert!(
            http_proxy.soft_stop().is_ok(),
            "a parked socket must not fail an HTTP soft stop"
        );

        let https_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let mut https_proxy = https::HttpsProxy::new(
            registry.try_clone().expect("could not clone the registry"),
            sessions.clone(),
            pool.clone(),
            backends.clone(),
        );
        https_proxy
            .add_listener(
                ListenerBuilder::new_https(https_address)
                    .to_tls(None)
                    .expect("could not build the test HTTPS listener config"),
                token_for(Protocol::HTTPSListen),
            )
            .expect("could not add the test HTTPS listener");
        assert!(
            https_proxy
                .activate_listener(&https_address.into(), Some(pre_registered(https_address)))
                .is_err(),
            "the pre-registered descriptor must make the HTTPS registration fail"
        );
        assert!(
            matches!(
                https_proxy.give_back_listener(&https_address.into()),
                Err(ProxyError::UnactivatedListener)
            ),
            "an HTTPS listener holding only a parked socket must not answer as activated"
        );
        assert!(
            https_proxy.hard_stop().is_ok(),
            "a parked socket must not fail an HTTPS hard stop"
        );

        let tcp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let mut tcp_proxy = tcp::TcpProxy::new(
            registry.try_clone().expect("could not clone the registry"),
            sessions.clone(),
            pool.clone(),
            backends.clone(),
        );
        tcp_proxy
            .add_listener(
                ListenerBuilder::new_tcp(tcp_address)
                    .to_tcp(None)
                    .expect("could not build the test TCP listener config"),
                token_for(Protocol::TCPListen),
            )
            .expect("could not add the test TCP listener");
        assert!(
            tcp_proxy
                .activate_listener(&tcp_address.into(), Some(pre_registered(tcp_address)))
                .is_err(),
            "the pre-registered descriptor must make the TCP registration fail"
        );
        assert!(
            matches!(
                tcp_proxy.give_back_listener(&tcp_address.into()),
                Err(ProxyError::UnactivatedListener)
            ),
            "a TCP listener holding only a parked socket must not answer as activated"
        );

        let udp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let mut udp_proxy = udp::UdpProxy::new(
            registry.try_clone().expect("could not clone the registry"),
            sessions.clone(),
            pool.clone(),
            backends.clone(),
            16,
            16384,
        );
        udp_proxy
            .add_listener(
                ListenerBuilder::new_udp(udp_address)
                    .to_udp(None)
                    .expect("could not build the test UDP listener config"),
                token_for(Protocol::UDP),
            )
            .expect("could not add the test UDP listener");
        let mut udp_socket =
            udp_bind(udp_address.into(), None).expect("could not bind the test UDP socket");
        register(
            &registry,
            &mut udp_socket,
            Token(usize::MAX - 2),
            Interest::READABLE,
        )
        .expect("could not pre-register the test UDP socket");
        assert!(
            udp_proxy
                .activate_listener(&udp_address.into(), Some(udp_socket))
                .is_err(),
            "the pre-registered descriptor must make the UDP registration fail"
        );
        assert!(
            matches!(
                udp_proxy.give_back_listener(&udp_address.into()),
                Err(ProxyError::UnactivatedListener)
            ),
            "a UDP listener holding only a parked socket must not answer as activated"
        );
    }

    /// A failed mio registration must not close the socket it was handed.
    ///
    /// The activation moves the socket into a local to register it. Propagating a
    /// registration error straight from that local drops it — and closes a
    /// descriptor `Listeners::get_*` has already removed from the SCM table,
    /// which is the sozu#1342 close in a second place. `Registry::register`
    /// answers `EEXIST` for a descriptor already registered on the same epoll
    /// instance, which is what the test arranges and what a `deactivate` whose
    /// `deregister` only logged leaves behind.
    ///
    /// To SEE THIS RED: in `ListenSockets::open` (`crates/proto/src/listen_socket.rs`)
    /// or in `UdpListener::activate`, return the error of the registration with `?`
    /// before the socket is kept — the `?` drops the local and the assertions of the
    /// three TCP protocols, or of UDP, fail.
    #[test]
    fn a_failed_registration_does_not_close_the_socket_it_was_handed() {
        let ServerParts {
            registry,
            sessions,
            pool,
            backends,
            ..
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");

        let token_for = |protocol: Protocol| {
            let mut manager = sessions.borrow_mut();
            let entry = manager.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(ListenSession { protocol })));
            token
        };

        // Hand each proxy a socket whose descriptor is ALREADY registered on the
        // same epoll instance, so the activation's own `register` answers EEXIST.
        let handed_out = |address: SocketAddress| {
            let mut socket = server_bind(address.into(), None)
                .expect("could not bind the test listening socket");
            register(
                &registry,
                &mut socket,
                Token(usize::MAX - 1),
                Interest::READABLE,
            )
            .expect("could not pre-register the test socket");
            let fd = socket.as_raw_fd();
            (socket, fd)
        };

        let http_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let token = token_for(Protocol::HTTPListen);
        let mut http_proxy = http::HttpProxy::new(
            registry.try_clone().expect("could not clone the registry"),
            sessions.clone(),
            pool.clone(),
            backends.clone(),
        );
        http_proxy
            .add_listener(
                ListenerBuilder::new_http(http_address)
                    .to_http(None)
                    .expect("could not build the test HTTP listener config"),
                token,
            )
            .expect("could not add the test HTTP listener");
        let (socket, http_fd) = handed_out(http_address);
        let result = http_proxy.activate_listener(&http_address.into(), Some(socket));
        assert!(
            result.is_err(),
            "the pre-registered descriptor must make the HTTP registration fail"
        );
        assert!(
            descriptor_is_socket_on_port(http_fd, http_address.port as u16),
            "a failed HTTP registration must not close the socket it was handed"
        );

        let tcp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let token = token_for(Protocol::TCPListen);
        let mut tcp_proxy = tcp::TcpProxy::new(
            registry.try_clone().expect("could not clone the registry"),
            sessions.clone(),
            pool.clone(),
            backends.clone(),
        );
        tcp_proxy
            .add_listener(
                ListenerBuilder::new_tcp(tcp_address)
                    .to_tcp(None)
                    .expect("could not build the test TCP listener config"),
                token,
            )
            .expect("could not add the test TCP listener");
        let (socket, tcp_fd) = handed_out(tcp_address);
        let result = tcp_proxy.activate_listener(&tcp_address.into(), Some(socket));
        assert!(
            result.is_err(),
            "the pre-registered descriptor must make the TCP registration fail"
        );
        assert!(
            descriptor_is_socket_on_port(tcp_fd, tcp_address.port as u16),
            "a failed TCP registration must not close the socket it was handed"
        );

        let https_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let token = token_for(Protocol::HTTPSListen);
        let mut https_proxy = https::HttpsProxy::new(
            registry.try_clone().expect("could not clone the registry"),
            sessions.clone(),
            pool.clone(),
            backends.clone(),
        );
        https_proxy
            .add_listener(
                ListenerBuilder::new_https(https_address)
                    .to_tls(None)
                    .expect("could not build the test HTTPS listener config"),
                token,
            )
            .expect("could not add the test HTTPS listener");
        let (socket, https_fd) = handed_out(https_address);
        let result = https_proxy.activate_listener(&https_address.into(), Some(socket));
        assert!(
            result.is_err(),
            "the pre-registered descriptor must make the HTTPS registration fail"
        );
        assert!(
            descriptor_is_socket_on_port(https_fd, https_address.port as u16),
            "a failed HTTPS registration must not close the socket it was handed"
        );

        let udp_address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let token = token_for(Protocol::UDP);
        let mut udp_proxy = udp::UdpProxy::new(
            registry.try_clone().expect("could not clone the registry"),
            sessions.clone(),
            pool.clone(),
            backends.clone(),
            16,
            16384,
        );
        udp_proxy
            .add_listener(
                ListenerBuilder::new_udp(udp_address)
                    .to_udp(None)
                    .expect("could not build the test UDP listener config"),
                token,
            )
            .expect("could not add the test UDP listener");
        let mut socket =
            udp_bind(udp_address.into(), None).expect("could not bind the test UDP socket");
        register(
            &registry,
            &mut socket,
            Token(usize::MAX - 1),
            Interest::READABLE,
        )
        .expect("could not pre-register the test UDP socket");
        let udp_fd = socket.as_raw_fd();
        let result = udp_proxy.activate_listener(&udp_address.into(), Some(socket));
        assert!(
            result.is_err(),
            "the pre-registered descriptor must make the UDP registration fail"
        );
        assert!(
            descriptor_is_socket_on_port(udp_fd, udp_address.port as u16),
            "a failed UDP registration must not close the socket it was handed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{SessionManager, subnet_key};
    use crate::Token;
    use crate::admission::{mask_ipv4, mask_ipv6};
    use slab::Slab;
    use sozu_command::state::ClusterId;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    /// With `max_connections = 1`, the accept gate that `check_limits` closes
    /// at the cap must open again when the one session closes.
    /// `SessionManager::decr` reopens it only below `max_connections * 90 /
    /// 100`, which is `0` for a cap of one: `nb_connections < 0` never holds,
    /// no session is left to close, and the listeners never accept again.
    #[test]
    fn the_accept_gate_reopens_when_the_only_session_of_a_one_connection_cap_closes() {
        let manager = SessionManager::new(Slab::new(), 1, 0, 0, 0, 32, 128);

        manager.borrow_mut().incr();
        assert!(
            !manager.borrow_mut().check_limits(),
            "premise: one session at a cap of one must refuse the next"
        );
        assert!(
            !manager.borrow().can_accept,
            "premise: the refusal must have closed the gate"
        );

        manager.borrow_mut().decr();

        assert_eq!(
            manager.borrow().nb_connections,
            0,
            "premise: the only session is gone"
        );
        assert!(
            manager.borrow().can_accept,
            "no session is left to close and the slab is empty, yet the gate stays closed: the \
             listeners will never accept again"
        );
    }

    /// `SessionManager::reopen_stranded_accept_gate`, run on every turn of the
    /// event loop, reopens a closed gate only when no counted session is left to
    /// reopen it through `decr`. While one is alive the gate stays as it is:
    /// the TCP proxy closes it on buffer-pool exhaustion (`can_accept = false`),
    /// and reopening it on the next turn, with the buffers still held by that
    /// session, would accept the backlog only to refuse each connection.
    ///
    /// To SEE THIS RED: replace the `self.nb_connections == 0` and
    /// `self.max_connections > 0` conditions of `reopen_stranded_accept_gate`
    /// with `self.nb_connections < self.max_connections` — the first assertion
    /// fails with "a gate closed while a counted session is alive is that
    /// session's `decr` to reopen".
    #[test]
    fn a_stranded_gate_reopens_but_one_a_counted_session_can_still_reopen_does_not() {
        let manager = SessionManager::new(Slab::new(), 16, 0, 0, 0, 32, 128);

        manager.borrow_mut().incr();
        manager.borrow_mut().can_accept = false;
        manager.borrow_mut().reopen_stranded_accept_gate();
        assert!(
            !manager.borrow().can_accept,
            "a gate closed while a counted session is alive is that session's `decr` to reopen"
        );

        manager.borrow_mut().decr();
        assert!(
            manager.borrow().can_accept,
            "`decr` must reopen the gate once the count is below the threshold"
        );

        manager.borrow_mut().can_accept = false;
        manager.borrow_mut().reopen_stranded_accept_gate();
        assert!(
            manager.borrow().can_accept,
            "a gate closed with no counted session left must reopen"
        );
    }

    /// A cluster override can drop to `Some(0)` AFTER a session was
    /// tracked under a positive limit: no order clears a counter, only the
    /// end of the session does. The next track for that still-open session
    /// then takes the disabled-limiter early return with its slot already
    /// recorded, which must be an ordinary no-op rather than a panic.
    #[test]
    fn a_cluster_override_dropping_to_zero_after_a_track_is_a_no_op() {
        let manager = SessionManager::new(Slab::with_capacity(8), 8, 0, 0, 0, 24, 56);
        let token = Token(1);
        let cluster = ClusterId::from("api");
        let ip: IpAddr = "203.0.113.9".parse().expect("test address must parse");

        // Tracked under a positive per-cluster override.
        manager
            .borrow_mut()
            .track_cluster_subnet(token, cluster.clone(), ip, Some(5));
        assert!(
            !manager.borrow().subnet_tracking_is_empty(),
            "premise: the positive override must have recorded a slot"
        );

        // The operator upserts the cluster with the cap disabled. The same
        // session opens another stream: the early return must not trip on
        // the slot it legitimately left behind.
        manager
            .borrow_mut()
            .track_cluster_subnet(token, cluster.clone(), ip, Some(0));

        // And the stale slot is still released normally on close.
        manager.borrow_mut().untrack_all_cluster_ip(token);
        assert!(
            manager.borrow().subnet_tracking_is_empty(),
            "teardown must drain the slot even though the cap was disabled in between"
        );
    }

    /// The two ends of the prefix range are the ones that break: a
    /// full-width prefix would shift by the whole word, and a zero prefix
    /// would shift by it from the other side. Both are handled by an
    /// explicit branch, and this pins that neither reaches the shift.
    #[test]
    fn masking_handles_both_shift_overflowing_prefix_bounds() {
        let v4: Ipv4Addr = "203.0.113.45".parse().expect("test address must parse");
        assert_eq!(
            mask_ipv4(v4, 32),
            v4,
            "a /32 must be the address itself, not a wrapped-shift artefact"
        );
        assert_eq!(
            mask_ipv4(v4, 0),
            Ipv4Addr::UNSPECIFIED,
            "a /0 must mask every bit away"
        );

        let v6: Ipv6Addr = "2001:db8:dead:beef::1"
            .parse()
            .expect("test address must parse");
        assert_eq!(
            mask_ipv6(v6, 128),
            v6,
            "a /128 must be the address itself, not a wrapped-shift artefact"
        );
        assert_eq!(
            mask_ipv6(v6, 0),
            Ipv6Addr::UNSPECIFIED,
            "a /0 must mask every bit away"
        );

        // Out-of-range prefixes cannot reach the shift either. Config load
        // rejects them, but the hot path does not rely on that having run.
        assert_eq!(
            mask_ipv4(v4, 33),
            v4,
            "an over-wide IPv4 prefix must clamp to the address, not panic or wrap"
        );
        assert_eq!(
            mask_ipv6(v6, 129),
            v6,
            "an over-wide IPv6 prefix must clamp to the address, not panic or wrap"
        );
    }

    /// The recommended prefixes from sozu-proxy/sozu#1270 — /24 and /56 —
    /// must group the addresses an operator expects them to.
    #[test]
    fn masking_groups_addresses_at_the_recommended_prefixes() {
        let parse_v4 = |s: &str| -> Ipv4Addr { s.parse().expect("test address must parse") };
        assert_eq!(
            mask_ipv4(parse_v4("203.0.113.1"), 24),
            mask_ipv4(parse_v4("203.0.113.254"), 24),
            "two hosts in one /24 must share a subnet key"
        );
        assert_ne!(
            mask_ipv4(parse_v4("203.0.113.1"), 24),
            mask_ipv4(parse_v4("203.0.114.1"), 24),
            "hosts in different /24s must NOT share a subnet key"
        );

        let parse_v6 = |s: &str| -> Ipv6Addr { s.parse().expect("test address must parse") };
        assert_eq!(
            mask_ipv6(parse_v6("2001:db8:abcd:0000::1"), 56),
            mask_ipv6(parse_v6("2001:db8:abcd:00ff::9999"), 56),
            "two addresses in one /56 must share a subnet key"
        );
        assert_ne!(
            mask_ipv6(parse_v6("2001:db8:abcd:0000::1"), 56),
            mask_ipv6(parse_v6("2001:db8:abcd:0100::1"), 56),
            "addresses in different /56s must NOT share a subnet key"
        );

        // The issue's own scenario: a /64 holder taking a fresh address
        // per connection lands in one bucket at /56.
        assert_eq!(
            mask_ipv6(parse_v6("2001:db8:abcd:1234::1"), 56),
            mask_ipv6(parse_v6("2001:db8:abcd:1234:ffff:ffff:ffff:ffff"), 56),
            "every address a /64 holder can mint must collapse to one /56 key — that \
             collapse IS the mitigation for sozu-proxy/sozu#1270"
        );
    }

    /// A dual-stack `[::]` listener hands IPv4 clients back as
    /// `::ffff:a.b.c.d`. Masking those with an IPv6 prefix would collapse
    /// the entire IPv4 internet into one `::/56` bucket, so the mapped
    /// form is canonicalised to IPv4 and charged to the IPv4 prefix.
    #[test]
    fn an_ipv4_mapped_source_is_charged_to_the_ipv4_prefix() {
        let mapped: IpAddr = "::ffff:203.0.113.7".parse().expect("must parse");
        let native: IpAddr = "203.0.113.7".parse().expect("must parse");
        assert_eq!(
            subnet_key(&mapped, 24, 56),
            subnet_key(&native, 24, 56),
            "a mapped IPv4 source must key identically to the same address arriving natively"
        );
        assert!(
            subnet_key(&mapped, 24, 56).is_ipv4(),
            "the key for a mapped source must be an IPv4 key"
        );

        // Negative space: two mapped addresses from DIFFERENT /24s must
        // not collide. Under the bug this guards against, both would mask
        // to `::/56` and share one counter.
        let other: IpAddr = "::ffff:198.51.100.7".parse().expect("must parse");
        assert_ne!(
            subnet_key(&mapped, 24, 56),
            subnet_key(&other, 24, 56),
            "mapped sources from different IPv4 /24s must NOT share a subnet key — if they \
             do, every IPv4 client on a dual-stack listener shares one bucket"
        );

        // A genuine IPv6 source is still keyed as IPv6.
        let genuine: IpAddr = "2001:db8::1".parse().expect("must parse");
        assert!(
            subnet_key(&genuine, 24, 56).is_ipv6(),
            "a genuine IPv6 source must keep an IPv6 subnet key"
        );
    }
}

#[cfg(test)]
mod initial_protected_bootstrap_tests {
    use std::thread;

    use sozu_command::{
        channel::Channel,
        config::ListenerBuilder,
        proto::command::{
            AddCertificate, CertificateAndKey, CountRequests, HeaderMatchKind, HeaderPredicate,
            HealthCheckConfig, HealthCheckHeader, HealthCheckHeaderValue, InitialState,
            LoadBalancingParams, PathRule, ProtectedHealthCheckOrder, ProtectedHealthCheckPhase,
            QueryCertificatesFilters, QueryProtectedHealthCheckSupport, RemoveCertificate,
            RemoveListener, ReplaceHttpFrontend, RequestHttpFrontend, RequestTcpFrontend,
            RequestUdpFrontend, SetProtectedHealthCheck, Status,
        },
        secret::{FingerprintKey, ProtectedHeader, SecretValue, Zeroizing},
    };

    use super::{listener_lifecycle_tests::bare_server, *};
    use crate::{
        L7ListenerHandler,
        protocol::kawa_h1::parser::Method,
        router::NoHeaders,
        testing::{ServerParts, prebuild_server},
    };

    const CLUSTER: &str = "bootstrap-cluster";
    const HEADER: &str = "X-Synthetic-Bootstrap";
    const SECRET: &[u8] = b"synthetic-bootstrap-secret";
    const DEADLINE: Duration = Duration::from_secs(20);

    type Phase = ProtectedHealthCheckPhase;

    fn request(id: &str, request_type: RequestType) -> WorkerRequest {
        WorkerRequest {
            id: id.to_owned(),
            content: request_type.into(),
        }
    }

    fn capability(id: &str) -> WorkerRequest {
        request(
            id,
            RequestType::QueryProtectedHealthCheckSupport(QueryProtectedHealthCheckSupport {}),
        )
    }

    fn status(id: &str) -> WorkerRequest {
        request(id, RequestType::Status(Status {}))
    }

    fn foreign(id: &str) -> WorkerRequest {
        request(id, RequestType::CountRequests(CountRequests {}))
    }

    fn payload(cluster: &str) -> SetProtectedHealthCheck {
        let key = FingerprintKey::from_parts(Zeroizing::new([7u8; 32]), [9u8; 16]);
        let mut carrier = HealthCheckHeaderValue {
            name: HEADER.to_owned(),
            value: SECRET.to_vec(),
        };
        let secret = SecretValue::take_from_ingress(&mut carrier).expect("a valid value");
        let header = ProtectedHeader::new(&key, HEADER.to_owned(), secret);
        SetProtectedHealthCheck {
            cluster_id: cluster.to_owned(),
            config: HealthCheckConfig {
                uri: "/".to_owned(),
                interval: 10,
                timeout: 5,
                healthy_threshold: 3,
                unhealthy_threshold: 3,
                headers: vec![HealthCheckHeader {
                    name: HEADER.to_owned(),
                    fingerprint: header.fingerprint().to_string(),
                }],
                ..Default::default()
            },
            values: vec![HealthCheckHeaderValue {
                name: HEADER.to_owned(),
                value: SECRET.to_vec(),
            }],
        }
    }

    fn order(id: &str, phase: Phase, cluster: &str, version: u64) -> WorkerRequest {
        let prepare = (phase == Phase::ProtectedHealthCheckPrepare).then(|| payload(cluster));
        request(
            id,
            RequestType::ProtectedHealthCheckOrder(ProtectedHealthCheckOrder {
                phase: phase as i32,
                cluster_id: cluster.to_owned(),
                version,
                prepare,
            }),
        )
    }

    fn prepare(id: &str, version: u64) -> WorkerRequest {
        order(id, Phase::ProtectedHealthCheckPrepare, CLUSTER, version)
    }

    fn commit(id: &str, version: u64) -> WorkerRequest {
        order(id, Phase::ProtectedHealthCheckCommit, CLUSTER, version)
    }

    fn release(id: &str, version: u64) -> WorkerRequest {
        order(id, Phase::ProtectedHealthCheckRelease, CLUSTER, version)
    }

    fn abort(id: &str, version: u64) -> WorkerRequest {
        order(id, Phase::ProtectedHealthCheckAbort, CLUSTER, version)
    }

    fn assert_reply(response: &WorkerResponse, phase: Phase, cluster: &str, version: u64) {
        assert_eq!(response.status, ResponseStatus::Ok as i32, "{response:?}");
        let Some(ContentType::ProtectedHealthCheckReply(reply)) = response
            .content
            .as_ref()
            .and_then(|content| content.content_type.as_ref())
        else {
            panic!("the answer must be a typed protected reply: {response:?}");
        };
        assert_eq!(reply.phase, phase as i32);
        assert_eq!(reply.cluster_id, cluster);
        assert_eq!(reply.version, version);
    }

    fn assert_refused(response: &WorkerResponse, id: &str) {
        assert_eq!(response.id, id);
        assert_eq!(
            response.status,
            ResponseStatus::Failure as i32,
            "{response:?}"
        );
        assert!(response.content.is_none(), "{response:?}");
    }

    fn assert_no_secret(responses: &[WorkerResponse]) {
        let shown = format!("{responses:?}");
        assert!(!shown.contains(HEADER), "{shown}");
        assert!(!shown.contains("synthetic-bootstrap-secret"), "{shown}");
    }

    /// Run `Server::new` on this thread against a blocking peer that plays
    /// `script`, one request at a time, and returns every answer. The script
    /// ends with a valid `Status`, the only message that may release the
    /// constructor; a constructor that returned earlier leaves the peer
    /// unanswered and the read deadline reports it.
    fn bootstrap(
        script: Vec<WorkerRequest>,
    ) -> (Server, Rc<RefCell<BackendMap>>, Vec<WorkerResponse>) {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");
        let (mut peer, proxy_channel) =
            Channel::generate(1000, 10000).expect("could not generate a test channel");
        let initial_state = InitialState {
            requests: vec![request(
                "initial",
                RequestType::AddCluster(Cluster {
                    cluster_id: CLUSTER.to_owned(),
                    ..Default::default()
                }),
            )],
        };

        let driver = thread::spawn(move || {
            let mut answers = Vec::with_capacity(script.len());
            for message in script {
                peer.write_message(&message)
                    .map_err(|error| format!("peer write: {error}"))?;
                answers.push(
                    peer.read_message_blocking_timeout(Some(DEADLINE))
                        .map_err(|error| format!("peer read: {error}"))?,
                );
            }
            Ok::<_, String>(answers)
        });

        let held = backends.to_owned();
        let server = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            Some(initial_state),
            true,
        )
        .expect("the constructor must return once the Status arrives");
        let answers = driver
            .join()
            .expect("the peer must not panic")
            .expect("every request must be answered");
        (server, held, answers)
    }

    fn assert_holds_the_values(backends: &Rc<RefCell<BackendMap>>) {
        let backends = backends.borrow();
        let config = backends
            .health_check_configs
            .get(CLUSTER)
            .expect("the commit must have installed the metadata");
        assert_eq!(config.headers.len(), 1);
        assert_eq!(config.headers[0].name, HEADER);
        let set = backends
            .protected_health_check_headers
            .get(CLUSTER)
            .expect("the commit must have installed the values");
        assert_eq!(set.len(), 1);
        assert_eq!(set.headers()[0].name(), HEADER);
        assert_eq!(set.headers()[0].value().expose_secret_bytes(), SECRET);
    }

    fn assert_holds_nothing(backends: &Rc<RefCell<BackendMap>>) {
        let backends = backends.borrow();
        assert!(
            !backends
                .protected_health_check_headers
                .contains_key(CLUSTER)
        );
        assert!(!backends.health_check_configs.contains_key(CLUSTER));
    }

    /// The valid cycle that closes every scenario below.
    fn finish(mut script: Vec<WorkerRequest>, version: u64) -> Vec<WorkerRequest> {
        script.extend([
            prepare("p", version),
            commit("c", version),
            release("r", version),
            status("s"),
        ]);
        script
    }

    #[test]
    fn initial_protected_bootstrap_installs_the_values_before_the_constructor_returns() {
        let (_server, backends, answers) = bootstrap(vec![
            capability("cap"),
            prepare("prep", 1),
            commit("com", 1),
            release("rel", 1),
            status("st"),
        ]);
        assert_reply(&answers[0], Phase::ProtectedHealthCheckCapability, "", 0);
        assert_reply(&answers[1], Phase::ProtectedHealthCheckPrepare, CLUSTER, 1);
        assert_reply(&answers[2], Phase::ProtectedHealthCheckCommit, CLUSTER, 1);
        assert_reply(&answers[3], Phase::ProtectedHealthCheckRelease, CLUSTER, 1);
        assert_eq!(answers[4], WorkerResponse::ok("st"));
        assert_eq!(answers.len(), 5);
        assert_holds_the_values(&backends);
        assert_no_secret(&answers);
    }

    #[test]
    fn initial_protected_bootstrap_still_accepts_a_direct_status() {
        let (_server, backends, answers) = bootstrap(vec![status("st")]);
        assert_eq!(answers, vec![WorkerResponse::ok("st")]);
        assert_holds_nothing(&backends);
    }

    #[test]
    fn initial_protected_bootstrap_refuses_every_out_of_order_request() {
        // each script holds exactly one request named `bad`, which must be
        // refused, and ends with a valid cycle and `Status`
        let cases: Vec<(&str, Vec<WorkerRequest>)> = vec![
            (
                "prepare before the capability",
                finish(vec![prepare("bad", 1), capability("cap")], 1),
            ),
            (
                "commit before the capability",
                finish(vec![commit("bad", 1), capability("cap")], 1),
            ),
            (
                "commit before prepare",
                finish(vec![capability("cap"), commit("bad", 1)], 1),
            ),
            (
                "release before commit",
                finish(vec![capability("cap"), release("bad", 1)], 1),
            ),
            (
                "foreign request after the capability",
                finish(vec![capability("cap"), foreign("bad")], 1),
            ),
            (
                "foreign request before the capability",
                finish(vec![foreign("bad"), capability("cap")], 1),
            ),
            (
                "repeated capability",
                finish(vec![capability("cap"), capability("bad")], 1),
            ),
            (
                "abort without a started cycle",
                finish(vec![capability("cap"), abort("bad", 1)], 1),
            ),
            ("commit of the wrong version", {
                let mut script = vec![capability("cap"), prepare("prep", 1)];
                script.push(commit("bad", 2));
                script.extend([commit("com", 1), release("rel", 1), status("st")]);
                script
            }),
            ("commit of the wrong cluster", {
                let mut script = vec![capability("cap"), prepare("prep", 1)];
                script.push(order(
                    "bad",
                    Phase::ProtectedHealthCheckCommit,
                    "other-cluster",
                    1,
                ));
                script.extend([commit("com", 1), release("rel", 1), status("st")]);
                script
            }),
            ("second prepare while one is staged", {
                let mut script = vec![capability("cap"), prepare("prep", 1)];
                script.push(prepare("bad", 2));
                script.extend([commit("com", 1), release("rel", 1), status("st")]);
                script
            }),
            ("repeated commit", {
                let mut script = vec![capability("cap"), prepare("prep", 1), commit("com", 1)];
                script.push(commit("bad", 1));
                script.extend([release("rel", 1), status("st")]);
                script
            }),
            ("release of the wrong version", {
                let mut script = vec![capability("cap"), prepare("prep", 1), commit("com", 1)];
                script.push(release("bad", 2));
                script.extend([release("rel", 1), status("st")]);
                script
            }),
            ("status while a prepare is outstanding", {
                let mut script = vec![capability("cap"), prepare("prep", 1)];
                script.push(status("bad"));
                script.extend([commit("com", 1), release("rel", 1), status("st")]);
                script
            }),
            ("status while a commit is outstanding", {
                let mut script = vec![capability("cap"), prepare("prep", 1), commit("com", 1)];
                script.push(status("bad"));
                script.extend([release("rel", 1), status("st")]);
                script
            }),
            ("stale prepare after a released cycle", {
                let mut script = vec![
                    capability("cap"),
                    prepare("prep", 2),
                    commit("com", 2),
                    release("rel", 2),
                ];
                script.push(prepare("bad", 1));
                script.push(status("st"));
                script
            }),
        ];
        for (name, script) in cases {
            let refused: Vec<usize> = script
                .iter()
                .enumerate()
                .filter(|(_, message)| message.id == "bad")
                .map(|(index, _)| index)
                .collect();
            assert_eq!(refused.len(), 1, "{name}: exactly one refused request");
            let (_server, backends, answers) = bootstrap(script);
            assert_refused(&answers[refused[0]], "bad");
            assert!(
                answers
                    .iter()
                    .enumerate()
                    .all(|(index, answer)| index == refused[0]
                        || answer.status == ResponseStatus::Ok as i32),
                "{name}: only the refused request fails: {answers:?}"
            );
            assert_holds_the_values(&backends);
            assert_no_secret(&answers);
        }
    }

    #[test]
    fn initial_protected_bootstrap_forwards_a_handler_refusal_and_stays_blocked() {
        let unknown = order(
            "bad",
            Phase::ProtectedHealthCheckPrepare,
            "unknown-cluster",
            1,
        );
        let (_server, backends, answers) = bootstrap(finish(vec![capability("cap"), unknown], 1));
        assert_refused(&answers[1], "bad");
        assert_eq!(
            answers[1].message,
            "the cluster is not known to this worker"
        );
        assert_holds_the_values(&backends);
        assert_no_secret(&answers);
    }

    #[test]
    fn initial_protected_bootstrap_abort_drops_the_staged_change() {
        let (_server, backends, answers) = bootstrap(vec![
            capability("cap"),
            prepare("prep", 1),
            abort("abort", 1),
            status("st"),
        ]);
        assert_reply(&answers[2], Phase::ProtectedHealthCheckAbort, CLUSTER, 1);
        assert_eq!(answers[3], WorkerResponse::ok("st"));
        assert_holds_nothing(&backends);
        assert_no_secret(&answers);
    }

    #[test]
    fn initial_protected_bootstrap_abort_restores_an_applied_change() {
        let (_server, backends, answers) = bootstrap(vec![
            capability("cap"),
            prepare("prep", 1),
            commit("com", 1),
            abort("abort", 1),
            status("st"),
        ]);
        assert_reply(&answers[3], Phase::ProtectedHealthCheckAbort, CLUSTER, 1);
        assert_holds_nothing(&backends);
        assert_no_secret(&answers);
    }

    /// Apply one protected order to a running worker through its request
    /// surface and return its only answer.
    fn run(server: &mut Server, message: WorkerRequest) -> WorkerResponse {
        server.notify_proxys(message);
        let mut answers: Vec<WorkerResponse> = QUEUE.with(|queue| {
            queue
                .borrow_mut()
                .drain(..)
                .filter(|response| response.id != "EVENT")
                .collect()
        });
        assert_eq!(answers.len(), 1, "one answer expected: {answers:?}");
        answers.remove(0)
    }

    /// A worker whose `CLUSTER` has no health check and one backend at
    /// `address`, then the first protected health check of that cluster
    /// prepared and committed: the probes read the new configuration from
    /// here on.
    fn running_worker_with_a_committed_first_check(address: SocketAddr) -> Server {
        let (mut server, _backends, _answers) = bootstrap(vec![capability("cap"), status("st")]);
        assert_holds_nothing(&server.backends);
        let answer = run(
            &mut server,
            request(
                "add-backend",
                RequestType::AddBackend(AddBackend {
                    cluster_id: CLUSTER.to_owned(),
                    backend_id: format!("{CLUSTER}-0"),
                    address: address.into(),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    sticky_id: None,
                    backup: None,
                    unix_path: None,
                    max_connections: None,
                }),
            ),
        );
        assert_eq!(answer.status, ResponseStatus::Ok as i32, "{answer:?}");
        for (message, phase) in [
            (prepare("prep", 1), Phase::ProtectedHealthCheckPrepare),
            (commit("com", 1), Phase::ProtectedHealthCheckCommit),
        ] {
            assert_reply(&run(&mut server, message), phase, CLUSTER, 1);
        }
        assert_eq!(
            server
                .backends
                .borrow()
                .health_check_configs
                .get(CLUSTER)
                .map(|config| config.headers.len()),
            Some(1),
            "test setup: the commit installed the protected health check"
        );
        server
    }

    /// A commit installed a health check on a cluster that had none, a probe
    /// of that configuration marked the backend DOWN, and the change is then
    /// aborted: the cluster is back to having no health check, so nothing
    /// will ever probe the backend again. Removing a health check by any other
    /// path resets the backends it marked DOWN (`RemoveHealthCheck`, an
    /// `AddCluster` without one), and the abort must restore the state that
    /// preceded the commit: every backend healthy.
    ///
    /// The mark is written the way `HealthChecker::record_check_result` writes
    /// it, once the probe's own threshold is reached.
    #[test]
    fn aborting_the_first_protected_health_check_resets_a_backend_its_probes_marked_down() {
        let mut server =
            running_worker_with_a_committed_first_check(SocketAddr::from(([127, 0, 0, 1], 23_100)));
        let backend = server.backends.borrow().backends[CLUSTER].backends[0].to_owned();
        backend.borrow_mut().health.record_failure(1);
        assert!(
            !backend.borrow().health.is_healthy(),
            "test setup: a probe of the committed configuration marked the backend DOWN"
        );

        assert_reply(
            &run(&mut server, abort("abort", 1)),
            Phase::ProtectedHealthCheckAbort,
            CLUSTER,
            1,
        );

        assert_holds_nothing(&server.backends);
        assert!(
            backend.borrow().health.is_healthy(),
            "an aborted first protected health check leaves its cluster without a prober: \
             the backend its probes marked DOWN must be healthy again"
        );
    }

    /// The same abort, for the probe still in flight when it arrives. The
    /// commit and the poll that follows it in the same loop turn launch a probe
    /// carrying the aborted configuration; once the abort has removed that
    /// configuration, the probe's verdict would still be recorded by
    /// `record_check_result`, which never consults the configurations, and
    /// nothing remains to heal a DOWN mark it writes.
    #[test]
    fn aborting_the_first_protected_health_check_drops_its_probes_in_flight() {
        // accepts the probe's connection in the kernel and never answers
        let silent =
            std::net::TcpListener::bind("127.0.0.1:0").expect("could not bind the silent backend");
        let mut server = running_worker_with_a_committed_first_check(
            silent.local_addr().expect("the silent backend's address"),
        );
        let worker = &mut *server;
        worker
            .health_checker
            .poll(&worker.backends, &worker.network, Instant::now());
        assert_eq!(
            server.health_checker.in_flight_len(),
            1,
            "test setup: the loop turn of the commit launched a probe"
        );

        assert_reply(
            &run(&mut server, abort("abort", 1)),
            Phase::ProtectedHealthCheckAbort,
            CLUSTER,
            1,
        );

        assert_holds_nothing(&server.backends);
        assert_eq!(
            server.health_checker.in_flight_len(),
            0,
            "an aborted first protected health check leaves no prober for the cluster: \
             its probes in flight must be dropped"
        );
    }

    #[test]
    fn initial_protected_bootstrap_refuses_a_mismatched_abort_then_completes() {
        let mut script = vec![capability("cap"), prepare("prep", 1)];
        script.push(abort("bad", 9));
        script.extend([abort("abort", 1), prepare("again", 2)]);
        script.extend([commit("com", 2), release("rel", 2), status("st")]);
        let (_server, backends, answers) = bootstrap(script);
        assert_refused(&answers[2], "bad");
        assert_reply(&answers[3], Phase::ProtectedHealthCheckAbort, CLUSTER, 1);
        assert_reply(&answers[6], Phase::ProtectedHealthCheckRelease, CLUSTER, 2);
        assert_holds_the_values(&backends);
        assert_no_secret(&answers);
    }

    #[test]
    fn initial_protected_bootstrap_returns_an_error_when_the_channel_closes() {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");
        let (peer, proxy_channel) =
            Channel::generate(1000, 10000).expect("could not generate a test channel");
        drop(peer);
        let result = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            None,
            true,
        );
        let Err(error) = result else {
            panic!("a closed channel must not release the constructor");
        };
        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn initial_replay_ignores_stale_failure() {
        push_queue(WorkerResponse::error("previous-worker", "stale failure"));

        let (_server, _, answers) = bootstrap(vec![status("st")]);

        assert_eq!(answers, vec![WorkerResponse::ok("st")]);
        assert!(QUEUE.with(|queue| queue.borrow().is_empty()));
    }

    #[test]
    fn failed_initial_dispatch_without_proxy_response_prevents_readiness() {
        let (result, mut peer) = replay_before_status(InitialState {
            requests: vec![WorkerRequest {
                id: "empty-order".to_owned(),
                content: Default::default(),
            }],
        });

        let Err(error) = result else {
            panic!("the worker started despite a failed initial dispatch");
        };
        let ServerError::InitialStateReplay {
            request_id,
            message,
        } = error
        else {
            panic!("expected an initial replay error, got {error}");
        };
        assert_eq!(request_id, "empty-order");
        assert_eq!(message, StateError::EmptyRequest.to_string());
        assert_eq!(
            peer.read_message_blocking_timeout(Some(DEADLINE))
                .expect("the main process is told why"),
            WorkerResponse::error(
                "st",
                format!("could not apply initial request empty-order: {message}")
            )
        );
        assert!(QUEUE.with(|queue| queue.borrow().is_empty()));
    }

    /// What a worker answers when it does not start goes to the log and to `sozu status`:
    /// it says what is wrong, and never the content of the order.
    ///
    /// TO SEE THIS RED: in `Worker::replay_initial_state`, add `{request:?}` of the content
    /// (`request.content.request_type`) or one of its values to the message.
    #[test]
    fn a_refused_initial_state_is_told_without_its_content() {
        const MARK: &str = "do-not-tell";

        let address = SocketAddr::from(([127, 0, 0, 1], 8443)).into();
        let http = || {
            ListenerBuilder::new_http(address)
                .to_http(None)
                .expect("a listener")
        };
        let https = ListenerBuilder::new_https(address)
            .to_tls(None)
            .expect("a listener");
        let tcp = ListenerBuilder::new_tcp(address)
            .to_tcp(None)
            .expect("a listener");
        let frontend = || RequestHttpFrontend {
            cluster_id: Some(MARK.to_owned()),
            address,
            hostname: format!("{MARK}.st"),
            path: PathRule::prefix(format!("/{MARK}")),
            ..Default::default()
        };
        let certificate = |certificate: &str, key: String| {
            RequestType::AddCertificate(AddCertificate {
                address,
                certificate: CertificateAndKey {
                    certificate: certificate.to_owned(),
                    key,
                    ..Default::default()
                },
                expired_at: None,
            })
        };
        let pem = |kind: &str| format!("-----BEGIN {kind}-----\n{MARK}\n-----END {kind}-----\n");
        let good = include_str!("../assets/certificate.pem");

        let mut bad_answer = http();
        bad_answer.answers.insert(MARK.to_owned(), MARK.to_owned());
        let http = RequestType::AddHttpListener(http());
        let https = RequestType::AddHttpsListener(https);
        let cases = [
            vec![RequestType::AddHttpListener(bad_answer)],
            vec![https.to_owned(), certificate(MARK, MARK.to_owned())],
            vec![
                https.to_owned(),
                certificate(&pem("CERTIFICATE"), pem("PRIVATE KEY")),
            ],
            vec![https, certificate(good, pem("PRIVATE KEY"))],
            vec![
                http.to_owned(),
                RequestType::AddHttpFrontend(RequestHttpFrontend {
                    hostname: format!("/{MARK}(/.st"),
                    ..frontend()
                }),
            ],
            vec![
                http.to_owned(),
                RequestType::AddHttpFrontend(RequestHttpFrontend {
                    path: PathRule::regex(format!("{MARK}(")),
                    ..frontend()
                }),
            ],
            vec![
                http,
                RequestType::AddHttpFrontend(RequestHttpFrontend {
                    header_predicates: vec![HeaderPredicate {
                        name: MARK.to_owned(),
                        kind: HeaderMatchKind::Regex.into(),
                        value: Some(format!("{MARK}(")),
                    }],
                    ..frontend()
                }),
            ],
            vec![
                RequestType::AddTcpListener(tcp),
                RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: MARK.to_owned(),
                    address,
                    sni: Some(format!("{MARK}..st")),
                    ..Default::default()
                }),
            ],
        ];
        for (case, orders) in cases.into_iter().enumerate() {
            let requests = (orders.into_iter().enumerate())
                .map(|(index, order)| request(&index.to_string(), order))
                .collect();
            let (result, mut peer) = replay_before_status(InitialState { requests });
            assert!(result.is_err(), "case {case} is refused");
            let told = peer
                .read_message_blocking_timeout(Some(DEADLINE))
                .expect("the main process is told why");
            println!("case {case}: {}", told.message);
            assert!(told.is_failure() && !told.message.is_empty(), "case {case}");
            assert!(!told.message.to_lowercase().contains(MARK), "{told:?}");
        }
    }

    /// A worker that is given no listening socket says so too.
    #[test]
    fn a_worker_without_its_listening_sockets_says_so() {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            client_scm_socket,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, false).expect("a server");
        let (mut peer, proxy_channel) = Channel::generate(1000, 10000).expect("a channel");
        peer.write_message(&status("st")).expect("the order fits");
        // SAFETY: the descriptor is open, and stays so: only the connection ends.
        let is_open = unsafe { libc::shutdown(client_scm_socket.raw_fd(), libc::SHUT_RDWR) };
        assert_eq!(is_open, 0);

        let refused = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            None,
            true,
        );
        assert!(matches!(refused, Err(ServerError::ScmSocket { .. })));
        let told = peer
            .read_message_blocking_timeout(Some(DEADLINE))
            .expect("the main process is told why");
        assert!(told.is_failure());
        let expected = "could not receive listeners from the scm socket";
        assert!(told.message.starts_with(expected), "{told:?}");
    }

    fn replay_before_status(
        initial_state: InitialState,
    ) -> (
        Result<Server, ServerError>,
        Channel<WorkerRequest, WorkerResponse>,
    ) {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");
        let (mut peer, proxy_channel) =
            Channel::generate(1000, 10000).expect("could not generate a test channel");
        peer.write_message(&status("st"))
            .expect("the peer must queue the Status");

        let result = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            Some(initial_state),
            true,
        );
        (result, peer)
    }

    #[test]
    fn failed_initial_listener_activation_prevents_readiness() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("test must reserve a port without SO_REUSEPORT");
        let address = occupied.local_addr().expect("reserved address").into();
        let listener = sozu_command::config::ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("valid HTTP listener config");
        let mut state = ConfigState::new();
        state
            .dispatch(&RequestType::AddHttpListener(listener).into())
            .expect("state must accept the listener");
        state
            .dispatch(
                &RequestType::ActivateListener(ActivateListener {
                    interface: None,
                    address,
                    proxy: ListenerType::Http.into(),
                    from_scm: false,
                })
                .into(),
            )
            .expect("state must mark the listener active");
        let (result, mut peer) = replay_before_status(state.produce_initial_state());
        if let Ok(response) = peer.read_message_blocking_timeout(Some(DEADLINE)) {
            assert_ne!(response.status, ResponseStatus::Ok as i32, "{response:?}");
        }
        let Err(error) = result else {
            panic!("the worker started despite a failed initial listener activation");
        };
        assert!(
            error
                .to_string()
                .contains("Could not activate HTTP listener"),
            "{error}"
        );
    }

    /// A listener of each type at `address`, with what it serves: a frontend of `CLUSTER`,
    /// and a certificate for the HTTPS one.
    fn listeners_with_a_frontend(
        address: SocketAddr,
    ) -> [(ListenerType, RequestType, Vec<RequestType>); 4] {
        let http_frontend = RequestHttpFrontend {
            cluster_id: Some(CLUSTER.to_owned()),
            address: address.into(),
            hostname: "lolcatho.st".to_owned(),
            path: PathRule::prefix("/"),
            ..Default::default()
        };
        let certificate = AddCertificate {
            address: address.into(),
            certificate: CertificateAndKey {
                certificate: include_str!("../assets/certificate.pem").to_owned(),
                key: include_str!("../assets/key.pem").to_owned(),
                ..Default::default()
            },
            expired_at: None,
        };
        let http = ListenerBuilder::new_http(address.into()).to_http(None);
        let https = ListenerBuilder::new_https(address.into()).to_tls(None);
        let tcp = ListenerBuilder::new_tcp(address.into()).to_tcp(None);
        let udp = ListenerBuilder::new_udp(address.into()).to_udp(None);
        [
            (
                ListenerType::Http,
                RequestType::AddHttpListener(http.expect("an HTTP listener")),
                vec![RequestType::AddHttpFrontend(http_frontend.to_owned())],
            ),
            (
                ListenerType::Https,
                RequestType::AddHttpsListener(https.expect("an HTTPS listener")),
                vec![
                    RequestType::AddCertificate(certificate),
                    RequestType::AddHttpsFrontend(http_frontend),
                ],
            ),
            (
                ListenerType::Tcp,
                RequestType::AddTcpListener(tcp.expect("a TCP listener")),
                vec![RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: CLUSTER.to_owned(),
                    address: address.into(),
                    ..Default::default()
                })],
            ),
            (
                ListenerType::Udp,
                RequestType::AddUdpListener(udp.expect("a UDP listener")),
                vec![RequestType::AddUdpFrontend(RequestUdpFrontend {
                    cluster_id: CLUSTER.to_owned(),
                    address: address.into(),
                    ..Default::default()
                })],
            ),
        ]
    }

    /// The cluster that the listener of type `proxy` at `address` gives its clients to.
    fn cluster_served(server: &Server, proxy: ListenerType, address: SocketAddr) -> Option<String> {
        let key = ListenerKey::from(address);
        let route_of = |listener: &dyn L7ListenerHandler| {
            listener
                .frontend_from_request("lolcatho.st", "/", &Method::Get, &NoHeaders)
                .ok()
                .and_then(|route| route.cluster_id)
        };
        let cluster = match proxy {
            ListenerType::Http => {
                let http = server.http.borrow();
                let token = http.listener_token(&key).expect("the HTTP listener");
                let listener = http.get_listener(&token).expect("the HTTP listener");
                route_of(&*listener.borrow())
            }
            ListenerType::Https => {
                let https = server.https.borrow();
                let token = https.listener_token(&key).expect("the HTTPS listener");
                let listener = https.get_listener(&token).expect("the HTTPS listener");
                route_of(&*listener.borrow())
            }
            ListenerType::Tcp => server.tcp.borrow().listener_cluster(&key),
            ListenerType::Udp => server.udp.borrow().listener_cluster(&key),
        };
        cluster.map(|cluster_id| cluster_id.to_string())
    }

    /// The state keeps the frontends and the certificates of a listener that was removed:
    /// they serve again once it is added back. A worker that starts from such a state
    /// holds them the same way, for each type of listener.
    ///
    /// TO SEE THIS RED: in `Worker::notify_proxys_inner`, drop the return for the orders
    /// that `ConfigState::waits_for_its_listener` (`crates/command/src/state.rs`) names.
    /// The worker then refuses its state, as every worker that follows it.
    /// Or empty `retained_frontends` in one of `Worker::notify_add_http_listener`,
    /// `Worker::notify_add_https_listener`, `Worker::notify_add_tcp_listener` and
    /// `Worker::notify_add_udp_listener`: the listener comes back without its frontend.
    #[test]
    fn a_worker_starts_from_a_state_that_lost_a_listener() {
        let address = SocketAddr::from(([127, 0, 0, 1], 8443));
        for (proxy, add_listener, dependants) in listeners_with_a_frontend(address) {
            let mut state = ConfigState::new();
            let cluster = RequestType::AddCluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                ..Default::default()
            });
            let remove_listener = RequestType::RemoveListener(RemoveListener {
                address: address.into(),
                proxy: proxy.into(),
                interface: None,
            });
            let orders = [cluster, add_listener.to_owned()]
                .into_iter()
                .chain(dependants)
                .chain([remove_listener]);
            for order in orders {
                state.dispatch(&order.into()).expect("the state takes it");
            }

            let (result, mut peer) = replay_before_status(state.produce_initial_state());
            let mut server =
                result.unwrap_or_else(|error| panic!("{proxy:?}: no worker starts: {error}"));
            let ready = peer.read_message_blocking_timeout(Some(DEADLINE));
            assert_eq!(ready.expect("an answer"), WorkerResponse::ok("st"));
            assert_eq!(
                server.config_state.produce_initial_state(),
                state.produce_initial_state(),
                "{proxy:?}: the worker holds what the main process holds"
            );

            let is_https = proxy == ListenerType::Https;
            let added = run(&mut server, request("again", add_listener));
            assert_eq!(added, WorkerResponse::ok("again"), "{proxy:?}");
            let query = RequestType::QueryCertificatesFromWorkers(QueryCertificatesFilters {
                domain: None,
                fingerprint: None,
            });
            let Some(ContentType::CertificatesByAddress(served)) =
                run(&mut server, request("certificates", query))
                    .content
                    .and_then(|content| content.content_type)
            else {
                panic!("the worker lists the certificates that it serves");
            };
            let served: usize = served
                .certificates
                .iter()
                .map(|listener| listener.certificate_summaries.len())
                .sum();
            assert_eq!(served, usize::from(is_https), "{proxy:?}");

            assert_eq!(
                cluster_served(&server, proxy, address).as_deref(),
                Some(CLUSTER),
                "{proxy:?}: the listener that is back serves the frontend that was kept"
            );
        }
    }

    /// What waits for a listener that was removed can be removed or replaced meanwhile: the
    /// listener comes back with what the state then holds.
    ///
    /// TO SEE THIS RED: in `Worker::notify_proxys_inner`, drop the return for the orders that
    /// `ConfigState::changes_what_waits_for_its_listener` (`crates/command/src/state.rs`)
    /// names. The worker answers that it found no listener.
    #[test]
    fn what_waits_for_a_removed_listener_can_be_changed() {
        const OTHER: &str = "other";
        let address = SocketAddr::from(([127, 0, 0, 1], 8443));
        for (proxy, add_listener, dependants) in listeners_with_a_frontend(address) {
            let mut server = bare_server();
            let mut give = |order: RequestType| {
                let answer = run(&mut server, request("order", order));
                assert_eq!(answer, WorkerResponse::ok("order"), "{proxy:?}");
            };
            for cluster_id in [CLUSTER, OTHER] {
                give(RequestType::AddCluster(Cluster {
                    cluster_id: cluster_id.to_owned(),
                    ..Default::default()
                }));
            }
            give(add_listener.to_owned());
            dependants.iter().cloned().for_each(&mut give);
            give(RequestType::RemoveListener(RemoveListener {
                address: address.into(),
                proxy: proxy.into(),
                interface: None,
            }));

            let moved = |front: &RequestHttpFrontend| ReplaceHttpFrontend {
                frontend: RequestHttpFrontend {
                    cluster_id: Some(OTHER.to_owned()),
                    ..front.to_owned()
                },
                current_cluster_id: Some(CLUSTER.to_owned()),
            };
            for dependant in &dependants {
                match dependant {
                    RequestType::AddHttpFrontend(front) => {
                        give(RequestType::ReplaceHttpFrontend(moved(front)));
                    }
                    RequestType::AddHttpsFrontend(front) => {
                        give(RequestType::ReplaceHttpsFrontend(moved(front)));
                    }
                    RequestType::AddCertificate(add) => {
                        let fingerprint = add.certificate.fingerprint();
                        give(RequestType::RemoveCertificate(RemoveCertificate {
                            address: add.address,
                            fingerprint: fingerprint.expect("a fingerprint").to_string(),
                        }));
                    }
                    RequestType::AddTcpFrontend(front) => {
                        give(RequestType::RemoveTcpFrontend(front.to_owned()));
                    }
                    RequestType::AddUdpFrontend(front) => {
                        give(RequestType::RemoveUdpFrontend(front.to_owned()));
                    }
                    other => panic!("no order changes {other:?}"),
                }
            }
            give(add_listener);
            let is_moved = matches!(proxy, ListenerType::Http | ListenerType::Https);
            assert_eq!(
                cluster_served(&server, proxy, address).as_deref(),
                is_moved.then_some(OTHER),
                "{proxy:?}"
            );
            assert!(
                server
                    .config_state
                    .certificates
                    .values()
                    .all(|held| held.is_empty())
            );
        }
    }

    /// The HTTP and HTTPS frontends of the test above are moved. Here they are removed, and a
    /// frontend added without its listener is still refused.
    #[test]
    fn a_frontend_that_waits_for_its_listener_can_be_removed() {
        let address = SocketAddr::from(([127, 0, 0, 1], 8443));
        for (proxy, add_listener, dependants) in listeners_with_a_frontend(address) {
            let mut server = bare_server();
            let cluster = RequestType::AddCluster(Cluster {
                cluster_id: CLUSTER.to_owned(),
                ..Default::default()
            });
            let remove_listener = RequestType::RemoveListener(RemoveListener {
                address: address.into(),
                proxy: proxy.into(),
                interface: None,
            });
            let front = dependants.last().expect("a frontend").to_owned();
            let removal = match front.to_owned() {
                RequestType::AddHttpFrontend(front) => RequestType::RemoveHttpFrontend(front),
                RequestType::AddHttpsFrontend(front) => RequestType::RemoveHttpsFrontend(front),
                RequestType::AddTcpFrontend(front) => RequestType::RemoveTcpFrontend(front),
                RequestType::AddUdpFrontend(front) => RequestType::RemoveUdpFrontend(front),
                other => panic!("not a frontend: {other:?}"),
            };
            let orders = [cluster, add_listener.to_owned(), front.to_owned()];
            for order in orders
                .into_iter()
                .chain([remove_listener, removal.to_owned()])
            {
                let answer = run(&mut server, request("order", order));
                assert_eq!(answer, WorkerResponse::ok("order"), "{proxy:?}");
            }

            for refused in [removal, front] {
                let answer = run(&mut server, request("order", refused));
                assert_eq!(
                    answer.status,
                    ResponseStatus::Failure as i32,
                    "{proxy:?}: {answer:?}"
                );
            }
            let answer = run(&mut server, request("order", add_listener));
            assert_eq!(answer, WorkerResponse::ok("order"), "{proxy:?}");
            assert_eq!(cluster_served(&server, proxy, address), None, "{proxy:?}");
        }
    }

    #[test]
    fn initial_status_ack_failure_fails_the_constructor() {
        let ServerParts {
            event_loop,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, true).expect("could not prebuild a test server");
        let (mut peer, proxy_channel) =
            Channel::generate(1000, 10000).expect("could not generate a test channel");
        // the Status is queued, then the peer goes away: the worker reads it
        // but can no longer deliver the ACK
        peer.write_message(&status("st"))
            .expect("the peer must queue the Status");
        drop(peer);
        let result = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            None,
            None,
            server_config,
            None,
            true,
        );
        let Err(error) = result else {
            panic!("a lost final ACK must not release the constructor");
        };
        assert!(
            matches!(error, ServerError::WriteInitialAnswer(_)),
            "{error:?}"
        );
    }
}

/// Connections that hold a worker's slots and pool buffers without sending a
/// byte (sozu-proxy/sozu#1960), driven through the same `Worker::accept` and
/// `Worker::create_sessions` passes the event loop runs. Each test sets
/// `Worker::loop_start` itself to say which sessions were accepted on an
/// earlier turn.
#[cfg(test)]
mod silent_connection_tests {
    use std::{
        cell::Cell,
        collections::HashMap,
        io::{ErrorKind, Read, Write},
        net::{IpAddr, Shutdown, TcpListener as StdTcpListener, TcpStream as StdTcpStream},
    };

    use sozu_command::{
        config::ListenerBuilder,
        proto::command::{
            Header, HeaderPosition, PathRule, RequestHttpFrontend, SocketAddress,
            filtered_metrics::Inner,
        },
    };

    use super::*;
    use crate::{
        admission::{GATE_LOOK_DELAY, oldest_candidates},
        protocol::mux::{hpack::Decoder, parser::FRAME_HEADER_SIZE},
        socket::rustls_read_tests::{TEST_SNI, fresh_pair},
        testing::{ServerParts, prebuild_server, provide_port},
    };

    /// The pool buffers that back two plain HTTP sessions.
    const TWO_SESSIONS: usize = 2 * BUFFERS_PER_SESSION;

    /// The calling thread's value of the counter `name`, 0 when absent.
    /// `METRICS` is thread-local and each test runs on its own thread.
    fn local_count(name: &str) -> i64 {
        crate::metrics::METRICS.with(|metrics| {
            match metrics
                .borrow_mut()
                .dump_local_proxy_metrics()
                .get(name)
                .and_then(|metric| metric.inner.as_ref())
            {
                Some(Inner::Count(count)) => *count,
                _ => 0,
            }
        })
    }

    /// A worker with one activated plain HTTP listener, a pool of
    /// `max_buffers` buffers and a cap of `max_connections`.
    pub(super) fn http_worker(
        max_buffers: usize,
        max_connections: usize,
        evict: bool,
    ) -> (Server, ListenToken, SocketAddr) {
        let ServerParts {
            event_loop,
            registry,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(max_buffers, 16384, true).expect("could not prebuild a test server");
        sessions.borrow_mut().max_connections = max_connections;
        let (_command_channel, proxy_channel) =
            Channel::generate(1000, 10000).expect("could not generate a test channel");

        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listener_config = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("could not build an HttpListenerConfig for the test");
        let listen_token = {
            let mut session_manager = sessions.borrow_mut();
            let entry = session_manager.slab.vacant_entry();
            let token = Token(entry.key());
            entry.insert(Rc::new(RefCell::new(ListenSession {
                protocol: Protocol::HTTPListen,
            })));
            token
        };
        let mut http_proxy =
            http::HttpProxy::new(registry, sessions.clone(), pool.clone(), backends.clone());
        http_proxy
            .add_listener(listener_config, listen_token)
            .expect("could not add the test HTTP listener");
        http_proxy
            .activate_listener(&address.into(), None)
            .expect("could not activate the test HTTP listener");

        let mut server = Server::new(
            event_loop,
            proxy_channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            Some(http_proxy),
            None,
            None,
            server_config,
            None,
            false,
        )
        .expect("could not build the test server");
        server.admission.evict_on_queue_full = evict;
        server.admission.accept_queue_timeout = Duration::from_secs(60);
        (
            server,
            ListenToken(listen_token.0),
            SocketAddr::from(address),
        )
    }

    /// The slab keys of the live HTTP sessions.
    fn http_session_tokens(server: &Server) -> HashSet<usize> {
        server
            .sessions
            .borrow()
            .slab
            .iter()
            .filter(|(_, session)| session.borrow().protocol() == Protocol::HTTP)
            .map(|(key, _)| key)
            .collect()
    }

    /// Connect a client and run the accept and creation passes of the turn
    /// its connection arrives on. Returns the client, and the token of the
    /// session it got when that pass evicted nothing (an evicted session's
    /// slab key is reused at once, so a new key is the new session's only
    /// then).
    fn connect(server: &mut Server, listen: ListenToken, address: SocketAddr) -> StdTcpStream {
        let client = StdTcpStream::connect(address).expect("the test client must connect");
        server.accept(listen, Protocol::HTTPListen);
        server.create_sessions();
        client
    }

    fn connect_new_session(
        server: &mut Server,
        listen: ListenToken,
        address: SocketAddr,
    ) -> (StdTcpStream, Token) {
        let before = http_session_tokens(server);
        let client = connect(server, listen, address);
        let created: Vec<usize> = http_session_tokens(server)
            .difference(&before)
            .copied()
            .collect();
        assert_eq!(created.len(), 1, "the connection must get one new session");
        (client, Token(created[0]))
    }

    /// Start the next event-loop turn: every session accepted so far had a
    /// poll to show its first bytes.
    fn next_turn(server: &mut Server) {
        server.loop_start = Instant::now() + Duration::from_millis(1);
    }

    /// Send the start of a request on `client` and let its session read it:
    /// the session has spoken, and waits for the rest of its headers.
    fn speak(server: &mut Server, client: &mut StdTcpStream, token: Token) {
        client
            .write_all(b"GET /partial HTTP/1.1\r\nHost: localhost\r\n")
            .expect("the test client must write");
        server.ready(token, Ready::READABLE);
        let session = server.sessions.borrow().slab[token.0].clone();
        assert_eq!(
            session.borrow().silent_since(),
            None,
            "precondition: a session that read bytes is not silent"
        );
    }

    /// An HTTP/2 client's preface, with an empty SETTINGS frame.
    const H2_PREFACE: &[u8] =
        b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00";
    /// `GET http://localhost/` on stream 1, in one HEADERS frame.
    const H2_GET: &[u8] = b"\x00\x00\x0e\x01\x05\x00\x00\x00\x01\x82\x86\x84\x41\x09localhost";
    /// A PROXY v2 header: 192.0.2.1:1000 connected to 192.0.2.2:80 over TCP.
    const PROXY_HEADER: &[u8] = b"\r\n\r\n\x00\r\nQUIT\n\x21\x11\x00\x0c\
        \xc0\x00\x02\x01\xc0\x00\x02\x02\x03\xe8\x00\x50";

    /// Whether the worker closed `client`'s connection.
    fn closed_by_the_worker(client: &mut StdTcpStream) -> bool {
        client
            .set_read_timeout(Some(Duration::from_millis(300)))
            .expect("the test client must take a read timeout");
        let mut byte = [0u8; 1];
        match client.read(&mut byte) {
            Ok(0) => true,
            Ok(_) => false,
            Err(error) => !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        }
    }

    /// The pool is the cap the issue hit: a pool of two sessions under a cap
    /// of a hundred refuses the third connection, closes the accept gate and
    /// counts the refusal, as the connection cap does. Before the fix the
    /// refusal went unseen and the gate stayed open.
    ///
    /// To SEE THIS RED, make `SessionManager::has_room_for_a_session` ignore the
    /// buffer pool, as before the fix: the admission pair assertion in
    /// `Admission::next_step` fires on the connection it admits. In a
    /// release build, where that assertion is compiled out, the
    /// `Err(AcceptError::BufferCapacityReached)` arm of
    /// `Admission::session_created` still closes the gate and counts; make it
    /// only end the pass too, as it did, and the gate stays open with nothing
    /// counted.
    #[test]
    fn a_dry_pool_closes_the_accept_gate_and_counts_the_refusal() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let (mut first, first_token) = connect_new_session(&mut server, listen, address);
        let (mut second, second_token) = connect_new_session(&mut server, listen, address);
        speak(&mut server, &mut first, first_token);
        speak(&mut server, &mut second, second_token);
        next_turn(&mut server);
        let capped_before = local_count(names::listener::CONNECTION_CAPPED);

        let mut refused = connect(&mut server, listen, address);

        let sessions = server.sessions.borrow();
        assert_eq!(sessions.nb_connections, 2, "the pool backs two sessions");
        assert!(
            !sessions.can_accept,
            "a dry pool must close the accept gate"
        );
        drop(sessions);
        assert!(
            server.admission.accept_queue.is_empty(),
            "the refused connection must be dropped, not left queued"
        );
        assert_eq!(
            local_count(names::listener::CONNECTION_CAPPED) - capped_before,
            1,
            "the refusal must be counted once"
        );
        assert!(closed_by_the_worker(&mut refused));
        assert!(
            !closed_by_the_worker(&mut first) && !closed_by_the_worker(&mut second),
            "sessions working on a request must not be evicted without evict_on_queue_full"
        );
    }

    /// A silent session accepted on an earlier turn makes room for a new
    /// connection, whatever `evict_on_queue_full` says, the oldest first.
    ///
    /// To SEE THIS RED: make `Admission::make_room_for_a_session` return
    /// `Verdict::Refuse` when `evict_on_queue_full` is off, as before the
    /// fix; the new connection is then refused and both silent ones kept.
    #[test]
    fn the_oldest_silent_session_makes_room_without_the_knob() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let (mut oldest, _) = connect_new_session(&mut server, listen, address);
        next_turn(&mut server);
        let (mut younger, _) = connect_new_session(&mut server, listen, address);
        next_turn(&mut server);
        let evicted_before = local_count(names::sessions::EVICTED);
        let silent_before = local_count(names::sessions::EVICTED_SILENT);
        let capped_before = local_count(names::listener::CONNECTION_CAPPED);

        let mut admitted = connect(&mut server, listen, address);

        assert_eq!(
            server.sessions.borrow().nb_connections,
            2,
            "one silent session out, the new connection in"
        );
        assert!(
            server.admission.accept_queue.is_empty(),
            "the new connection was served"
        );
        assert_eq!(local_count(names::sessions::EVICTED) - evicted_before, 1);
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT) - silent_before,
            1
        );
        assert_eq!(
            local_count(names::listener::CONNECTION_CAPPED),
            capped_before,
            "a connection served after eviction is not a refusal"
        );
        assert!(
            server.sessions.borrow().can_accept,
            "eviction of a silent session must leave the gate open"
        );
        assert!(
            closed_by_the_worker(&mut oldest),
            "the oldest silence goes first"
        );
        assert!(!closed_by_the_worker(&mut younger));
        assert!(!closed_by_the_worker(&mut admitted));
    }

    /// Silent sessions accepted during this turn have not had a poll to show
    /// their first bytes: they are not evicted, and the connection that found
    /// no room waits in the queue for the next turn instead of being dropped.
    #[test]
    fn silent_sessions_of_this_turn_defer_the_connection_to_the_next_turn() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let capped_before = local_count(names::listener::CONNECTION_CAPPED);
        let silent_before = local_count(names::sessions::EVICTED_SILENT);
        // Three connections, one accept pass, one creation pass: a burst.
        let mut clients: Vec<StdTcpStream> = (0..3)
            .map(|_| StdTcpStream::connect(address).expect("the test client must connect"))
            .collect();
        server.accept(listen, Protocol::HTTPListen);
        assert_eq!(
            server.admission.accept_queue.len(),
            3,
            "precondition: one pass queues all three"
        );
        server.create_sessions();

        assert_eq!(server.sessions.borrow().nb_connections, 2);
        assert_eq!(
            server.admission.accept_queue.len(),
            1,
            "the third connection must wait in the queue, not be dropped"
        );
        assert_eq!(
            local_count(names::listener::CONNECTION_CAPPED),
            capped_before
        );
        assert_eq!(local_count(names::sessions::EVICTED_SILENT), silent_before);
        for client in &mut clients {
            assert!(
                !closed_by_the_worker(client),
                "nothing is closed on this turn"
            );
        }

        // Next turn: the two sessions are still silent, one makes room.
        next_turn(&mut server);
        server.create_sessions();
        assert!(
            server.admission.accept_queue.is_empty(),
            "the deferred connection was served"
        );
        assert_eq!(server.sessions.borrow().nb_connections, 2);
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT) - silent_before,
            1
        );
        assert_eq!(
            local_count(names::listener::CONNECTION_CAPPED),
            capped_before
        );
    }

    /// With `evict_on_queue_full`, a silent session still goes before one
    /// that is working on a request, however long ago that one was active.
    #[test]
    fn the_knob_takes_a_silent_session_before_an_active_one() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, true);
        let (mut active, active_token) = connect_new_session(&mut server, listen, address);
        speak(&mut server, &mut active, active_token);
        next_turn(&mut server);
        let (mut silent, _) = connect_new_session(&mut server, listen, address);
        next_turn(&mut server);
        let evicted_before = local_count(names::sessions::EVICTED);
        let silent_before = local_count(names::sessions::EVICTED_SILENT);

        let _admitted = connect(&mut server, listen, address);

        assert_eq!(local_count(names::sessions::EVICTED) - evicted_before, 1);
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT) - silent_before,
            1
        );
        assert!(closed_by_the_worker(&mut silent));
        assert!(!closed_by_the_worker(&mut active));
    }

    /// With `evict_on_queue_full`, an active session is not evicted while a
    /// silent one accepted during this turn is left: the connection waits for
    /// the next turn, which takes the silent one, and that turn comes at once.
    /// The e2e silent flood with the knob caught the race this pins: the
    /// silent sessions admitted in one turn had all been spared, and the
    /// legitimate client, the only session left to take, was evicted with its
    /// request in flight.
    ///
    /// To SEE THIS RED: in `SessionManager::sessions_to_evict`, fill the round with
    /// active sessions whatever `fresh_silent` is.
    #[test]
    fn the_knob_spares_an_active_session_while_a_silent_one_of_this_turn_is_left() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, true);
        let (mut active, active_token) = connect_new_session(&mut server, listen, address);
        speak(&mut server, &mut active, active_token);
        let evicted_before = local_count(names::sessions::EVICTED);
        let silent_before = local_count(names::sessions::EVICTED_SILENT);
        let capped_before = local_count(names::listener::CONNECTION_CAPPED);
        // A turn starting now, not `next_turn`'s instant ahead, which would
        // count the burst below as accepted before it. Of that burst of two,
        // one takes the last pool slot and stays silent, the other finds no
        // room on the same turn.
        server.loop_start = Instant::now();
        let mut burst: Vec<StdTcpStream> = (0..2)
            .map(|_| StdTcpStream::connect(address).expect("the test client must connect"))
            .collect();
        server.accept(listen, Protocol::HTTPListen);
        assert_eq!(
            server.admission.accept_queue.len(),
            2,
            "precondition: one pass"
        );
        server.create_sessions();

        assert_eq!(server.sessions.borrow().nb_connections, 2);
        assert_eq!(
            server.admission.accept_queue.len(),
            1,
            "the connection with no room must wait for the next turn"
        );
        assert_eq!(local_count(names::sessions::EVICTED), evicted_before);
        assert_eq!(
            local_count(names::listener::CONNECTION_CAPPED),
            capped_before
        );
        assert!(
            !closed_by_the_worker(&mut active),
            "the active session must not pay for a silent one of this turn"
        );
        assert_eq!(
            server.reset_loop_time_and_get_timeout(),
            Some(Duration::ZERO),
            "a deferral must not wait a poll_timeout for the next turn"
        );

        next_turn(&mut server);
        server.create_sessions();

        assert!(
            server.admission.accept_queue.is_empty(),
            "the deferred connection was served"
        );
        assert!(!server.admission.deferred);
        assert_eq!(server.sessions.borrow().nb_connections, 2);
        assert_eq!(local_count(names::sessions::EVICTED) - evicted_before, 1);
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT) - silent_before,
            1
        );
        assert!(!closed_by_the_worker(&mut active));
        assert_eq!(
            burst
                .iter_mut()
                .map(closed_by_the_worker)
                .filter(|&closed| closed)
                .count(),
            1,
            "the silent session of the burst made room for the other"
        );
    }

    /// With `evict_on_queue_full` and no silent session, the least recently
    /// active session makes room when the pool runs out, as it did at the
    /// connection cap; before the fix the knob never fired on the pool.
    #[test]
    fn the_knob_evicts_an_active_session_when_the_pool_runs_out() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, true);
        let (mut first, first_token) = connect_new_session(&mut server, listen, address);
        let (mut second, second_token) = connect_new_session(&mut server, listen, address);
        speak(&mut server, &mut first, first_token);
        speak(&mut server, &mut second, second_token);
        next_turn(&mut server);
        let evicted_before = local_count(names::sessions::EVICTED);
        let silent_before = local_count(names::sessions::EVICTED_SILENT);
        let capped_before = local_count(names::listener::CONNECTION_CAPPED);

        let _admitted = connect(&mut server, listen, address);

        assert_eq!(server.sessions.borrow().nb_connections, 2);
        assert_eq!(local_count(names::sessions::EVICTED) - evicted_before, 1);
        assert_eq!(local_count(names::sessions::EVICTED_SILENT), silent_before);
        assert_eq!(
            local_count(names::listener::CONNECTION_CAPPED),
            capped_before
        );
        assert!(
            closed_by_the_worker(&mut first),
            "the least recently active session goes"
        );
        assert!(!closed_by_the_worker(&mut second));
    }

    /// With `evict_on_queue_full`, the client a full worker accepted last is
    /// not closed for the next one: it was accepted a moment ago, and the
    /// sessions that have spoken can make the room. It was the only silent
    /// session, so each newcomer closed the one before it, and most of the new
    /// clients of an overloaded worker never had the time to send their request.
    ///
    /// To SEE THIS RED: have `Admission::make_room_for_a_session` spare no
    /// newcomer (`0` for `SessionManager::newcomers_spared`).
    #[test]
    fn the_knob_gives_a_new_client_the_time_to_speak() {
        // A worker of ten sessions spares one newcomer.
        let (mut server, listen, address) = http_worker(10 * BUFFERS_PER_SESSION, 100, true);
        let mut active: Vec<StdTcpStream> = (0..10)
            .map(|_| {
                let (mut client, token) = connect_new_session(&mut server, listen, address);
                speak(&mut server, &mut client, token);
                client
            })
            .collect();
        next_turn(&mut server);
        let evicted_before = local_count(names::sessions::EVICTED);
        let silent_before = local_count(names::sessions::EVICTED_SILENT);

        let (mut newcomer, token) = {
            let client = connect(&mut server, listen, address);
            let sessions = server.sessions.borrow();
            let (key, session) = sessions
                .slab
                .iter()
                .find(|(_, session)| session.borrow().silent_since().is_some())
                .expect("the new client has a session, the only silent one");
            // The next turn starts one millisecond after it was accepted.
            let accepted_at = session.borrow().silent_since();
            let token = Token(key);
            drop(sessions);
            server.loop_start = accepted_at.expect("it is silent") + Duration::from_millis(1);
            (client, token)
        };
        let _next = connect(&mut server, listen, address);

        assert_eq!(local_count(names::sessions::EVICTED) - evicted_before, 2);
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT),
            silent_before,
            "the new client had one millisecond to speak"
        );
        assert!(!closed_by_the_worker(&mut newcomer));
        speak(&mut server, &mut newcomer, token);
        assert!(
            active[..2].iter_mut().all(closed_by_the_worker),
            "the least recently active sessions made room"
        );
        assert!(!closed_by_the_worker(&mut active[2]));
    }

    /// The connection cap, not only the pool: silent sessions at
    /// `max_connections` make room too, and the gate `check_limits` closed is
    /// reopened, so later connections are taken from the listener's backlog
    /// instead of waiting for 10% of the sessions to close on their own.
    #[test]
    fn silent_sessions_at_the_connection_cap_make_room_and_reopen_the_gate() {
        let (mut server, listen, address) = http_worker(8 * BUFFERS_PER_SESSION, 2, false);
        let (mut oldest, _) = connect_new_session(&mut server, listen, address);
        next_turn(&mut server);
        let (_younger, _) = connect_new_session(&mut server, listen, address);
        next_turn(&mut server);
        let silent_before = local_count(names::sessions::EVICTED_SILENT);

        let _admitted = connect(&mut server, listen, address);

        let sessions = server.sessions.borrow();
        assert_eq!(sessions.nb_connections, 2, "the cap still holds");
        assert!(sessions.can_accept, "the gate must be open again");
        drop(sessions);
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT) - silent_before,
            1
        );
        assert!(closed_by_the_worker(&mut oldest));
    }

    /// No eviction during a soft stop, silent sessions included.
    #[test]
    fn nothing_is_evicted_while_shutting_down() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, true);
        let (mut first, _) = connect_new_session(&mut server, listen, address);
        let (mut second, _) = connect_new_session(&mut server, listen, address);
        next_turn(&mut server);
        server.shutting_down = Some("test".to_owned());
        let evicted_before = local_count(names::sessions::EVICTED);
        let capped_before = local_count(names::listener::CONNECTION_CAPPED);

        let _refused = connect(&mut server, listen, address);

        assert_eq!(local_count(names::sessions::EVICTED), evicted_before);
        assert_eq!(
            local_count(names::listener::CONNECTION_CAPPED) - capped_before,
            1
        );
        assert!(!closed_by_the_worker(&mut first) && !closed_by_the_worker(&mut second));
    }

    /// Add to `server` a second activated HTTP listener built by `configure`.
    fn add_http_listener(
        server: &mut Server,
        configure: impl FnOnce(&mut ListenerBuilder),
    ) -> (ListenToken, SocketAddr) {
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let mut builder = ListenerBuilder::new_http(address);
        configure(&mut builder);
        let config = builder
            .to_http(None)
            .expect("could not build an HttpListenerConfig for the test");
        let listen_token = Token(
            server
                .sessions
                .borrow_mut()
                .slab
                .insert(Rc::new(RefCell::new(ListenSession {
                    protocol: Protocol::HTTPListen,
                }))),
        );
        let mut http = server.http.borrow_mut();
        http.add_listener(config, listen_token)
            .expect("could not add the test HTTP listener");
        http.activate_listener(&address.into(), None)
            .expect("could not activate the test HTTP listener");
        (ListenToken(listen_token.0), SocketAddr::from(address))
    }

    /// Three clients of one accept pass on a worker of two sessions: the last
    /// two to connect get them, and the first is deferred to the next turn,
    /// which closes the accept gate. Returns the deferred client, then the
    /// others with the tokens of their sessions.
    fn a_burst_that_closes_the_gate(
        server: &mut Server,
        listen: ListenToken,
        address: SocketAddr,
    ) -> (StdTcpStream, [(StdTcpStream, Token); 2]) {
        // A turn starting now, not `next_turn`'s instant ahead, which would
        // count the burst as accepted before it.
        server.loop_start = Instant::now();
        let connect = || StdTcpStream::connect(address).expect("the test client must connect");
        let (deferred, second, first) = (connect(), connect(), connect());
        server.accept(listen, Protocol::HTTPListen);
        server.create_sessions();
        assert!(
            server.admission.deferred && !server.sessions.borrow().can_accept,
            "precondition: the third connection was deferred, and the gate closed"
        );
        let mut tokens: Vec<usize> = http_session_tokens(server).into_iter().collect();
        tokens.sort_unstable();
        assert_eq!(tokens.len(), 2, "precondition: two sessions");
        (
            deferred,
            [(first, Token(tokens[0])), (second, Token(tokens[1]))],
        )
    }

    /// Whether the worker took `client` out of the kernel backlog and gave it a
    /// session, when it is the last to have connected.
    fn is_served(server: &Server, client: &mut StdTcpStream) -> bool {
        server.admission.accept_ready.is_empty()
            && server.admission.accept_queue.is_empty()
            && !closed_by_the_worker(client)
    }

    /// Run the end of the next event-loop turn.
    fn finish_a_turn(server: &mut Server) {
        next_turn(server);
        server.handle_remaining_readiness();
        server.create_sessions();
    }

    /// Connect a client, and run the turn that sees its listener readable, as
    /// the event loop does: behind a closed gate the listener is parked.
    fn arrive(server: &mut Server, listen: ListenToken, address: SocketAddr) -> StdTcpStream {
        let client = StdTcpStream::connect(address).expect("the test client must connect");
        next_turn(server);
        server.ready(Token(listen.0), Ready::READABLE);
        server.handle_remaining_readiness();
        server.create_sessions();
        client
    }

    /// Silent sessions that hold no pool buffer, older than those that do, do
    /// not shield them: a TLS handshake or an awaited PROXY header takes no
    /// buffer, so closing such a session gives a dry pool nothing.
    ///
    /// To SEE THIS RED: in `SessionManager::sessions_to_evict`, let every session count
    /// when the pool is what is short; the awaited PROXY header is closed, and
    /// the new connection is refused all the same.
    #[test]
    fn silent_sessions_without_buffers_do_not_shield_those_that_hold_the_pool() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let (proxy_listen, proxy_address) = add_http_listener(&mut server, |listener| {
            listener.with_expect_proxy(true);
        });
        let (mut shield, _) = connect_new_session(&mut server, proxy_listen, proxy_address);
        next_turn(&mut server);
        let (mut oldest, _) = connect_new_session(&mut server, listen, address);
        next_turn(&mut server);
        let (mut younger, _) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");
        let silent_before = local_count(names::sessions::EVICTED_SILENT);
        let capped_before = local_count(names::listener::CONNECTION_CAPPED);

        let mut admitted = arrive(&mut server, listen, address);

        assert!(
            !closed_by_the_worker(&mut admitted),
            "a silent session that holds two buffers must make room"
        );
        assert_eq!(
            local_count(names::listener::CONNECTION_CAPPED),
            capped_before
        );
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT) - silent_before,
            1
        );
        assert!(closed_by_the_worker(&mut oldest));
        assert!(!closed_by_the_worker(&mut younger));
        assert!(
            !closed_by_the_worker(&mut shield),
            "a session is not closed for nothing"
        );
        assert!(server.sessions.borrow().can_accept);
    }

    /// A deferral closes the accept gate, and the deferred connection may then
    /// find room without an eviction, because a session ended meanwhile. The
    /// gate must not stay closed over a worker that silent sessions fill: the
    /// next client is served, at once.
    ///
    /// To SEE THIS RED: drop the `look_behind_the_gate` call from
    /// `Worker::handle_remaining_readiness`; the client stays in the kernel
    /// backlog until both silent sessions have timed out.
    #[test]
    fn a_gate_closed_by_a_deferral_reopens_for_the_next_client() {
        let (mut server, listen, address) = http_worker(4 * TWO_SESSIONS, 2, false);
        let (mut deferred, [(_ended, ended), (mut oldest, _)]) =
            a_burst_that_closes_the_gate(&mut server, listen, address);
        server.shut_down_sessions_by_frontend_tokens(HashSet::from([ended]));
        finish_a_turn(&mut server);
        assert!(
            is_served(&server, &mut deferred) && !closed_by_the_worker(&mut oldest),
            "precondition: the deferred connection took the room that came back"
        );
        assert!(!server.sessions.borrow().can_accept, "precondition");
        let silent_before = local_count(names::sessions::EVICTED_SILENT);

        let mut client = arrive(&mut server, listen, address);

        assert!(is_served(&server, &mut client));
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT) - silent_before,
            1
        );
        assert!(
            closed_by_the_worker(&mut oldest) && !closed_by_the_worker(&mut deferred),
            "the oldest silence makes room"
        );
        assert!(server.sessions.borrow().can_accept);
    }

    /// With `evict_on_queue_full`, a full worker keeps serving new clients
    /// after a deferral too. Its silent sessions have usually spoken by the
    /// next turn, so what the deferred connection evicts is an active session,
    /// and that alone reopened nothing.
    #[test]
    fn with_the_knob_a_gate_closed_by_a_deferral_reopens_for_the_next_client() {
        let (mut server, listen, address) = http_worker(4 * TWO_SESSIONS, 2, true);
        let (mut deferred, mut others) = a_burst_that_closes_the_gate(&mut server, listen, address);
        for (client, token) in &mut others {
            speak(&mut server, client, *token);
        }
        let evicted_before = local_count(names::sessions::EVICTED);
        let silent_before = local_count(names::sessions::EVICTED_SILENT);
        finish_a_turn(&mut server);
        assert!(is_served(&server, &mut deferred));
        assert_eq!(local_count(names::sessions::EVICTED) - evicted_before, 1);
        // The slab hands back the key that the eviction freed.
        speak(&mut server, &mut deferred, others[0].1);

        let mut client = arrive(&mut server, listen, address);

        assert!(is_served(&server, &mut client));
        assert_eq!(local_count(names::sessions::EVICTED) - evicted_before, 2);
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT),
            silent_before,
            "precondition: every session evicted had spoken"
        );
        assert!(server.sessions.borrow().can_accept);
    }

    /// While a client waits behind the gate of a worker full of sessions it may
    /// not close, the gate stays closed, and the worker looks again every
    /// `GATE_LOOK_DELAY` without an event: the loop neither spins nor sleeps
    /// past the next look.
    #[test]
    fn a_look_that_finds_nothing_to_close_is_repeated_after_a_pause() {
        let (mut server, listen, address) = http_worker(4 * TWO_SESSIONS, 2, false);
        let (mut first, first_token) = connect_new_session(&mut server, listen, address);
        let (mut second, second_token) = connect_new_session(&mut server, listen, address);
        speak(&mut server, &mut first, first_token);
        speak(&mut server, &mut second, second_token);
        next_turn(&mut server);
        let _refused = connect(&mut server, listen, address);
        assert!(!server.sessions.borrow().can_accept, "precondition");
        assert_eq!(
            server.reset_loop_time_and_get_timeout(),
            server.poll_timeout,
            "nobody waits, so nothing is due before the poll timeout"
        );

        let before = Instant::now();
        let mut client = arrive(&mut server, listen, address);

        assert_eq!(server.sessions.borrow().nb_connections, 2);
        assert!(!server.sessions.borrow().can_accept);
        let next_look = server
            .admission
            .gate_look_at
            .expect("the look found nothing");
        assert!(next_look >= before + GATE_LOOK_DELAY, "a pause is due");
        assert!(
            server
                .reset_loop_time_and_get_timeout()
                .is_some_and(|timeout| timeout <= GATE_LOOK_DELAY),
            "the loop must wake up for the next look"
        );

        // Until then, the client that waits neither has the sessions looked at
        // again nor keeps the loop awake.
        let far_look = Instant::now() + Duration::from_secs(3600);
        server.admission.gate_look_at = Some(far_look);
        finish_a_turn(&mut server);
        assert_eq!(server.admission.gate_look_at, Some(far_look));
        assert_eq!(
            server.reset_loop_time_and_get_timeout(),
            server.poll_timeout
        );

        // The pause has elapsed, and a session may now be closed.
        server.admission.gate_look_at = Some(Instant::now());
        server.admission.evict_on_queue_full = true;
        finish_a_turn(&mut server);
        assert!(is_served(&server, &mut client));
        assert!(server.sessions.borrow().can_accept);
        assert_eq!(server.admission.gate_look_at, None);
    }

    /// Nothing is evicted during a soft stop, and paused listeners accept
    /// nothing: the clients behind the gate must not keep the loop awake.
    #[test]
    fn who_waits_behind_the_gate_does_not_wake_a_stopping_or_paused_worker() {
        let (mut server, listen, address) = http_worker(4 * TWO_SESSIONS, 2, false);
        let _burst = a_burst_that_closes_the_gate(&mut server, listen, address);
        server.admission.accept_queue.clear();
        server.admission.deferred = false;
        server.admission.accept_ready.insert(listen);
        assert_eq!(
            server.reset_loop_time_and_get_timeout(),
            Some(Duration::ZERO),
            "precondition: a look is due"
        );

        server.paused_listener_transfer = Some("test".to_owned());
        assert_eq!(
            server.reset_loop_time_and_get_timeout(),
            server.poll_timeout
        );
        server.paused_listener_transfer = None;

        server.shutting_down = Some("test".to_owned());
        assert!(
            server
                .reset_loop_time_and_get_timeout()
                .is_some_and(|timeout| !timeout.is_zero()),
            "a stopping worker has its own tick"
        );
        server.handle_remaining_readiness();
        assert!(!server.sessions.borrow().can_accept);
    }

    /// The slab can be further over its gate than one session covers, since
    /// backend connections take slots without asking. Silent
    /// sessions are then closed until there is room, and none is when closing
    /// them all would not do.
    #[test]
    fn a_slab_over_its_gate_is_emptied_as_far_as_needed_or_not_at_all() {
        /// Take slab slots, as backend connections do, until `slots` are charged.
        fn fill_the_slab(server: &Server, slots: usize) {
            let mut sessions = server.sessions.borrow_mut();
            while sessions.session_slots() < slots {
                sessions.slab.insert(Rc::new(RefCell::new(ListenSession {
                    protocol: Protocol::UDPListen,
                })));
            }
        }

        let (mut server, listen, address) = http_worker(8 * TWO_SESSIONS, 5, false);
        let gate = server.sessions.borrow().accept_slab_threshold();
        let mut silent: Vec<StdTcpStream> = (0..3)
            .map(|_| connect_new_session(&mut server, listen, address).0)
            .collect();
        fill_the_slab(&server, gate + 2);
        let silent_before = local_count(names::sessions::EVICTED_SILENT);
        let capped_before = local_count(names::listener::CONNECTION_CAPPED);

        let mut admitted = arrive(&mut server, listen, address);

        assert!(!closed_by_the_worker(&mut admitted));
        assert!(silent.iter_mut().all(closed_by_the_worker));
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT) - silent_before,
            3
        );
        assert_eq!(
            local_count(names::listener::CONNECTION_CAPPED),
            capped_before
        );

        // Two slots over the gate, and one session to close.
        fill_the_slab(&server, gate + 1);
        let mut refused = arrive(&mut server, listen, address);

        assert!(closed_by_the_worker(&mut refused));
        assert!(
            !closed_by_the_worker(&mut admitted),
            "a session must not be closed when that makes no room"
        );
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT) - silent_before,
            3
        );
        assert_eq!(
            local_count(names::listener::CONNECTION_CAPPED) - capped_before,
            1
        );
    }

    /// `ProxySession::pool_buffers` is what the pool gets back when the session
    /// closes, at each stage of an HTTP session.
    #[test]
    fn a_session_tells_the_buffers_that_closing_it_gives_back() {
        fn close_and_count(server: &Server, token: Token) -> usize {
            let told = server.sessions.borrow().slab[token.0]
                .borrow()
                .pool_buffers();
            let available = server.pool.borrow().available();
            server.shut_down_sessions_by_frontend_tokens(HashSet::from([token]));
            assert_eq!(
                server.pool.borrow().available() - available,
                told,
                "the session told {told} buffers"
            );
            told
        }

        let (mut server, listen, address) = http_worker(8 * TWO_SESSIONS, 100, false);
        let (_http, token) = connect_new_session(&mut server, listen, address);
        assert_eq!(close_and_count(&server, token), BUFFERS_PER_SESSION);
        let (mut http, token) = connect_new_session(&mut server, listen, address);
        speak(&mut server, &mut http, token);
        assert_eq!(close_and_count(&server, token), BUFFERS_PER_SESSION);

        let (proxy_listen, proxy_address) = add_http_listener(&mut server, |listener| {
            listener.with_expect_proxy(true);
        });
        let (_header, token) = connect_new_session(&mut server, proxy_listen, proxy_address);
        assert_eq!(close_and_count(&server, token), 0);

        let (h2c_listen, h2c_address) = add_http_listener(&mut server, |listener| {
            listener.with_h2c_prior_knowledge(true);
        });
        let (_preface, token) = connect_new_session(&mut server, h2c_listen, h2c_address);
        assert_eq!(close_and_count(&server, token), 0);
        // The connection's own buffer, before any stream.
        let (mut h2, token) = connect_new_session(&mut server, h2c_listen, h2c_address);
        h2.write_all(H2_PREFACE)
            .expect("the test client must write");
        server.ready(token, Ready::READABLE);
        assert_eq!(close_and_count(&server, token), 1);
        // And two for each stream slot.
        let (mut h2, token) = connect_new_session(&mut server, h2c_listen, h2c_address);
        h2.write_all(H2_PREFACE)
            .expect("the test client must write");
        h2.write_all(H2_GET).expect("the test client must write");
        server.ready(token, Ready::READABLE);
        assert_eq!(close_and_count(&server, token), 1 + BUFFERS_PER_SESSION);
    }

    /// Deliver the first bytes of these sessions' clients in one poll, as the
    /// event loop does.
    fn deliver_together(server: &mut Server, tokens: &[Token]) {
        next_turn(server);
        for token in tokens {
            server.ready(*token, Ready::READABLE);
        }
        server.run_starved_sessions();
    }

    /// The buffers the session at `token` holds, `None` once it has closed.
    fn buffers_of(server: &Server, token: Token) -> Option<usize> {
        let sessions = server.sessions.borrow();
        let session = sessions.slab.get(token.0)?;
        Some(session.borrow().pool_buffers())
    }

    /// A client admitted while the pool had room for it gets its buffers when it
    /// needs them, although silent connections took the whole pool meanwhile. A
    /// PROXY header stands for a TLS handshake here: neither holds a buffer, and
    /// both sessions take theirs when that stage ends.
    ///
    /// To SEE THIS RED: in `Worker::ready`, never hold a session back; the
    /// client is closed when it has sent its header.
    #[test]
    fn a_client_admitted_without_buffers_gets_those_of_silent_sessions() {
        let (mut server, listen, address) = http_worker(3 * BUFFERS_PER_SESSION, 100, false);
        let (proxy_listen, proxy_address) = add_http_listener(&mut server, |listener| {
            listener.with_expect_proxy(true);
        });
        let (mut client, token) = connect_new_session(&mut server, proxy_listen, proxy_address);
        let mut silent: Vec<StdTcpStream> = (0..3)
            .map(|_| {
                next_turn(&mut server);
                connect_new_session(&mut server, listen, address).0
            })
            .collect();
        assert_eq!(server.pool.borrow().available(), 0, "precondition");
        let silent_before = local_count(names::sessions::EVICTED_SILENT);

        client
            .write_all(PROXY_HEADER)
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);

        assert_eq!(buffers_of(&server, token), Some(BUFFERS_PER_SESSION));
        assert!(!closed_by_the_worker(&mut client));
        assert_eq!(
            local_count(names::sessions::EVICTED_SILENT) - silent_before,
            2
        );
        assert!(
            !closed_by_the_worker(&mut silent[2]),
            "the pool had the buffers of a request before the third was needed"
        );
    }

    /// A session whose first bytes came with the same poll has spoken, whatever
    /// the order of the events, and is not closed for a silence that is over.
    #[test]
    fn a_first_byte_of_the_same_poll_saves_a_session_from_eviction() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let (proxy_listen, proxy_address) = add_http_listener(&mut server, |listener| {
            listener.with_expect_proxy(true);
        });
        let (mut client, token) = connect_new_session(&mut server, proxy_listen, proxy_address);
        next_turn(&mut server);
        let (mut speaking, speaking_token) = connect_new_session(&mut server, listen, address);
        next_turn(&mut server);
        let (mut silent, _) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        client
            .write_all(PROXY_HEADER)
            .expect("the test client must write");
        speaking
            .write_all(b"GET /partial HTTP/1.1\r\nHost: localhost\r\n")
            .expect("the test client must write");
        deliver_together(&mut server, &[token, speaking_token]);

        assert_eq!(buffers_of(&server, token), Some(BUFFERS_PER_SESSION));
        assert!(
            !closed_by_the_worker(&mut speaking),
            "the older session, whose request came with this poll, must stay"
        );
        assert!(closed_by_the_worker(&mut silent));
    }

    /// An HTTP/2 connection takes two buffers for each stream. Silent
    /// connections that hold the pool must not have its streams refused.
    #[test]
    fn a_stream_of_an_open_connection_gets_the_buffers_of_silent_sessions() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS + 1, 100, false);
        let (h2c_listen, h2c_address) = add_http_listener(&mut server, |listener| {
            listener.with_h2c_prior_knowledge(true);
        });
        let (mut client, token) = connect_new_session(&mut server, h2c_listen, h2c_address);
        client
            .write_all(H2_PREFACE)
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        assert_eq!(buffers_of(&server, token), Some(1), "precondition");
        let _silent: Vec<StdTcpStream> = (0..2)
            .map(|_| connect_new_session(&mut server, listen, address).0)
            .collect();
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        client
            .write_all(H2_GET)
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);

        assert_eq!(
            buffers_of(&server, token),
            Some(1 + BUFFERS_PER_SESSION),
            "the stream must have been opened"
        );
    }

    /// Route the requests for `localhost` of the listener at `address` to one
    /// backend that speaks HTTP/2, and return its socket.
    fn add_http2_backend(server: &mut Server, address: SocketAddr) -> StdTcpListener {
        let cluster = Cluster {
            cluster_id: "http2".to_owned(),
            http2: Some(true),
            ..Default::default()
        };
        let frontend = RequestHttpFrontend {
            address: address.into(),
            hostname: "localhost".to_owned(),
            ..Default::default()
        };
        add_backend(server, cluster, frontend)
    }

    /// Route every request of `frontend` to one backend of `cluster`, and return
    /// its socket.
    fn add_backend(
        server: &mut Server,
        cluster: Cluster,
        frontend: RequestHttpFrontend,
    ) -> StdTcpListener {
        let backend = StdTcpListener::bind("127.0.0.1:0").expect("could not bind the test backend");
        let backend_address = backend
            .local_addr()
            .expect("the test backend must have a local address");
        let cluster_id = cluster.cluster_id.clone();
        for request in [
            RequestType::AddCluster(cluster),
            RequestType::AddHttpFrontend(RequestHttpFrontend {
                cluster_id: Some(cluster_id.clone()),
                path: PathRule::prefix("/"),
                ..frontend
            }),
            RequestType::AddBackend(AddBackend {
                backend_id: format!("{cluster_id}-0"),
                cluster_id,
                address: backend_address.into(),
                ..Default::default()
            }),
        ] {
            server.notify_proxys(WorkerRequest {
                id: "test-add-backend".to_owned(),
                content: request.into(),
            });
        }
        backend
    }

    /// The connection to an HTTP/2 backend takes a buffer of its own. An
    /// HTTP/1.1 client's request must not be answered 503 because silent
    /// connections hold them all.
    #[test]
    fn a_request_for_an_http2_backend_gets_a_buffer_of_silent_sessions() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let _backend = add_http2_backend(&mut server, address);
        let (mut client, token) = connect_new_session(&mut server, listen, address);
        next_turn(&mut server);
        let (mut silent, _) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);

        assert_eq!(
            buffers_of(&server, token),
            Some(BUFFERS_PER_SESSION + 1),
            "the session must be connected to its backend"
        );
        assert!(closed_by_the_worker(&mut silent));
    }

    /// Run the sessions that yielded, as the worker does behind the next poll.
    /// The answer is how many there were.
    fn resume_yielded(server: &mut Server) -> usize {
        next_turn(server);
        let yielded = std::mem::take(&mut server.yielded_sessions);
        let count = yielded.len();
        server.resume_yielded_sessions(yielded);
        count
    }

    /// The backend of `first.test`, and its end of the connections that the worker opened
    /// to it. A request goes over one that another client left at rest, if there is one.
    struct FirstBackend {
        listener: StdTcpListener,
        connections: RefCell<HashMap<Token, StdTcpStream>>,
    }

    impl FirstBackend {
        /// Its end of the connection that the worker holds at `token`.
        fn connection(&self, token: Token) -> StdTcpStream {
            let mut connections = self.connections.borrow_mut();
            self.listener.set_nonblocking(true).expect("a socket");
            // The worker may have had another one at `token`.
            if let Ok((new, _)) = self.listener.accept() {
                new.set_nonblocking(false).expect("a socket");
                // What it writes does not wait for the worker to acknowledge the last piece.
                new.set_nodelay(true).expect("a socket");
                connections.insert(token, new);
            }
            let connection = connections.get(&token).expect("the worker must connect");
            connection.try_clone().expect("a socket")
        }
    }

    /// Route the requests for `first.test` to a backend that speaks HTTP/1.1.
    fn add_first_backend(server: &mut Server, address: SocketAddr) -> FirstBackend {
        let cluster = Cluster {
            cluster_id: "http1".to_owned(),
            ..Default::default()
        };
        let frontend = RequestHttpFrontend {
            address: address.into(),
            hostname: "first.test".to_owned(),
            ..Default::default()
        };
        FirstBackend {
            listener: add_backend(server, cluster, frontend),
            connections: RefCell::default(),
        }
    }

    /// Let `backend` take the request of the session at `token`, and answer it.
    /// The caller tells the worker what the socket of the backend has then.
    fn respond(server: &mut Server, token: Token, backend: &FirstBackend) -> (StdTcpStream, Token) {
        let backend_token = backend_of(server, token);
        let mut backend = backend.connection(backend_token);
        server.ready(backend_token, Ready::WRITABLE);
        let mut request = [0; 1024];
        let read = backend
            .read(&mut request)
            .expect("the test backend must read");
        assert!(request[..read].ends_with(b"\r\n\r\n"), "precondition");
        backend
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .expect("the test backend must write");
        (backend, backend_token)
    }

    /// Serve one request of a client at `first.test`. Both the client and the
    /// backend keep their connections.
    fn serve_at_first(
        server: &mut Server,
        client: &mut StdTcpStream,
        token: Token,
        backend: &FirstBackend,
    ) -> (StdTcpStream, Token) {
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: first.test\r\n\r\n")
            .expect("the test client must write");
        deliver_together(server, &[token]);
        let (backend, backend_token) = respond(server, token, backend);
        server.ready(backend_token, Ready::READABLE);
        let mut answer = [0; 1024];
        let read = client.read(&mut answer).expect("the test client must read");
        assert!(answer[..read].starts_with(b"HTTP/1.1 200 "), "precondition");
        let at_rest = server.sessions.borrow().slab[backend_token.0]
            .borrow()
            .protocol();
        assert_eq!(at_rest, Protocol::IdleBackends, "precondition");
        (backend, backend_token)
    }

    /// How many times the header `name` is in the requests that an HTTP/2 backend
    /// `received`. They are decoded, since the second one takes a single byte.
    fn count_header(received: &[u8], name: &str) -> usize {
        const HEADERS: u8 = 1;

        let mut decoder = Decoder::new();
        let mut count = 0;
        let mut frames = received
            .strip_prefix(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
            .expect("the worker must send the preface of HTTP/2");
        while !frames.is_empty() {
            let (head, rest) = frames.split_at(FRAME_HEADER_SIZE);
            let length = u32::from_be_bytes([0, head[0], head[1], head[2]]);
            let (payload, rest) = rest.split_at(length as usize);
            if head[3] == HEADERS {
                decoder
                    .decode_with_cb(payload, |key, _| {
                        count += usize::from(*key == *name.as_bytes())
                    })
                    .expect("the worker must send a header block that decodes");
            }
            frames = rest;
        }
        count
    }

    /// A client keeps its connection, and Sōzu the one to the backend that served
    /// it. Its next request goes to another cluster, over HTTP/2. It must not be
    /// answered 503 because silent connections hold every buffer.
    ///
    /// That cluster allows one attempt, which the wait for a buffer does not spend,
    /// and its frontend adds a header, which the backend must receive once.
    ///
    /// To SEE THIS RED: in `Mux::ready_inner`, let no request wait for a buffer
    /// (`room_was_made` always true): the session does not yield, and the answer is
    /// a 503. Keep the attempt counted there, and it is one too, on the next turn.
    /// In `Router::plan_connect`, tell a request that was routed by its attempts
    /// alone, and the backend receives the header twice.
    #[test]
    fn a_request_for_another_backend_gets_a_buffer_of_silent_sessions() {
        const H2_SETTINGS: &[u8] = b"\x00\x00\x00\x04\x00\x00\x00\x00\x00";
        const ADDED: &str = "x-added";

        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let first = add_first_backend(&mut server, address);
        let second = add_backend(
            &mut server,
            Cluster {
                cluster_id: "http2".to_owned(),
                http2: Some(true),
                max_connection_attempts: Some(1),
                ..Default::default()
            },
            RequestHttpFrontend {
                address: address.into(),
                hostname: "localhost".to_owned(),
                headers: vec![Header {
                    position: HeaderPosition::Request as i32,
                    key: ADDED.to_owned(),
                    val: "by the frontend".to_owned(),
                }],
                ..Default::default()
            },
        );
        let (mut client, token) = connect_new_session(&mut server, listen, address);
        let (_kept, first_token) = serve_at_first(&mut server, &mut client, token, &first);
        let (mut silent, _) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        assert_eq!(
            resume_yielded(&mut server),
            1,
            "the request must wait for the worker to make room"
        );

        assert!(closed_by_the_worker(&mut silent));
        assert_eq!(
            buffers_of(&server, token),
            Some(BUFFERS_PER_SESSION + 1),
            "the session must be connected to the other backend"
        );
        let (mut second, _) = second.accept().expect("the worker must connect");
        let second_token = server
            .sessions
            .borrow()
            .slab
            .iter()
            .filter(|(_, session)| session.borrow().frontend_token() == token)
            .map(|(key, _)| Token(key))
            .find(|key| ![token, first_token].contains(key))
            .expect("the session must be connected to its backend");
        second
            .write_all(H2_SETTINGS)
            .expect("the test backend must write");
        server.ready(second_token, Ready::READABLE | Ready::WRITABLE);
        let mut received = [0; 1024];
        let read = second
            .read(&mut received)
            .expect("the test backend must read");
        let added = count_header(&received[..read], ADDED);
        assert_eq!(added, 1, "the request was routed {added} times");
    }

    /// A client sends two requests at once. The second is looked at in the pass
    /// that sends the response to the first, for an event of a backend: nothing
    /// told the worker beforehand that a request would need a buffer.
    ///
    /// To SEE THIS RED: as for
    /// [`a_request_for_another_backend_gets_a_buffer_of_silent_sessions`].
    #[test]
    fn a_request_behind_another_one_gets_a_buffer_of_silent_sessions() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let first = add_first_backend(&mut server, address);
        let _second = add_http2_backend(&mut server, address);
        let (mut client, token) = connect_new_session(&mut server, listen, address);
        client
            .write_all(
                b"GET / HTTP/1.1\r\nHost: first.test\r\n\r\n\
                  GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        let (_kept, first_token) = respond(&mut server, token, &first);
        let (mut silent, _) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        next_turn(&mut server);
        server.ready(first_token, Ready::READABLE);
        assert!(server.starved_sessions.is_empty(), "precondition");
        assert_eq!(
            resume_yielded(&mut server),
            1,
            "the request must wait for the worker to make room"
        );

        assert!(closed_by_the_worker(&mut silent));
        assert_eq!(
            buffers_of(&server, token),
            Some(BUFFERS_PER_SESSION + 1),
            "the session must be connected to its second backend"
        );
    }

    /// Three streams of one HTTP/2 client go to three clusters, over HTTP/2. Each
    /// finds a buffer for the connection to its backend, for as long as silent
    /// sessions hold some: room is made again for the one that finds none
    /// behind the others.
    ///
    /// To SEE THIS RED: in `Mux::ready_inner`, do not forget that room was made
    /// (`room_was_made`) once a request found its buffer: the third stream is
    /// answered 503.
    #[test]
    fn each_stream_of_a_client_gets_a_buffer_of_silent_sessions_for_its_backend() {
        const HOSTS: [&str; 3] = ["a.test", "b.test", "c.test"];
        let streams = HOSTS.len() * BUFFERS_PER_SESSION;
        let (mut server, listen, address) = http_worker(1 + streams + TWO_SESSIONS, 100, false);
        let (h2c_listen, h2c_address) = add_http_listener(&mut server, |listener| {
            listener.with_h2c_prior_knowledge(true);
        });
        let _backends = HOSTS.map(|host| {
            let cluster = Cluster {
                cluster_id: host.to_owned(),
                http2: Some(true),
                ..Default::default()
            };
            let frontend = RequestHttpFrontend {
                address: h2c_address.into(),
                hostname: host.to_owned(),
                ..Default::default()
            };
            add_backend(&mut server, cluster, frontend)
        });
        let mut silent: Vec<StdTcpStream> = (0..2)
            .map(|_| connect_new_session(&mut server, listen, address).0)
            .collect();
        let (mut client, token) = connect_new_session(&mut server, h2c_listen, h2c_address);
        let mut requests = H2_PREFACE.to_vec();
        for (host, stream) in HOSTS.into_iter().zip([1, 3, 5]) {
            requests.extend(b"\x00\x00\x0b\x01\x05\x00\x00\x00");
            requests.push(stream);
            requests.extend(b"\x82\x86\x84\x41\x06");
            requests.extend(host.as_bytes());
        }
        client
            .write_all(&requests)
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        assert_eq!(
            (buffers_of(&server, token), server.pool.borrow().available()),
            (Some(1 + streams), 0),
            "precondition: the streams take the last buffers"
        );

        for closed in 1..=2 {
            assert_eq!(resume_yielded(&mut server), 1, "a stream must wait");
            let gone = silent
                .iter_mut()
                .filter_map(|client| closed_by_the_worker(client).then_some(()));
            assert_eq!(gone.count(), closed, "one silent session makes room");
        }

        assert_eq!(resume_yielded(&mut server), 0);
        assert_eq!(
            buffers_of(&server, token),
            Some(1 + streams + HOSTS.len()),
            "each stream must be connected to its backend"
        );
    }

    /// A request that needs a buffer is answered 503 when nobody has one to give:
    /// on the next turn, and the session then waits for its client as any other.
    ///
    /// To SEE THIS RED: in `Mux::ready_inner`, forget that the request waited
    /// (`room_was_made` always false): the session yields without end.
    #[test]
    fn a_request_waits_once_for_a_buffer_that_no_silent_session_holds() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let first = add_first_backend(&mut server, address);
        let _second = add_http2_backend(&mut server, address);
        let (mut client, token) = connect_new_session(&mut server, listen, address);
        let _kept = serve_at_first(&mut server, &mut client, token, &first);
        let (mut active, active_token) = connect_new_session(&mut server, listen, address);
        speak(&mut server, &mut active, active_token);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        assert_eq!(resume_yielded(&mut server), 1, "the request must wait");

        assert_eq!(resume_yielded(&mut server), 0, "it must wait only once");
        let mut answer = [0; 64];
        let read = client.read(&mut answer).expect("the test client must read");
        assert!(
            answer[..read].starts_with(b"HTTP/1.1 503 "),
            "{:?}",
            String::from_utf8_lossy(&answer[..read])
        );
        assert!(!closed_by_the_worker(&mut active));
    }

    /// The worker is told to stop while a request waits for a buffer. It closes the
    /// silent sessions for that, and the request, which it owes an answer, finds a
    /// buffer.
    ///
    /// To SEE THIS RED: in `Mux::shutting_down_inner`, let a request in
    /// `StreamState::Link` hold an HTTP/2 session only: the client of this one is
    /// closed without an answer.
    #[test]
    fn a_stop_does_not_cut_a_request_that_waits_for_a_buffer() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let first = add_first_backend(&mut server, address);
        let _second = add_http2_backend(&mut server, address);
        let (mut client, token) = connect_new_session(&mut server, listen, address);
        let _kept = serve_at_first(&mut server, &mut client, token, &first);
        let (mut silent, _) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        assert!(!closed_by_the_worker(&mut silent), "precondition");

        // The worker heard the silent one, which had said nothing.
        server.heard = turn::Heard::as_of(clock::now());
        server.shutting_down = Some("test-soft-stop".to_owned());
        server.shut_down_sessions();

        assert!(closed_by_the_worker(&mut silent));
        assert_eq!(resume_yielded(&mut server), 1, "the request must wait");
        assert_eq!(
            buffers_of(&server, token),
            Some(BUFFERS_PER_SESSION + 1),
            "the session must be connected to its second backend"
        );
    }

    /// Patch the listener at `address` with this `drain_timeout_seconds`.
    fn set_drain(server: &mut Server, address: SocketAddr, seconds: Option<u32>) {
        server.notify_proxys(WorkerRequest {
            id: "drain".to_owned(),
            content: RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
                address: address.into(),
                drain_timeout_seconds: seconds,
                ..Default::default()
            })
            .into(),
        });
    }

    /// `count` clients served once on a new worker, whose pool has `free` more buffers and
    /// whose listener leaves them `seconds` when it stops. `before_last` connects others
    /// while the pool still admits them. The worker is then told to stop, and makes its
    /// first pass.
    struct Stopped<T> {
        server: Server,
        idle: Vec<(StdTcpStream, Token)>,
        others: T,
        _backend: (FirstBackend, Vec<(StdTcpStream, Token)>),
    }

    fn stopped_with_idle_clients<T>(
        count: usize,
        free: usize,
        seconds: Option<u32>,
        before_last: impl FnOnce(&mut Server, ListenToken, SocketAddr) -> T,
    ) -> Stopped<T> {
        let buffers = count * BUFFERS_PER_SESSION + free;
        let (mut server, listen, address) = http_worker(buffers, 100, false);
        set_drain(&mut server, address, seconds);
        let backend = add_first_backend(&mut server, address);
        let mut kept = Vec::new();
        let mut serve = |server: &mut Server| {
            let (mut client, token) = connect_new_session(server, listen, address);
            kept.push(serve_at_first(server, &mut client, token, &backend));
            (client, token)
        };
        let mut idle: Vec<_> = (1..count).map(|_| serve(&mut server)).collect();
        let others = before_last(&mut server, listen, address);
        idle.push(serve(&mut server));
        server.shutting_down = Some("test-soft-stop".to_owned());
        assert!(!server.shut_down_sessions(), "precondition: someone stays");
        Stopped {
            server,
            idle,
            others,
            _backend: (backend, kept),
        }
    }

    /// Connect a client, and let the worker hear the `start` of what it sends first.
    fn connect_and_send(
        server: &mut Server,
        listen: ListenToken,
        address: SocketAddr,
        start: &[u8],
    ) -> (StdTcpStream, Token) {
        let (mut client, token) = connect_new_session(server, listen, address);
        client.write_all(start).expect("the test client must write");
        deliver_together(server, &[token]);
        (client, token)
    }

    /// How many of these clients still have their session.
    fn still_open(server: &Server, clients: &[(StdTcpStream, Token)]) -> usize {
        let sessions = server.sessions.borrow();
        // A slab key that is free again can be that of a connection to a backend, or that
        // of a later session: the client read its end then.
        let is_open = |(client, token): &&(StdTcpStream, Token)| {
            let session = sessions.slab.get(token.0);
            client.set_nonblocking(true).expect("a socket");
            let has_ended = matches!(client.peek(&mut [0]), Ok(0));
            client.set_nonblocking(false).expect("a socket");
            session.is_some_and(|session| session.borrow().frontend_token() == *token) && !has_ended
        };
        clients.iter().filter(is_open).count()
    }

    /// An HTTP/2 client whose connection is opening, and what answers for its requests: a
    /// backend that never does.
    fn connect_over_http2(
        server: &mut Server,
        _: ListenToken,
        _: SocketAddr,
    ) -> ((StdTcpStream, Token), StdTcpListener) {
        let (listen, address) = add_http_listener(server, |listener| {
            listener.with_h2c_prior_knowledge(true);
        });
        let cluster = Cluster {
            cluster_id: "silent".to_owned(),
            ..Default::default()
        };
        let frontend = RequestHttpFrontend {
            address: address.into(),
            hostname: "localhost".to_owned(),
            ..Default::default()
        };
        let backend = add_backend(server, cluster, frontend);
        let client = connect_and_send(server, listen, address, &H2_PREFACE[..16]);
        (client, backend)
    }

    /// The rest of what opens that connection, with so many requests behind it, and the
    /// buffers that it all takes.
    fn burst_of_requests(requests: u8) -> (Vec<u8>, usize) {
        let mut burst = H2_PREFACE[16..].to_vec();
        for number in 0..requests {
            let mut request = H2_GET.to_vec();
            request[8] = 2 * number + 1;
            burst.extend(request);
        }
        (burst, 1 + usize::from(requests) * BUFFERS_PER_SESSION)
    }

    const RST_STREAM: u8 = 3;

    /// The frames that an HTTP/2 client has received: the kind, the stream and the payload
    /// of each.
    fn frames_received(client: &mut StdTcpStream) -> Vec<(u8, u32, Vec<u8>)> {
        client
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("the test client must take a read timeout");
        let mut received = Vec::new();
        // Ends with the connection, or with the timeout.
        let _ = client.read_to_end(&mut received);
        let mut frames = Vec::new();
        let mut rest = &received[..];
        while let Some((head, behind)) = rest.split_first_chunk::<FRAME_HEADER_SIZE>() {
            let length = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
            let stream = u32::from_be_bytes([head[5], head[6], head[7], head[8]]);
            let (payload, behind) = behind.split_at(length);
            frames.push((head[3], stream, payload.to_vec()));
            rest = behind;
        }
        frames
    }

    /// An HTTP/2 client whose connection was opening at the stop sends its first requests
    /// at once, and the idle connections hold what they need. The worker closes those, as
    /// it would have done when the stop began, and refuses none of the requests, wherever
    /// in the burst the pool runs dry. Where it has enough, it closes no one.
    ///
    /// To SEE THIS RED: in `Admission::may_lack_buffers`, answer `false` during a stop: with
    /// no free buffer the client is closed. Or, in `ConnectionH2::handle_header_state`
    /// (`crates/proto/src/protocol/mux/h2.rs`), do not ask
    /// `Context::stream_waits_for_buffers`, or in `Worker::stops_short_of_buffers`, answer
    /// `false`: the last streams of a burst are refused.
    #[test]
    fn a_stopping_worker_serves_a_burst_of_requests_before_its_idle_connections() {
        for requests in [1, 3, 10] {
            for free in [0, 1, 4, 7, 20, 21] {
                let case = format!("{requests} requests, {free} free buffers");
                let Stopped {
                    mut server,
                    idle,
                    others: ((mut client, token), _silent_backend),
                    _backend,
                } = stopped_with_idle_clients(12, free, None, connect_over_http2);
                assert_eq!(still_open(&server, &idle), 12, "{case}: precondition");
                assert_eq!(server.pool.borrow().available(), free, "{case}");

                let (burst, needed) = burst_of_requests(requests);
                client.write_all(&burst).expect("the client must write");
                deliver_together(&mut server, &[token]);

                assert!(server.yielded_sessions.is_empty(), "{case}");
                // What it may need is known as four buffers at most before it is read.
                let is_short = free < needed.max(BUFFERS_PER_REQUEST - 1);
                let left = if is_short { 0 } else { 12 };
                assert_eq!(still_open(&server, &idle), left, "{case}");
                server.shut_down_sessions();
                assert_eq!(buffers_of(&server, token), Some(needed), "{case}");
                let frames = frames_received(&mut client);
                let is_reset = frames.iter().any(|(kind, ..)| *kind == RST_STREAM);
                assert!(!is_reset, "{case}: {frames:?}");
            }
        }
    }

    /// The idle connections may not hold enough for the whole burst. The client has what
    /// they give, and the other requests are refused at once, as without a stop: it may
    /// send them again. None waits for room that nobody can make.
    ///
    /// To SEE THIS RED: in `Worker::make_room_to_serve`, leave `Pool::can_be_refilled` as it
    /// is: the client waits. In `ConnectionH2::refuse_stream_and_discard`
    /// (`crates/proto/src/protocol/mux/h2.rs`), give another error than `RefusedStream`.
    #[test]
    fn a_stopping_worker_refuses_the_requests_that_its_idle_connections_leave_no_room_for() {
        let Stopped {
            mut server,
            idle,
            others: ((mut client, token), _silent_backend),
            _backend,
        } = stopped_with_idle_clients(2, 1, None, connect_over_http2);
        let (burst, _) = burst_of_requests(5);
        client.write_all(&burst).expect("the client must write");
        deliver_together(&mut server, &[token]);

        assert!(server.yielded_sessions.is_empty(), "nobody waits");
        assert_eq!(still_open(&server, &idle), 0);
        let held = 1 + 2 * BUFFERS_PER_SESSION;
        assert_eq!(buffers_of(&server, token), Some(held));
        server.shut_down_sessions();
        let resets = frames_received(&mut client).into_iter();
        let resets: Vec<_> = resets.filter(|(kind, ..)| *kind == RST_STREAM).collect();
        let refused = 7u32.to_be_bytes().to_vec();
        let expected = [5, 7, 9].map(|stream| (RST_STREAM, stream, refused.clone()));
        assert_eq!(resets, expected);
    }

    /// Tell the worker, in one turn of its loop, that each of these has something to read.
    fn turn_to(server: &mut Server, tokens: &[Token]) {
        let events = tokens.iter().map(|token| (*token, Ready::READABLE));
        assert_eq!(server.turn(events), AfterTurn::Wait);
    }

    /// Whether the worker waits for an event before its next turn.
    fn waits_for_an_event(server: &mut Server) -> bool {
        server.before_wait() != Some(Duration::ZERO)
    }

    /// The streams that were refused, in the order of the refusals.
    fn refused_streams(client: &mut StdTcpStream) -> Vec<u32> {
        let refused = 7u32.to_be_bytes();
        let frames = frames_received(client).into_iter();
        let resets = frames.filter(|(kind, ..)| *kind == RST_STREAM);
        resets
            .map(|(_, stream, code)| {
                assert_eq!(code, refused, "{stream}");
                stream
            })
            .collect()
    }

    /// The last pass of the stop counted idle connections, and each of them has sent its next
    /// request since: there is none to close. A stream that finds no buffer is refused in the
    /// turn that reads it, at the start of a burst or inside it, and the worker then waits for
    /// an event. Who sent those requests keeps its connection.
    ///
    /// To SEE THIS RED: in `Worker::make_room_to_serve`, leave `Pool::can_be_refilled` as it
    /// is: the assertion of `Worker::stops_short_of_buffers` fails, and without it the stream
    /// waits for the next turn.
    #[test]
    fn a_stopping_worker_refuses_a_request_when_its_idle_connections_are_busy_again() {
        for (free, refused) in [(1, vec![1, 3, 5]), (3, vec![3, 5])] {
            let Stopped {
                mut server,
                mut idle,
                others: ((mut client, token), _silent_backend),
                _backend,
            } = stopped_with_idle_clients(2, free, None, connect_over_http2);
            let counted = server.admission.idle_grace();
            assert_eq!(counted, IdleGrace::Holds(2 * BUFFERS_PER_SESSION));
            for (client, _) in &mut idle {
                client
                    .write_all(b"GET / HTTP/1.1\r\nHost: first.test\r\n\r\n")
                    .expect("the test client must write");
            }
            let (burst, _) = burst_of_requests(3);
            client.write_all(&burst).expect("the client must write");

            turn_to(&mut server, &[idle[0].1, idle[1].1, token]);

            assert!(waits_for_an_event(&mut server), "{free} free buffers");
            assert_eq!(still_open(&server, &idle), 2, "{free} free buffers");
            assert_eq!(refused_streams(&mut client), refused);
        }
    }

    /// Nothing waits for a buffer in a worker that goes on, nor in one that stops with a
    /// `drain_timeout_seconds` of 0: what finds none is refused in the turn that reads it,
    /// with an empty pool, as before there was a grace for idle connections.
    ///
    /// To SEE THIS RED: in `PoolBufferSource::can_be_refilled`
    /// (`crates/proto/src/protocol/mux/buffer_source.rs`), do not ask
    /// `Pool::can_be_refilled`. Or set it at each pass of a stop, whatever that pass kept:
    /// the assertion of `Worker::stops_short_of_buffers` fails.
    #[test]
    fn a_request_waits_for_no_buffer_without_a_stop_nor_without_a_drain() {
        for (stops, free) in [(false, 1), (false, 3), (true, 1), (true, 3)] {
            let case = format!("stops: {stops}, {free} free buffers");
            let (mut server, listen, address) =
                http_worker(2 * BUFFERS_PER_SESSION + free, 100, false);
            set_drain(&mut server, address, Some(0));
            let backend = add_first_backend(&mut server, address);
            let (mut first, first_token) = connect_new_session(&mut server, listen, address);
            let _first = serve_at_first(&mut server, &mut first, first_token, &backend);
            let ((mut client, token), _silent) = connect_over_http2(&mut server, listen, address);
            let (mut second, second_token) = connect_new_session(&mut server, listen, address);
            let _second = serve_at_first(&mut server, &mut second, second_token, &backend);
            let mut others = [(first, first_token), (second, second_token)];
            if stops {
                // They would be closed otherwise, and leave the pool their buffers.
                for (client, _) in &mut others {
                    client
                        .write_all(b"GET / HTTP/1.1\r\nHost: first.test\r\n\r\n")
                        .expect("the test client must write");
                }
                turn_to(&mut server, &[first_token, second_token]);
                server.shutting_down = Some("test-soft-stop".to_owned());
                turn_to(&mut server, &[]);
            }
            assert_eq!(server.pool.borrow().available(), free, "{case}");
            assert_eq!(server.admission.idle_grace(), IdleGrace::None, "{case}");

            let (burst, _) = burst_of_requests(3);
            client.write_all(&burst).expect("the client must write");
            turn_to(&mut server, &[token]);

            assert!(waits_for_an_event(&mut server), "{case}");
            assert_eq!(still_open(&server, &others), 2, "{case}");
            let refused = if free == 1 { vec![1, 3, 5] } else { vec![3, 5] };
            assert_eq!(refused_streams(&mut client), refused, "{case}");
        }
    }

    /// A client whose connection was accepted during the stop has its time to speak, which
    /// the pool may not have been dry for had the idle connections been closed.
    ///
    /// To SEE THIS RED: in `Worker::first_request_by`, ask for the free buffers alone.
    #[test]
    fn idle_connections_do_not_cost_a_silent_client_its_time_to_speak() {
        let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
        let Stopped {
            mut server,
            idle,
            others: (listen, address),
            _backend,
        } = stopped_with_idle_clients(3, BUFFERS_PER_SESSION, None, |_, listen, address| {
            (listen, address)
        });
        let (_client, token) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        assert!(!server.shut_down_sessions());
        assert_eq!(buffers_of(&server, token), Some(BUFFERS_PER_SESSION));
        clock.advance(FIRST_BYTES_GRACE);
        server.heard = turn::Heard::as_of(clock::now());
        assert!(!server.shut_down_sessions());
        assert_eq!(buffers_of(&server, token), None, "it said nothing");
        assert_eq!(still_open(&server, &idle), 3, "and costs no one anything");
    }

    /// The same for what takes buffers at another moment: the end of a PROXY header, for
    /// which a TLS handshake would do as well.
    ///
    /// To SEE THIS RED: in `Admission::may_lack_buffers`, answer `false` during a stop.
    #[test]
    fn a_stopping_worker_closes_its_idle_connections_for_the_end_of_a_proxy_header() {
        let Stopped {
            mut server,
            idle,
            others: (mut client, token),
            _backend,
        } = stopped_with_idle_clients(3, 0, None, |server, _, _| {
            let (listen, address) = add_http_listener(server, |listener| {
                listener.with_expect_proxy(true);
            });
            connect_and_send(server, listen, address, &PROXY_HEADER[..14])
        });
        assert_eq!(server.pool.borrow().available(), 0, "precondition");
        let evicted_before = local_count(names::sessions::EVICTED);

        client
            .write_all(&PROXY_HEADER[14..])
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);

        assert_eq!(buffers_of(&server, token), Some(BUFFERS_PER_SESSION));
        assert!(!closed_by_the_worker(&mut client));
        assert_eq!(still_open(&server, &idle), 0);
        let evicted = local_count(names::sessions::EVICTED) - evicted_before;
        assert_eq!(evicted, 3, "they are counted");
    }

    /// And the connection to an HTTP/2 backend, for the first request of a client.
    ///
    /// To SEE THIS RED: in `Admission::may_lack_buffers`, answer `false` during a stop: the
    /// request is answered 503.
    #[test]
    fn a_stopping_worker_closes_its_idle_connections_for_a_connection_to_a_backend() {
        let Stopped {
            mut server,
            idle,
            others: (mut client, token, _http2_backend),
            _backend,
        } = stopped_with_idle_clients(3, BUFFERS_PER_SESSION, None, |server, listen, address| {
            let backend = add_http2_backend(server, address);
            let (mut client, token) = connect_new_session(server, listen, address);
            speak(server, &mut client, token);
            (client, token, backend)
        });
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        client
            .write_all(b"\r\n")
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);

        assert_eq!(buffers_of(&server, token), Some(BUFFERS_PER_SESSION + 1));
        assert_eq!(still_open(&server, &idle), 0);
    }

    /// The client that asks may be one of those left open: it is served, and the others
    /// close.
    ///
    /// To SEE THIS RED: in `SessionManager::kept_idle`, do not leave out the one `asking`.
    #[test]
    fn a_stopping_worker_serves_an_idle_client_that_needs_a_buffer_itself() {
        let Stopped {
            mut server,
            mut idle,
            others: _http2_backend,
            mut _backend,
        } = stopped_with_idle_clients(3, 0, None, |server, _, address| {
            add_http2_backend(server, address)
        });
        // Without the connection that served it, it may need a buffer for any request.
        let (kept, kept_token) = _backend.1.remove(0);
        kept.shutdown(Shutdown::Both).expect("a connection");
        server.ready(kept_token, Ready::READABLE | Ready::HUP);
        assert_eq!(still_open(&server, &idle), 3, "precondition");

        let (client, token) = &mut idle[0];
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("the test client must write");
        deliver_together(&mut server, &[*token]);
        // Its request finds no buffer when it comes to its backend, and waits.
        let token = *token;
        while resume_yielded(&mut server) > 0 {}

        assert_eq!(buffers_of(&server, token), Some(BUFFERS_PER_SESSION + 1));
        assert_eq!(still_open(&server, &idle), 1);
    }

    /// A connection that the worker had accepted when it was told to stop gets its session
    /// too. A TCP one gets none during a stop, and costs no one theirs.
    ///
    /// To SEE THIS RED: in `Admission::make_room_for_a_session`, refuse during a stop: the
    /// client is closed. Or, in `Admission::next_step`, make room for a TCP connection as
    /// for another one: the idle connections are closed for it.
    #[test]
    fn a_stopping_worker_closes_its_idle_connections_for_one_that_waits_for_a_session() {
        let Stopped {
            mut server,
            idle,
            others: (listen, address),
            _backend,
        } = stopped_with_idle_clients(3, 0, None, |_, listen, address| (listen, address));
        let queue = |server: &mut Server, protocol| {
            let client = StdTcpStream::connect(address).expect("the test client must connect");
            server.accept(listen, Protocol::HTTPListen);
            let accepted = server.admission.accept_queue.back_mut();
            accepted.expect("it was accepted").2 = protocol;
            client
        };

        let mut tcp = queue(&mut server, Protocol::TCPListen);
        server.create_sessions();
        assert!(closed_by_the_worker(&mut tcp));
        assert_eq!(still_open(&server, &idle), 3, "closed for a TCP connection");

        let mut client = queue(&mut server, Protocol::HTTPListen);
        server.create_sessions();
        assert!(!closed_by_the_worker(&mut client));
        assert_eq!(still_open(&server, &idle), 0);
    }

    /// An idle client sends half a request that lacks a buffer: the other one closes, and it
    /// stays. Two more lack some in the same turn, new clients or requests, and have it
    /// closed too. Otherwise the last of them is closed without a word, and the worker closes
    /// the half request at the end of the turn all the same.
    ///
    /// To SEE THIS RED: in `Worker::settle`, do not call `Admission::left_idle_by_a_run`.
    #[test]
    fn a_stopping_worker_refuses_nobody_for_an_idle_client_with_half_a_request() {
        for are_new in [true, false] {
            let Stopped {
                mut server,
                idle,
                others: (listen, address, _backends, mut half, mut others),
                _backend,
            } = stopped_with_idle_clients(
                1,
                BUFFERS_PER_SESSION,
                None,
                |server, listen, address| {
                    let (proxied, proxied_address) = add_http_listener(server, |listener| {
                        listener.with_expect_proxy(true);
                    });
                    let start = &PROXY_HEADER[..14];
                    let others =
                        [0; 2].map(|_| connect_and_send(server, proxied, proxied_address, start));
                    // Its backend keeps no connection, so that its next request may need a new
                    // one, and a buffer if that is over HTTP/2.
                    let frontend = RequestHttpFrontend {
                        address: address.into(),
                        hostname: "closes.test".to_owned(),
                        ..Default::default()
                    };
                    let closes = add_backend(server, Cluster::default(), frontend);
                    let mut half = connect_new_session(server, listen, address);
                    asks_again(server, &mut half, "closes.test");
                    let token = backend_of(server, half.1);
                    let (mut backend, _) = closes.accept().expect("the worker must connect");
                    server.ready(token, Ready::WRITABLE);
                    let read = backend.read(&mut [0; 1024]);
                    assert!(read.expect("the test backend must read") > 0);
                    backend
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .expect("the test backend must write");
                    drop(backend);
                    server.ready(token, Ready::READABLE | Ready::HUP);
                    assert!(heard_by(&mut half.0).starts_with("HTTP/1.1 200 "));
                    let backends = (closes, add_http2_backend(server, address));
                    (listen, address, backends, half, others)
                },
            );
            assert_eq!(server.pool.borrow().available(), 0, "precondition");
            assert_eq!(still_open(&server, &idle), 1, "precondition");

            half.0
                .write_all(b"GET / HTTP/1.1\r\nHost: local")
                .expect("the test client must write");
            let mut tokens = vec![half.1];
            for (client, token) in &mut others {
                if are_new {
                    *client = StdTcpStream::connect(address).expect("the test client must connect");
                    server.accept(listen, Protocol::HTTPListen);
                } else {
                    client
                        .write_all(&PROXY_HEADER[14..])
                        .expect("the test client must write");
                    tokens.push(*token);
                }
            }
            deliver_together(&mut server, &tokens);
            server.create_sessions();

            for (client, _) in &mut others {
                assert!(!closed_by_the_worker(client), "{are_new}");
            }
            assert!(closed_by_the_worker(&mut half.0), "{are_new}");
            assert_eq!(still_open(&server, &idle), 0, "{are_new}");
        }
    }

    /// The head of an answer was read before the stop, so the connection outlives it. It
    /// ends in the turn where a new client lacks room, which takes its place: whether the
    /// last pass of the stop had found no idle connection, or someone had had them closed.
    ///
    /// To SEE THIS RED: in `Worker::settle`, do not call `Admission::left_idle_by_a_run`:
    /// the new client is closed without a word.
    #[test]
    fn a_stopping_worker_closes_a_client_whose_answer_just_ended_for_a_new_one() {
        for expected in [IdleGrace::None, IdleGrace::Over] {
            let Stopped {
                mut server,
                mut idle,
                others: (listen, address, mut lacks, mut busy, mut answers),
                _backend,
            } = stopped_with_idle_clients(
                1,
                BUFFERS_PER_SESSION,
                None,
                |server, listen, address| {
                    let (proxied, proxied_address) = add_http_listener(server, |listener| {
                        listener.with_expect_proxy(true);
                    });
                    let mut connect =
                        |start| connect_and_send(server, proxied, proxied_address, start);
                    let lacks = connect(&PROXY_HEADER[..14]);
                    let mut busy = connect(PROXY_HEADER);
                    let frontend = RequestHttpFrontend {
                        address: proxied_address.into(),
                        hostname: "slow.test".to_owned(),
                        ..Default::default()
                    };
                    let slow = add_backend(server, Cluster::default(), frontend);
                    asks_again(server, &mut busy, "slow.test");
                    let token = backend_of(server, busy.1);
                    let (mut backend, _) = slow.accept().expect("the worker must connect");
                    server.ready(token, Ready::WRITABLE);
                    backend
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n")
                        .expect("the test backend must write");
                    server.ready(token, Ready::READABLE);
                    assert!(heard_by(&mut busy.0).starts_with("HTTP/1.1 200 "));
                    (listen, address, lacks, busy, (backend, token))
                },
            );
            if expected == IdleGrace::None {
                let (client, token) = idle.remove(0);
                drop(client);
                server.ready(token, Ready::READABLE | Ready::HUP);
                turn_to(&mut server, &[]);
            }
            let (client, token) = &mut lacks;
            client.write_all(&PROXY_HEADER[14..]).expect("room for it");
            deliver_together(&mut server, &[*token]);
            asks_again(&mut server, &mut lacks, "slow.test");
            assert_eq!(server.admission.idle_grace(), expected, "precondition");
            assert_eq!(server.pool.borrow().available(), 0, "precondition");

            let (backend, token) = &mut answers;
            backend.write_all(b"ok").expect("room for it");
            server.ready(*token, Ready::READABLE);
            let mut client = connect(&mut server, listen, address);

            assert!(!closed_by_the_worker(&mut client), "{expected:?}");
            assert_eq!(heard_by(&mut busy.0), "ok", "{expected:?}");
            assert!(closed_by_the_worker(&mut busy.0), "{expected:?}");
            assert!(!closed_by_the_worker(&mut lacks.0), "{expected:?}");
        }
    }

    /// Once a client lacked a buffer, the worker leaves no connection open between two
    /// requests any more: one that was opening at the stop closes behind its first answer.
    /// While no one lacks any, it has the time that the others have.
    ///
    /// To SEE THIS RED: in `Worker::shut_down_sessions`, do not ask `IdleGrace::Over`.
    #[test]
    fn a_stopping_worker_that_lacked_a_buffer_leaves_no_connection_idle_any_more() {
        for is_short in [true, false] {
            let free = BUFFERS_PER_SESSION * if is_short { 1 } else { 3 };
            let Stopped {
                mut server,
                idle,
                others: (mut opening, opening_token, mut client, token),
                _backend: (backend, _kept),
            } = stopped_with_idle_clients(3, free, None, |server, listen, address| {
                let (proxied, proxied_address) = add_http_listener(server, |listener| {
                    listener.with_expect_proxy(true);
                });
                let start = &PROXY_HEADER[..14];
                let (client, token) = connect_and_send(server, proxied, proxied_address, start);
                let start = b"GET / HTTP/1.1\r\nHost: first.test\r\n";
                let (opening, opening_token) = connect_and_send(server, listen, address, start);
                (opening, opening_token, client, token)
            });
            client
                .write_all(&PROXY_HEADER[14..])
                .expect("the test client must write");
            deliver_together(&mut server, &[token]);
            let left = if is_short { 0 } else { 3 };
            assert_eq!(still_open(&server, &idle), left, "{is_short}");

            opening
                .write_all(b"\r\n")
                .expect("the test client must write");
            deliver_together(&mut server, &[opening_token]);
            let (_answers, backend_token) = respond(&mut server, opening_token, &backend);
            server.ready(backend_token, Ready::READABLE);
            server.shut_down_sessions();
            let is_open = http_session_tokens(&server).contains(&opening_token.0);
            assert_eq!(is_open, !is_short, "{is_short}");
        }
    }

    /// Send another request of an idle client for `host`, and give the worker one turn.
    fn asks_again(server: &mut Server, client: &mut (StdTcpStream, Token), host: &str) {
        let request = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
        client.0.write_all(request.as_bytes()).expect("room for it");
        turn_to(server, &[client.1]);
    }

    /// What `client` reads at once.
    fn heard_by(client: &mut StdTcpStream) -> String {
        let mut heard = [0; 1024];
        let read = client.read(&mut heard).expect("the worker must answer");
        String::from_utf8_lossy(&heard[..read]).into_owned()
    }

    const PING: &[u8] = b"\x00\x00\x08\x06\x00\x00\x00\x00\x00 a ping ";

    /// A backend answers, over HTTP/2, the request of this `stream`.
    fn answer_over_http2(connection: &mut StdTcpStream, stream: u8) {
        let mut answer = b"\x00\x00\x01\x01\x05\x00\x00\x00\x01\x88".to_vec();
        answer[8] = stream;
        connection.write_all(&answer).expect("room for it");
    }

    /// A client of `localhost` that was served, and the connection to its HTTP/2 backend,
    /// which is at rest.
    fn leave_http2_at_rest(
        server: &mut Server,
        listen: ListenToken,
        address: SocketAddr,
    ) -> ((StdTcpStream, Token), (StdTcpStream, Token)) {
        const EMPTY_SETTINGS: &[u8] = b"\x00\x00\x00\x04\x00\x00\x00\x00\x00";
        let backend = add_http2_backend(server, address);
        let mut client = connect_new_session(server, listen, address);
        asks_again(server, &mut client, "localhost");
        let token = backend_of(server, client.1);
        let (mut connection, _) = backend.accept().expect("the worker must connect");
        connection.write_all(EMPTY_SETTINGS).expect("room for it");
        answer_over_http2(&mut connection, 1);
        server.ready(token, Ready::READABLE | Ready::WRITABLE);
        assert!(heard_by(&mut client.0).starts_with("HTTP/1.1 200 "));
        (client, (connection, token))
    }

    /// The idle clients of a stopping worker are served over the connections at rest, which
    /// an order to stop leaves open. Over HTTP/1.1 such a connection serves one request
    /// more: every request of a stop tells its backend to close behind the answer. Over
    /// HTTP/2, where none says so, it rests again. The worker waits for the clients alone:
    /// it leaves when the time of the last one is over, and closes what is at rest then.
    ///
    /// To SEE THIS RED: in `Worker::shut_down_sessions`, call `IdleBackends::close_all` on
    /// the first pass: nothing is at rest. Or compare the length of the slab instead of
    /// `SessionManager::slots_besides_idle`: the worker stays.
    #[test]
    fn a_stopping_worker_serves_its_idle_clients_over_the_connections_at_rest() {
        for over_http2 in [false, true] {
            let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
            let Stopped {
                mut server,
                mut idle,
                others: (_client, mut http2),
                _backend: (backend, mut kept),
            } = stopped_with_idle_clients(3, TWO_SESSIONS, None, leave_http2_at_rest);
            let at_rest = |server: &Server| server.idle_backends.borrow().len();
            assert_eq!(at_rest(&server), 2, "the order closes none");

            let asking = if over_http2 { 2 } else { 1 };
            for (client, stream) in idle[..asking].iter_mut().zip([3, 5]) {
                let token = if over_http2 {
                    asks_again(&mut server, client, "localhost");
                    answer_over_http2(&mut http2.0, stream);
                    assert_eq!(backend_of(&server, client.1), http2.1);
                    http2.1
                } else {
                    asks_again(&mut server, client, "first.test");
                    let (connection, token) = respond(&mut server, client.1, &backend);
                    let peer = |one: &StdTcpStream| one.peer_addr().expect("a connection");
                    assert_eq!(peer(&connection), peer(&kept[0].0));
                    token
                };
                turn_to(&mut server, &[token]);
                let answer = heard_by(&mut client.0);
                assert!(answer.contains("\r\nConnection: close\r\n"), "{answer}");
                let left = if over_http2 { 2 } else { 1 };
                assert_eq!(at_rest(&server), left, "over HTTP/2: {over_http2}");
            }
            assert_eq!(still_open(&server, &idle), 3 - asking);

            for (after, leaves) in [(4, false), (1, true)] {
                clock.advance(Duration::from_secs(after));
                server.heard = turn::Heard::as_of(clock::now());
                assert_eq!(server.shut_down_sessions(), leaves, "{after}");
                assert_eq!(at_rest(&server) == 0, leaves, "{after}");
            }
            assert!(closed_by_the_worker(&mut kept[0].0));
        }
    }

    /// A connection that stays with its client, whom the backend knows there, changes
    /// nothing for the stop: between two requests the client is idle as any other. It has
    /// the same time, its next request goes to the same connection, and both close then.
    ///
    /// To SEE THIS RED: in `Mux::is_kept_idle` (`crates/proto/src/protocol/mux/mod.rs`), ask
    /// that the session holds no connection to a backend.
    #[test]
    fn an_idle_client_that_keeps_its_backend_connection_has_the_time_of_the_others() {
        for asks in [true, false] {
            let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
            let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
            let backend = add_first_backend(&mut server, address);
            let mut client = connect_new_session(&mut server, listen, address);
            asks_again(
                &mut server,
                &mut client,
                "first.test\r\nAuthorization: NTLM TlRM",
            );
            let (mut kept, kept_token) = respond(&mut server, client.1, &backend);
            turn_to(&mut server, &[kept_token]);
            assert!(heard_by(&mut client.0).starts_with("HTTP/1.1 200 "));
            let known = backend_of(&server, client.1);
            assert_eq!(known, kept_token, "precondition: it stays with its client");

            server.shutting_down = Some("test-soft-stop".to_owned());
            assert!(
                !server.shut_down_sessions(),
                "{asks}: the client has its time"
            );
            let counted = server.admission.idle_grace();
            assert_eq!(counted, IdleGrace::Holds(BUFFERS_PER_SESSION), "{asks}");
            if asks {
                asks_again(&mut server, &mut client, "first.test");
                let (_, token) = respond(&mut server, client.1, &backend);
                assert_eq!(token, kept_token);
                turn_to(&mut server, &[]);
                server.ready(kept_token, Ready::READABLE);
                let answer = heard_by(&mut client.0);
                assert!(answer.contains("\r\nConnection: close\r\n"), "{answer}");
            } else {
                clock.advance(Duration::from_secs(5));
                server.heard = turn::Heard::as_of(clock::now());
            }
            assert!(server.shut_down_sessions(), "{asks}: nobody is left");
            assert!(closed_by_the_worker(&mut client.0), "{asks}");
            assert!(closed_by_the_worker(&mut kept), "{asks}");
            assert!(server.idle_backends.borrow().is_empty(), "{asks}");
        }
    }

    /// The idle clients lose their time for a client that waits for a buffer, and for
    /// nothing else. An HTTP/2 backend that speaks while its connection rests, and for which
    /// there is no buffer, loses that connection. A request that needs no buffer closes
    /// nobody. One that goes to the HTTP/2 connection at rest, which has to be read, does.
    ///
    /// To SEE THIS RED: in `Mux::had_backend` (`crates/proto/src/protocol/mux/mod.rs`),
    /// forget the connection that was given back. Or, in `Mux::connect_to_backend`, go on
    /// without a buffer.
    #[test]
    fn only_a_client_that_lacks_a_buffer_ends_the_time_of_the_idle_ones() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Then {
            TheBackendSpeaks,
            OneAsksOverHttp1,
            OneAsksOverHttp2,
        }
        for then in [
            Then::TheBackendSpeaks,
            Then::OneAsksOverHttp1,
            Then::OneAsksOverHttp2,
        ] {
            let Stopped {
                mut server,
                mut idle,
                others: (_client, (mut http2, http2_token)),
                _backend,
            } = stopped_with_idle_clients(3, BUFFERS_PER_SESSION, None, leave_http2_at_rest);
            let at_rest = |server: &Server| server.idle_backends.borrow().len();
            let state = (at_rest(&server), server.pool.borrow().available());
            assert_eq!(state, (2, 0), "{then:?}: precondition");

            match then {
                Then::TheBackendSpeaks => {
                    http2.write_all(PING).expect("room for it");
                    turn_to(&mut server, &[http2_token]);
                }
                Then::OneAsksOverHttp1 => asks_again(&mut server, &mut idle[0], "first.test"),
                Then::OneAsksOverHttp2 => asks_again(&mut server, &mut idle[0], "localhost"),
            }
            while server.before_wait() == Some(Duration::ZERO) {
                turn_to(&mut server, &[]);
            }

            assert_eq!(at_rest(&server), 1, "{then:?}");
            let lacks_one = then == Then::OneAsksOverHttp2;
            let left = if lacks_one { 1 } else { 3 };
            assert_eq!(still_open(&server, &idle), left, "{then:?}");
            let is_over = server.admission.idle_grace() == IdleGrace::Over;
            assert_eq!(is_over, lacks_one, "{then:?}");
            if lacks_one {
                let connection = backend_of(&server, idle[0].1);
                assert_eq!(connection, http2_token, "the one at rest serves");
                let held = buffers_of(&server, idle[0].1);
                assert_eq!(held, Some(BUFFERS_PER_SESSION + 1));
            }
        }
    }

    /// With `drain_timeout_seconds = 0`, a stopping worker sends the page of an operator as
    /// it is, and so does one that is told to close its sessions. Where the connection had
    /// some time left, the page says that it ends.
    ///
    /// To SEE THIS RED: in `set_default_answer_with`
    /// (`crates/proto/src/protocol/mux/answers.rs`), ask `HttpContext::closing` instead of
    /// `HttpContext::closes_after_grace`.
    #[test]
    fn only_a_page_after_the_grace_is_told_to_close() {
        const PAGE: &str = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 4\r\n\r\nbusy";
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Order {
            Stop(Option<u32>),
            CloseSessions,
        }
        for order in [
            Order::Stop(Some(0)),
            Order::CloseSessions,
            Order::Stop(None),
        ] {
            let (mut server, listen, address) = http_worker(4 * BUFFERS_PER_SESSION, 100, false);
            if let Order::Stop(seconds) = order {
                set_drain(&mut server, address, seconds);
            }
            let cluster = Cluster {
                cluster_id: "page".to_owned(),
                answers: BTreeMap::from([("502".to_owned(), PAGE.to_owned())]),
                ..Default::default()
            };
            let frontend = RequestHttpFrontend {
                address: address.into(),
                hostname: "page.test".to_owned(),
                ..Default::default()
            };
            let backend = add_backend(&mut server, cluster, frontend);
            let request = b"GET / HTTP/1.1\r\nHost: page.test\r\n\r\n";
            let (mut client, token) = connect_and_send(&mut server, listen, address, request);
            let backend_token = backend_of(&server, token);
            let (mut connection, _) = backend.accept().expect("the worker must connect");
            server.ready(backend_token, Ready::WRITABLE);

            if order == Order::CloseSessions {
                let closed = server.close_sessions(&SessionTarget {
                    cluster_id: "page".to_owned(),
                    backend_id: None,
                    address: None,
                });
                assert_eq!(closed.draining, 1, "precondition: a request is under way");
            } else {
                server.shutting_down = Some("test-soft-stop".to_owned());
                assert!(!server.shut_down_sessions(), "precondition: the same");
            }
            let read = connection.read(&mut [0; 1024]);
            assert!(read.is_ok_and(|read| read > 0), "the request must leave");
            drop(connection);
            server.ready(backend_token, Ready::READABLE | Ready::HUP);

            let mut answer = [0; 1024];
            let read = client
                .read(&mut answer)
                .expect("the client must be answered");
            let answer = String::from_utf8_lossy(&answer[..read]);
            let page = match order {
                Order::Stop(None) => PAGE.replace("\r\n\r\n", "\r\nConnection: close\r\n\r\n"),
                _ => PAGE.to_owned(),
            };
            assert_eq!(answer, page, "{order:?}");
        }
    }

    /// A client over HTTP/1.1, in the clear or behind TLS.
    struct Http1Client {
        socket: StdTcpStream,
        token: Token,
        tls: Option<rustls::ClientConnection>,
    }

    impl Http1Client {
        /// Connect to the plain listener at `address`, or to an HTTPS one in front of the
        /// backend of `first.test`.
        fn connect(
            server: &mut Server,
            listen: ListenToken,
            address: SocketAddr,
            over_tls: bool,
        ) -> Self {
            if !over_tls {
                let (socket, token) = connect_new_session(server, listen, address);
                let tls = None;
                return Self { socket, token, tls };
            }
            let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
            let config = ListenerBuilder::new_https(address).to_tls(None);
            let frontend = RequestHttpFrontend {
                cluster_id: Some("http1".to_owned()),
                address,
                hostname: TEST_SNI.to_owned(),
                path: PathRule::prefix("/"),
                ..Default::default()
            };
            for request in [
                RequestType::AddHttpsListener(config.expect("an HTTPS listener")),
                RequestType::ActivateListener(ActivateListener {
                    address,
                    proxy: ListenerType::Https as i32,
                    ..Default::default()
                }),
                RequestType::AddHttpsFrontend(frontend),
            ] {
                server.notify_proxys(WorkerRequest {
                    id: "https".to_owned(),
                    content: request.into(),
                });
            }
            let listen = server.https.borrow().listener_token(&address.into());
            let listen = listen.expect("the HTTPS listener");
            let socket = StdTcpStream::connect(SocketAddr::from(address)).expect("a connection");
            let next = server.sessions.borrow().slab.vacant_key();
            server.accept(ListenToken(listen.0), Protocol::HTTPSListen);
            server.create_sessions();
            let (_, tls) = fresh_pair(vec![b"http/1.1".to_vec()]);
            let mut client = Self {
                socket,
                token: Token(next),
                tls: Some(tls),
            };
            client.shake_hands(server);
            client
        }

        fn shake_hands(&mut self, server: &mut Server) {
            let tls = self.tls.as_mut().expect("a client behind TLS");
            while tls.is_handshaking() {
                tls.write_tls(&mut self.socket).expect("a flight");
                server.ready(self.token, Ready::READABLE | Ready::WRITABLE);
                if tls.is_handshaking() {
                    tls.read_tls(&mut self.socket).expect("a flight");
                    tls.process_new_packets().expect("a valid flight");
                }
            }
            tls.write_tls(&mut self.socket).expect("the last flight");
            server.ready(self.token, Ready::READABLE | Ready::WRITABLE);
        }

        /// Send a request, and leave what follows to the worker.
        fn asks(&mut self) {
            let host = if self.tls.is_some() {
                TEST_SNI
            } else {
                "first.test"
            };
            let request = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
            let Some(tls) = &mut self.tls else {
                self.socket
                    .write_all(request.as_bytes())
                    .expect("room for it");
                return;
            };
            tls.writer()
                .write_all(request.as_bytes())
                .expect("room for it");
            tls.write_tls(&mut self.socket).expect("room for it");
        }

        /// All that the worker has sent, up to the end of the stream.
        fn hears_to_the_end(mut self) -> std::io::Result<String> {
            let mut heard = Vec::new();
            self.socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("a read timeout");
            self.socket.read_to_end(&mut heard)?;
            if let Some(mut tls) = self.tls {
                let mut records = &*std::mem::take(&mut heard);
                while !records.is_empty() {
                    tls.read_tls(&mut records)?;
                    tls.process_new_packets().expect("valid records");
                    // It takes what there is, also when it says that more may come.
                    let _ = tls.reader().read_to_end(&mut heard);
                }
                // An error without a `close_notify`.
                assert_eq!(tls.reader().read(&mut [0])?, 0);
            }
            Ok(String::from_utf8(heard).expect("text"))
        }
    }

    /// A client that the worker closes before its time, for another one that lacks a buffer,
    /// has the end of its last answer, as from a stop that leaves it no time: what it sent
    /// meanwhile is read before the close, which would reset the connection otherwise. This
    /// holds for a connection that is idle then, and for one that is idle later in that stop.
    ///
    /// To SEE THIS RED: in `SessionManager::kept_idle`
    /// (`crates/proto/src/admission/sessions.rs`), or where `Worker::shut_down_sessions`
    /// asks `IdleGrace::Over`, do not call `ProxySession::shutting_down`: the client reads
    /// `ConnectionReset`.
    #[test]
    fn a_stopping_worker_resets_no_connection_that_it_closes_for_another() {
        const BODY: usize = 200_000;
        // More than the client has room for: the rest is in the socket of the worker.
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {BODY}\r\n\r\n");
        let answer = [head.as_bytes(), &[b'a'; BODY]].concat();
        for (over_tls, is_later) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("over TLS: {over_tls}, later: {is_later}");
            let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
            let backend = add_first_backend(&mut server, address);
            let (proxied, proxied_address) = add_http_listener(&mut server, |listener| {
                listener.with_expect_proxy(true);
            });
            let start = &PROXY_HEADER[..14];
            let (mut other, other_token) =
                connect_and_send(&mut server, proxied, proxied_address, start);
            let mut client = Http1Client::connect(&mut server, listen, address, over_tls);
            let (mut idle, idle_token) = connect_new_session(&mut server, listen, address);
            let _kept = serve_at_first(&mut server, &mut idle, idle_token, &backend);
            assert_eq!(server.pool.borrow().available(), 0, "{case}: precondition");

            client.asks();
            deliver_together(&mut server, &[client.token]);
            let backend_token = backend_of(&server, client.token);
            let mut connection = backend.connection(backend_token);
            server.ready(backend_token, Ready::WRITABLE);
            let last = if is_later { 2 } else { 0 };
            let (sooner, later) = answer.split_at(answer.len() - last);
            for piece in sooner.chunks(16_000) {
                connection.write_all(piece).expect("room for it");
                server.ready(backend_token, Ready::READABLE);
                server.ready(client.token, Ready::WRITABLE);
            }
            server.shutting_down = Some("test-soft-stop".to_owned());
            assert!(!server.shut_down_sessions(), "{case}: precondition");

            if is_later {
                other.write_all(&PROXY_HEADER[14..]).expect("room for it");
                deliver_together(&mut server, &[other_token]);
                connection.write_all(later).expect("its end");
                server.ready(backend_token, Ready::READABLE);
                client.asks();
                assert!(buffers_of(&server, client.token).is_some(), "{case}");
                server.shut_down_sessions();
            } else {
                client.asks();
                other.write_all(&PROXY_HEADER[14..]).expect("room for it");
                deliver_together(&mut server, &[other_token]);
            }

            assert_eq!(buffers_of(&server, client.token), None, "{case}: it stays");
            let heard = client.hears_to_the_end();
            let heard = heard.unwrap_or_else(|error| panic!("{case}: {error}"));
            let body = heard.bytes().filter(|byte| *byte == b'a').count();
            assert_eq!(body, BODY, "{case}");
        }
    }

    /// An idle client whose request was announced in the same poll, and waits for its turn
    /// behind the client that lacks a buffer, has asked for something: it is served.
    ///
    /// To SEE THIS RED: in `SessionManager::kept_idle`
    /// (`crates/proto/src/admission/sessions.rs`), do not call
    /// `ProxySession::shutting_down`: its connection is reset.
    #[test]
    fn a_stopping_worker_serves_an_idle_client_whose_request_waits_its_turn() {
        for over_tls in [false, true] {
            let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
            let backend = add_first_backend(&mut server, address);
            let _http2_backend = add_http2_backend(&mut server, address);
            let (proxied, proxied_address) = add_http_listener(&mut server, |listener| {
                listener.with_expect_proxy(true);
            });
            let start = &PROXY_HEADER[..14];
            let (mut other, other_token) =
                connect_and_send(&mut server, proxied, proxied_address, start);
            let mut client = Http1Client::connect(&mut server, listen, address, over_tls);
            client.asks();
            deliver_together(&mut server, &[client.token]);
            let (kept, kept_token) = respond(&mut server, client.token, &backend);
            server.ready(kept_token, Ready::READABLE);
            let (mut idle, idle_token) = connect_new_session(&mut server, listen, address);
            let _kept = serve_at_first(&mut server, &mut idle, idle_token, &backend);
            // Without the connection that served it, it may need a buffer for any request.
            kept.shutdown(Shutdown::Both).expect("a connection");
            server.ready(kept_token, Ready::READABLE | Ready::HUP);
            server.shutting_down = Some("test-soft-stop".to_owned());
            assert!(!server.shut_down_sessions(), "precondition: someone stays");
            assert_eq!(server.pool.borrow().available(), 0, "precondition");

            client.asks();
            other.write_all(&PROXY_HEADER[14..]).expect("room for it");
            deliver_together(&mut server, &[other_token, client.token]);

            let (_answers, backend_token) = respond(&mut server, client.token, &backend);
            server.ready(backend_token, Ready::READABLE);
            let heard = client.hears_to_the_end().expect("the end, not a reset");
            assert_eq!(heard.matches("HTTP/1.1 200 OK").count(), 2, "{heard}");
            assert_eq!(heard.matches("Connection: close").count(), 1, "{heard}");
        }
    }

    /// Hold that the connections of `clients`, all from this host, are the ones that count for
    /// their address and for their network, once each, and that the counters hold nothing else.
    fn assert_counted(server: &Server, clients: &[Token], case: &str) {
        let sessions = server.sessions.borrow();
        let expected = |source: [u8; 4]| match clients.len() {
            0 => HashMap::new(),
            count => {
                let counts = HashMap::from([(IpAddr::from(source), count)]);
                HashMap::from([("http1".into(), counts)])
            }
        };
        let addresses = &sessions.connections_per_cluster_ip;
        assert_eq!(addresses, &expected([127, 0, 0, 1]), "{case}: the address");
        let networks = &sessions.connections_per_cluster_subnet;
        assert_eq!(networks, &expected([127, 0, 0, 0]), "{case}: the network");
        let clients: HashSet<Token> = clients.iter().copied().collect();
        for tracks in [&sessions.cluster_ip_tracks, &sessions.cluster_subnet_tracks] {
            let counted: HashSet<Token> = tracks.keys().copied().collect();
            assert_eq!(counted, clients, "{case}: who counts");
        }
    }

    /// A connection that a stop leaves idle gives its place back once, however many passes
    /// find it idle, and takes one again with its next request. Another one from the same
    /// address, with a request under way, counts all along. Without a stop, an idle
    /// connection keeps its place. Without a drain, it keeps it until it closes.
    ///
    /// To SEE THIS RED: in `Worker::shut_down_sessions`, give back the place of every
    /// session, or do so in `Worker::turn`. In `SessionManager::untrack_all_cluster_ip`
    /// (`crates/proto/src/admission/sessions.rs`), count two connections less for one.
    #[test]
    fn a_connection_that_a_stop_leaves_idle_counts_again_with_its_next_request() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Next {
            Nothing,
            NoDrain,
            Asks,
            AsksTooLate,
        }

        fn asks(server: &mut Server, client: &mut StdTcpStream, token: Token) {
            let request = b"GET / HTTP/1.1\r\nHost: first.test\r\n\r\n";
            client.write_all(request).expect("room for it");
            deliver_together(server, &[token]);
        }
        fn is_there(server: &Server, token: Token) -> bool {
            http_session_tokens(server).contains(&token.0)
        }
        /// The backend answers, and the connection of the client closes behind it.
        fn ends(server: &mut Server, token: Token, backend: &mut (StdTcpStream, Token)) {
            let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
            server.ready(backend.1, Ready::WRITABLE);
            backend.0.write_all(answer).expect("room for it");
            server.ready(backend.1, Ready::READABLE);
            server.shut_down_sessions();
            assert!(!is_there(server, token), "its last answer is sent");
        }

        for next in [Next::Nothing, Next::NoDrain, Next::Asks, Next::AsksTooLate] {
            let case = |step: &str| format!("{next:?}, {step}");
            let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
            let (mut server, listen, address) = http_worker(8 * BUFFERS_PER_SESSION, 100, false);
            {
                let mut sessions = server.sessions.borrow_mut();
                sessions.max_connections_per_ip = 2;
                sessions.max_connections_per_subnet = 2;
                sessions.subnet_ipv4_prefix = 24;
            }
            let drain = (next == Next::NoDrain).then_some(0);
            set_drain(&mut server, address, drain);
            let listener = add_first_backend(&mut server, address);
            let accept = |server: &Server, token| {
                let backend_token = backend_of(server, token);
                (listener.connection(backend_token), backend_token)
            };

            let (mut client, busy) = connect_new_session(&mut server, listen, address);
            assert_counted(&server, &[], &case("nobody has asked"));
            asks(&mut server, &mut client, busy);
            let mut busy_backend = accept(&server, busy);
            assert_counted(&server, &[busy], &case("one asks"));
            let (mut client, idle) = connect_new_session(&mut server, listen, address);
            let mut kept = serve_at_first(&mut server, &mut client, idle, &listener);
            let (mut other_client, other) = connect_new_session(&mut server, listen, address);
            for _ in 0..3 {
                assert_counted(&server, &[busy, idle], &case("idle, without a stop"));
                turn_to(&mut server, &[idle, busy]);
            }
            assert_counted(&server, &[busy, idle], &case("idle, without a stop"));

            server.shutting_down = Some("test-soft-stop".to_owned());
            server.soft_stop_at = Some(clock::now());
            for pass in 1..=3 {
                assert!(!server.shut_down_sessions(), "{next:?}: someone stays");
                assert_counted(&server, &[busy], &case(&format!("pass {pass}")));
                let stays = next != Next::NoDrain;
                assert_eq!(is_there(&server, idle), stays, "{next:?}, pass {pass}");
            }
            match next {
                Next::NoDrain => {}
                Next::Nothing => {
                    clock.advance(Duration::from_secs(5));
                    server.heard = turn::Heard::as_of(clock::now());
                    server.shut_down_sessions();
                }
                Next::Asks => {
                    asks(&mut server, &mut client, idle);
                    for _ in 0..3 {
                        assert_counted(&server, &[busy, idle], &case("it asks again"));
                        server.shut_down_sessions();
                    }
                    ends(&mut server, idle, &mut kept);
                }
                Next::AsksTooLate => {
                    asks(&mut server, &mut other_client, other);
                    let mut other_backend = accept(&server, other);
                    assert_counted(&server, &[busy, other], &case("its place is taken"));
                    asks(&mut server, &mut client, idle);
                    let mut status = [0; 12];
                    client.read_exact(&mut status).expect("an answer");
                    assert_eq!(&status, b"HTTP/1.1 429");
                    assert_counted(&server, &[busy, other], &case("it is refused"));
                    server.shut_down_sessions();
                    assert!(!is_there(&server, idle), "its last answer is sent");
                    assert_counted(&server, &[busy, other], &case("it is closed"));
                    ends(&mut server, other, &mut other_backend);
                }
            }
            assert!(!is_there(&server, idle), "{next:?}");
            assert_counted(&server, &[busy], &case("it is gone"));
            ends(&mut server, busy, &mut busy_backend);
            assert_counted(&server, &[], &case("nobody is left"));
        }
    }

    /// A client that was served has `drain_timeout_seconds` to send its next request, and
    /// one that has asked for nothing yet has the two seconds of
    /// `Worker::first_request_by`, whatever that option says. The worker leaves once both
    /// times are over.
    ///
    /// To SEE THIS RED: have `Mux::awaits_first_request`
    /// (`crates/proto/src/protocol/mux/mod.rs`) say so of a client that had one request, or
    /// of none. Or, in `HttpSession::soft_stop_drain` (`crates/proto/src/http.rs`), do not
    /// ask it.
    #[test]
    fn a_worker_leaves_at_the_later_deadline_of_an_idle_client_and_an_opening_one() {
        const TICK: Duration = Duration::from_millis(100);
        for (seconds, drain) in [(Some(0), 0), (Some(1), 1), (Some(3), 3), (None, 5)] {
            let clock = clock::GivenClock::new(Instant::now(), std::time::SystemTime::now());
            let (mut server, listen, address) = http_worker(4 * BUFFERS_PER_SESSION, 100, false);
            set_drain(&mut server, address, seconds);
            let backend = add_first_backend(&mut server, address);
            let (mut idle, idle_token) = connect_new_session(&mut server, listen, address);
            let _kept = serve_at_first(&mut server, &mut idle, idle_token, &backend);
            let (mut opening, opening_token) = connect_new_session(&mut server, listen, address);
            speak(&mut server, &mut opening, opening_token);

            server.shutting_down = Some("test-soft-stop".to_owned());
            server.soft_stop_at = Some(clock::now());
            let (mut idle_for, mut opening_for) = (None, None);
            let mut waited = Duration::ZERO;
            let left_after = loop {
                server.heard = turn::Heard::as_of(clock::now());
                let leaves = server.shut_down_sessions();
                let is_there = http_session_tokens(&server);
                for (token, time) in [
                    (idle_token, &mut idle_for),
                    (opening_token, &mut opening_for),
                ] {
                    if !is_there.contains(&token.0) {
                        time.get_or_insert(waited);
                    }
                }
                if leaves {
                    break waited;
                }
                assert!(waited < Duration::from_secs(10), "{seconds:?}: it stays");
                clock.advance(TICK);
                waited += TICK;
            };
            let drain = Duration::from_secs(drain);
            assert_eq!(idle_for, Some(drain), "{seconds:?}: the idle client");
            assert_eq!(opening_for, Some(FIRST_REQUEST_GRACE), "{seconds:?}");
            assert_eq!(left_after, drain.max(FIRST_REQUEST_GRACE), "{seconds:?}");
        }
    }

    /// With `evict_on_queue_full`, a session that is still being admitted may
    /// have active ones closed for it. It is one itself, and must stay.
    #[test]
    fn with_the_knob_a_session_is_not_closed_to_make_room_for_itself() {
        let (mut server, listen, address) = http_worker(BUFFERS_PER_SESSION, 100, true);
        let _backend = add_http2_backend(&mut server, address);
        let (mut client, token) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);

        let mut status = [0; 12];
        client
            .read_exact(&mut status)
            .expect("the worker must answer");
        assert_eq!(&status, b"HTTP/1.1 503", "no one else holds a buffer");
    }

    /// A client whose session holds all it needs closes no one: on a worker
    /// that is full without an attack, each request of an open connection
    /// would otherwise close the clients that have just connected.
    #[test]
    fn a_client_that_needs_no_buffer_closes_no_silent_session() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let (mut client, token) = connect_new_session(&mut server, listen, address);
        next_turn(&mut server);
        let (mut silent, _) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        server.ready(token, Ready::WRITABLE);

        let mut status = [0; 12];
        client
            .read_exact(&mut status)
            .expect("the worker must answer");
        assert_eq!(&status, b"HTTP/1.1 404", "the worker has no frontend");
        assert!(!closed_by_the_worker(&mut silent));
    }

    /// Nor does a request that takes the stream slot of an earlier one.
    #[test]
    fn a_stream_in_a_recycled_slot_closes_no_silent_session() {
        let (mut server, listen, address) = http_worker(1 + TWO_SESSIONS, 100, false);
        let (h2c_listen, h2c_address) = add_http_listener(&mut server, |listener| {
            listener.with_h2c_prior_knowledge(true);
        });
        let (mut client, token) = connect_new_session(&mut server, h2c_listen, h2c_address);
        client
            .write_all(&[H2_PREFACE, H2_GET].concat())
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        assert_eq!(
            buffers_of(&server, token),
            Some(1 + BUFFERS_PER_SESSION),
            "precondition: the first stream, answered 404, left its slot"
        );
        let (mut silent, _) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        let mut second = H2_GET.to_vec();
        second[8] = 3;
        client
            .write_all(&second)
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);

        assert_eq!(buffers_of(&server, token), Some(1 + BUFFERS_PER_SESSION));
        assert!(!closed_by_the_worker(&mut silent));
    }

    /// Nor does writing to a client, or reading what its backend answers, even
    /// where the client's next stream would lack buffers.
    #[test]
    fn only_what_a_client_sends_closes_silent_sessions() {
        let (mut server, listen, address) = http_worker(2 + TWO_SESSIONS, 100, false);
        let (h2c_listen, h2c_address) = add_http_listener(&mut server, |listener| {
            listener.with_h2c_prior_knowledge(true);
        });
        let _backend = add_http2_backend(&mut server, h2c_address);
        let (mut client, token) = connect_new_session(&mut server, h2c_listen, h2c_address);
        client
            .write_all(&[H2_PREFACE, H2_GET].concat())
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        assert_eq!(
            buffers_of(&server, token),
            Some(2 + BUFFERS_PER_SESSION),
            "precondition: the stream waits for its backend"
        );
        let backend_token = server
            .sessions
            .borrow()
            .slab
            .iter()
            .find(|(key, session)| *key != token.0 && session.borrow().frontend_token() == token)
            .map(|(key, _)| Token(key))
            .expect("the session must be connected to its backend");
        let (mut silent, _) = connect_new_session(&mut server, listen, address);
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        next_turn(&mut server);
        server.ready(token, Ready::WRITABLE);
        server.ready(backend_token, Ready::READABLE);

        assert!(server.starved_sessions.is_empty());
        assert!(!closed_by_the_worker(&mut silent));
    }

    /// The slab key of the backend connection that the session of `token` holds.
    fn backend_of(server: &Server, token: Token) -> Token {
        server
            .sessions
            .borrow()
            .slab
            .iter()
            .find(|(key, session)| *key != token.0 && session.borrow().frontend_token() == token)
            .map(|(key, _)| Token(key))
            .expect("the session must be connected to its backend")
    }

    /// A session held back until the end of the poll finds its buffers although
    /// its backend has an event in the same poll too.
    ///
    /// To SEE THIS RED: in `Worker::ready`, run a session held back for the
    /// event of its backend; the stream is refused.
    #[test]
    fn an_event_of_its_backend_does_not_run_a_session_held_back() {
        let (mut server, listen, address) =
            http_worker(2 + BUFFERS_PER_SESSION + TWO_SESSIONS, 100, false);
        let (h2c_listen, h2c_address) = add_http_listener(&mut server, |listener| {
            listener.with_h2c_prior_knowledge(true);
        });
        let _backend = add_http2_backend(&mut server, h2c_address);
        let (mut client, token) = connect_new_session(&mut server, h2c_listen, h2c_address);
        client
            .write_all(&[H2_PREFACE, H2_GET].concat())
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        assert_eq!(
            buffers_of(&server, token),
            Some(2 + BUFFERS_PER_SESSION),
            "precondition: the first stream waits for its backend"
        );
        let backend_token = backend_of(&server, token);
        let _silent: Vec<StdTcpStream> = (0..2)
            .map(|_| connect_new_session(&mut server, listen, address).0)
            .collect();
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        let mut second = H2_GET.to_vec();
        second[8] = 3;
        client
            .write_all(&second)
            .expect("the test client must write");
        next_turn(&mut server);
        server.ready(token, Ready::READABLE);
        server.ready(backend_token, Ready::WRITABLE);
        assert_eq!(server.starved_sessions.len(), 1, "it must wait once");
        server.run_starved_sessions();

        assert_eq!(
            buffers_of(&server, token),
            Some(2 + TWO_SESSIONS),
            "the second stream must have been opened"
        );
    }

    /// A session stops reading its client when it has nowhere to put what it
    /// reads, and goes on when its backend has taken some of it. The stream that
    /// was waiting behind an upload finds its buffers then too, although
    /// the client sends nothing more.
    ///
    /// To SEE THIS RED: in `Worker::ready`, hold a session back only for what its
    /// client has just sent; the second stream is refused.
    #[test]
    fn a_stream_behind_an_upload_gets_the_buffers_of_silent_sessions() {
        /// The largest payload an HTTP/2 frame may have: with the head of its
        /// request, more than one buffer holds.
        const UPLOAD: usize = 16_384;
        const H2_POST: &[u8] = b"\x00\x00\x0e\x01\x04\x00\x00\x00\x01\x83\x86\x84\x41\x09localhost";
        const H2_DATA: &[u8] = b"\x00\x40\x00\x00\x00\x00\x00\x00\x01";
        const H2_SETTINGS: &[u8] = b"\x00\x00\x00\x04\x00\x00\x00\x00\x00";

        let (mut server, listen, address) =
            http_worker(2 + BUFFERS_PER_SESSION + TWO_SESSIONS, 100, false);
        let (h2c_listen, h2c_address) = add_http_listener(&mut server, |listener| {
            listener.with_h2c_prior_knowledge(true);
        });
        let backend = add_http2_backend(&mut server, h2c_address);
        let (mut client, token) = connect_new_session(&mut server, h2c_listen, h2c_address);
        let mut second = H2_GET.to_vec();
        second[8] = 3;
        client
            .write_all(&[H2_PREFACE, H2_POST, H2_DATA, &[0; UPLOAD], &second].concat())
            .expect("the test client must write");
        deliver_together(&mut server, &[token]);
        assert_eq!(
            buffers_of(&server, token),
            Some(2 + BUFFERS_PER_SESSION),
            "precondition: the upload does not fit, and the second stream is behind it"
        );
        let backend_token = backend_of(&server, token);
        server.ready(backend_token, Ready::WRITABLE);
        let (mut backend, _) = backend.accept().expect("the worker must connect");
        backend
            .write_all(H2_SETTINGS)
            .expect("the test backend must write");
        let _silent: Vec<StdTcpStream> = (0..2)
            .map(|_| connect_new_session(&mut server, listen, address).0)
            .collect();
        assert_eq!(server.pool.borrow().available(), 0, "precondition");

        // The backend is ready for requests, and takes the first one.
        next_turn(&mut server);
        server.ready(backend_token, Ready::READABLE);
        server.run_starved_sessions();

        assert_eq!(
            buffers_of(&server, token),
            Some(2 + TWO_SESSIONS),
            "the second stream must have been opened"
        );
    }

    /// Whatever makes a session run, the pool has the buffers that what its
    /// client sent may take, for as long as silent sessions hold some.
    ///
    /// To SEE THIS RED: call `turn::run` in place of `Worker::serve`, in
    /// `Worker::resume` or in `Worker::settle`.
    #[test]
    fn a_session_finds_its_buffers_whatever_makes_it_run() {
        /// A session whose client opened a stream that it has not read yet. It
        /// takes nothing, and notes what the pool has left when it runs.
        struct Unread {
            token: Token,
            pool: Rc<RefCell<Pool>>,
            found: Rc<Cell<Option<usize>>>,
        }
        impl ProxySession for Unread {
            fn protocol(&self) -> Protocol {
                Protocol::HTTP
            }
            fn ready(&mut self, _session: Rc<RefCell<dyn ProxySession>>) -> SessionIsToBeClosed {
                self.found.set(Some(self.pool.borrow().available()));
                false
            }
            fn needs_ready_pass(&self) -> bool {
                true
            }
            fn buffers_to_serve(&self, _http2_backends: bool) -> usize {
                BUFFERS_PER_SESSION
            }
            fn frontend_token(&self) -> Token {
                self.token
            }
            fn last_event(&self) -> Instant {
                Instant::now()
            }
            fn timeout(&mut self, _token: Token) -> SessionIsToBeClosed {
                false
            }
            fn shutting_down(&mut self) -> SessionIsToBeClosed {
                true
            }
            fn update_readiness(&mut self, _token: Token, _events: Ready) {}
            fn close(&mut self) {}
            fn print_session(&self) {}
        }

        type Run = fn(&mut Server, Token);
        let runs: [(&str, Run); 4] = [
            ("what its client sends", |server, token| {
                server.ready(token, Ready::READABLE);
                server.run_starved_sessions();
            }),
            ("room for what it writes", |server, token| {
                server.ready(token, Ready::WRITABLE);
                server.run_starved_sessions();
            }),
            ("a yield", |server, token| {
                let mut yielded = SessionQueue::default();
                yielded.push(&server.sessions.borrow().slab[token.0]);
                server.resume_yielded_sessions(yielded);
            }),
            ("a timeout", |server, token| server.timeout(token)),
        ];
        for (reason, run) in runs {
            let (mut server, listen, address) = http_worker(BUFFERS_PER_SESSION, 100, false);
            let found = Rc::new(Cell::new(None));
            let token = {
                let mut sessions = server.sessions.borrow_mut();
                sessions.incr();
                let entry = sessions.slab.vacant_entry();
                let token = Token(entry.key());
                entry.insert(Rc::new(RefCell::new(Unread {
                    token,
                    pool: server.pool.clone(),
                    found: found.clone(),
                })));
                token
            };
            let (mut silent, _) = connect_new_session(&mut server, listen, address);
            assert_eq!(server.pool.borrow().available(), 0, "precondition");
            next_turn(&mut server);

            run(&mut server, token);

            assert_eq!(
                found.get(),
                Some(BUFFERS_PER_SESSION),
                "the buffers a session finds when it runs for {reason}"
            );
            assert!(closed_by_the_worker(&mut silent));
        }
    }

    /// A worker that is stopping takes no new client, and closes no one for
    /// those it has, whenever in the poll the order came.
    #[test]
    fn a_stop_ordered_with_the_same_poll_closes_no_silent_session() {
        let (mut server, listen, address) = http_worker(BUFFERS_PER_SESSION, 100, false);
        let (proxy_listen, proxy_address) = add_http_listener(&mut server, |listener| {
            listener.with_expect_proxy(true);
        });
        let (mut client, token) = connect_new_session(&mut server, proxy_listen, proxy_address);
        let (mut silent, _) = connect_new_session(&mut server, listen, address);
        client
            .write_all(PROXY_HEADER)
            .expect("the test client must write");
        next_turn(&mut server);
        server.ready(token, Ready::READABLE);
        assert_eq!(server.starved_sessions.len(), 1, "precondition");

        server.shutting_down = Some("test-soft-stop".to_owned());
        server.run_starved_sessions();

        assert!(!closed_by_the_worker(&mut silent));
    }

    /// Sessions that have spoken keep their buffers without
    /// `evict_on_queue_full`, and give them back with it: a connection that is
    /// still being admitted is owed what a new one gets at the accept gate.
    #[test]
    fn a_client_admitted_without_buffers_evicts_active_sessions_only_with_the_knob() {
        for knob in [false, true] {
            let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, knob);
            let (proxy_listen, proxy_address) = add_http_listener(&mut server, |listener| {
                listener.with_expect_proxy(true);
            });
            let (mut client, token) = connect_new_session(&mut server, proxy_listen, proxy_address);
            let mut active: Vec<StdTcpStream> = (0..2)
                .map(|_| {
                    let (mut client, token) = connect_new_session(&mut server, listen, address);
                    speak(&mut server, &mut client, token);
                    client
                })
                .collect();
            assert_eq!(server.pool.borrow().available(), 0, "precondition");
            let evicted_before = local_count(names::sessions::EVICTED);

            client
                .write_all(PROXY_HEADER)
                .expect("the test client must write");
            deliver_together(&mut server, &[token]);

            let evicted = local_count(names::sessions::EVICTED) - evicted_before;
            assert_eq!(closed_by_the_worker(&mut client), !knob, "knob: {knob}");
            assert_eq!(
                active
                    .iter_mut()
                    .filter_map(|a| closed_by_the_worker(a).then_some(()))
                    .count(),
                evicted as usize
            );
            assert_eq!(evicted > 0, knob, "knob: {knob}");
        }
    }

    /// A worker whose pool is short because its clients are at work looks for
    /// silent sessions once, then runs its sessions as they come until it takes
    /// a new connection.
    #[test]
    fn a_short_pool_without_silent_sessions_holds_no_session_back() {
        let (mut server, listen, address) = http_worker(TWO_SESSIONS, 100, false);
        let (proxy_listen, proxy_address) = add_http_listener(&mut server, |listener| {
            listener.with_expect_proxy(true);
        });
        let (mut client, token) = connect_new_session(&mut server, proxy_listen, proxy_address);
        let active = [(); 2].map(|()| {
            let (mut client, token) = connect_new_session(&mut server, listen, address);
            speak(&mut server, &mut client, token);
            (client, token)
        });
        assert_eq!(server.pool.borrow().available(), 0, "precondition");
        client
            .write_all(&PROXY_HEADER[..12])
            .expect("the test client must write");

        server.ready(token, Ready::READABLE);
        assert_eq!(server.starved_sessions.len(), 1, "a look is due");
        server.run_starved_sessions();
        assert!(
            server.admission.no_silent_holder,
            "the look found no silent session"
        );

        server.ready(token, Ready::READABLE);
        assert!(server.starved_sessions.is_empty(), "nothing can be closed");

        server.shut_down_sessions_by_frontend_tokens(HashSet::from([active[0].1]));
        let _silent = connect_new_session(&mut server, listen, address);
        server.ready(token, Ready::READABLE);
        assert_eq!(
            server.starved_sessions.len(),
            1,
            "the new session is silent, and holds the buffers this one needs"
        );
    }

    #[test]
    fn oldest_candidates_takes_the_earliest_instants() {
        let start = Instant::now();
        let mut candidates: Vec<(Token, Instant)> = [5u64, 1, 4, 2, 3]
            .iter()
            .map(|&offset| {
                (
                    Token(offset as usize),
                    start + Duration::from_millis(offset),
                )
            })
            .collect();
        let mut taken: Vec<usize> = oldest_candidates(&mut candidates, 2)
            .iter()
            .map(|&(token, _)| token.0)
            .collect();
        taken.sort_unstable();
        assert_eq!(taken, vec![1, 2]);
        assert_eq!(oldest_candidates(&mut candidates, 10).len(), 5);
        assert!(oldest_candidates(&mut candidates, 0).is_empty());
        assert!(oldest_candidates(&mut [], 3).is_empty());
    }

    /// The sessions one eviction round of `server` closes at most.
    fn eviction_batch(server: &Server) -> usize {
        let pool_capacity = server.worker_facts().pool_capacity;
        server.sessions.borrow().eviction_batch(pool_capacity)
    }

    /// The batch is 1% of what the worker can hold, the pool included.
    #[test]
    fn the_eviction_batch_follows_the_lower_of_the_cap_and_the_pool() {
        // 1000 buffers back 500 sessions under a cap of 10000.
        let (server, _, _) = http_worker(1000, 10_000, false);
        assert_eq!(eviction_batch(&server), 5);
        // The cap is the lower one.
        let (server, _, _) = http_worker(1000, 200, false);
        assert_eq!(eviction_batch(&server), 2);
        // Never below one.
        let (server, _, _) = http_worker(TWO_SESSIONS, 2, false);
        assert_eq!(eviction_batch(&server), 1);
        // The system refused the memory for more than the first buffers.
        let (server, _, _) = http_worker(1000, 10_000, false);
        let _held = server.pool.borrow_mut().checkout();
        server.pool.borrow_mut().refuse_growth();
        assert_eq!(eviction_batch(&server), 1);
    }
}

/// What a worker asks of its runtime for the default certificates.
#[cfg(test)]
mod default_certificates_tests {
    use std::{
        cell::Cell,
        io::{self, ErrorKind},
    };

    use mio::net::UnixStream;
    use sozu_command::{
        config::ListenerBuilder, proto::command::SocketAddress, scm_socket::ScmSocket,
    };

    use super::*;
    use crate::{
        network::MioNetwork,
        testing::{ServerParts, prebuild_server, provide_port},
    };

    thread_local! {
        /// The name of each work that `Aside` was given.
        static GIVEN: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
        static REFUSES: Cell<bool> = const { Cell::new(false) };
    }

    /// The runtime of production, except that it only notes what it is given to run aside.
    struct Aside;

    impl Runtime for Aside {
        type Network = MioNetwork;
        type Channel = UnixStream;
        type Handoff = ScmSocket;

        fn run_aside(name: &'static str, _work: fn()) -> io::Result<()> {
            GIVEN.with_borrow_mut(|given| given.push(name));
            if REFUSES.get() {
                return Err(ErrorKind::WouldBlock.into());
            }
            Ok(())
        }
    }

    fn https_listener() -> HttpsListenerConfig {
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let listener = ListenerBuilder::new_https(address).to_tls(None);
        listener.expect("an HTTPS listener")
    }

    /// A worker, which has an HTTPS listener from the start if `with_https`.
    fn worker(with_https: bool) -> Worker<Aside> {
        let ServerParts {
            registry,
            sessions,
            pool,
            backends,
            server_scm_socket,
            server_config,
            ..
        } = prebuild_server(16, 16384, true).expect("the parts of a worker");
        let (_main, channel) = Channel::generate(1000, 10000).expect("a channel");
        let https = with_https.then(|| {
            let network = clone_network(&registry).expect("a network");
            let mut https =
                https::HttpsProxy::new(network, sessions.clone(), pool.clone(), backends.clone());
            let token = sessions
                .borrow_mut()
                .insert_listener_slot(Protocol::HTTPSListen);
            https.add_listener(https_listener(), token).expect("added");
            https
        });
        Worker::new(
            registry,
            channel,
            server_scm_socket,
            sessions,
            pool,
            backends,
            None,
            https,
            None,
            server_config,
            None,
            false,
        )
        .expect("a worker")
    }

    fn given() -> usize {
        GIVEN.with_borrow(|given| {
            assert!(given.iter().all(|&name| name == "default-certs"));
            given.len()
        })
    }

    /// The worker answers the order that adds its first HTTPS listener, and leaves the
    /// certificates to its runtime. It does so once, or again with the next listener after a
    /// refusal, and never for a listener that serves no certificate.
    ///
    /// TO SEE THIS RED: in `Worker::prepare_default_certificates`, drop the early return, or
    /// set `default_certificates_prepared` whatever the runtime answers.
    #[test]
    fn a_worker_has_its_default_certificates_generated_aside_once() {
        let mut worker = worker(false);
        let address = SocketAddress::new_v4(127, 0, 0, 1, provide_port());
        let http = ListenerBuilder::new_http(address).to_http(None);
        let added = worker.notify_add_http_listener("http", http.expect("an HTTP listener"));
        assert_eq!(added.status, ResponseStatus::Ok as i32, "{added:?}");
        assert_eq!(given(), 0, "an HTTP listener serves no certificate");

        for (refuses, expected) in [(true, 1), (false, 2), (false, 2)] {
            REFUSES.set(refuses);
            let added = worker.notify_add_https_listener("https", https_listener());
            assert_eq!(added.status, ResponseStatus::Ok as i32, "{added:?}");
            assert_eq!(given(), expected, "refuses: {refuses}");
        }
    }

    /// A program that links the library can give a worker its HTTPS listener ready-made, as
    /// `start_https_worker` (`crates/runtime-mio/src/workers.rs`) does.
    ///
    /// TO SEE THIS RED: in `Worker::new`, do not call `prepare_default_certificates`.
    #[test]
    fn a_worker_made_with_an_https_listener_has_them_generated_too() {
        let _worker = worker(true);
        assert_eq!(given(), 1);
    }
}
