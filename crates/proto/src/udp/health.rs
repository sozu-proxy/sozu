//! Endpoint-bound active health checks for UDP backends (MASTER-PLAN §7).
//!
//! UDP has no reliable liveness signal of its own, so health is bound to the
//! **endpoint**, not the listener. `udp.health.mode` says how to probe it:
//!
//! - **`TCP_PROBE`**: a non-blocking TCP `connect` to a configurable `tcp_port`
//!   (default = the backend data port). Connection established ⇒ healthy;
//!   refused/timeout ⇒ unhealthy. This is the industry-standard signal
//!   (IPVS/Keepalived, HAProxy `check port`, Envoy
//!   `health_check_config.port_value`, nginx `port=`). It is a *hint*, not proof
//!   of UDP reachability — documented as such.
//! - **`UDP_PROBE`**: send `udp_probe_payload` to the backend data port, expect
//!   any reply within a timeout; silence ⇒ unhealthy. Without a payload there is
//!   nothing to send, and the backend is probed as under `TCP_PROBE`.
//!
//! Without a mode, the payload decides: `UDP_PROBE` when there is one, `TCP_PROBE`
//! otherwise.
//!
//! A cycle sends each backend one probe or the other, never both. Their results
//! count in the same streaks, and two probes that disagree would keep ending
//! each other's: a backend that is down could stay down for good.
//!
//! Results feed `Backend::health` via rise/fall hysteresis
//! ([`HealthState`](crate::backends::HealthState)), so backend **selection**
//! (`BackendMap::next_available_backend_with_key`) skips unhealthy backends.
//! **Fail-open** is inherited: when every backend reads unhealthy the selection
//! routes over the full configured set rather than black-holing, unless the
//! cluster's fail-open resolves to `false` (`Cluster.fail_open`, else the legacy
//! `udp.health.fail_open`, see `Cluster::effective_fail_open` in
//! `crates/command/src/proto/mod.rs`), in which case no new flow is admitted
//! (sozu-proxy/sozu#1986). Flows already pinned to a now-unhealthy backend stay
//! until idle-timeout (the flow table pins them; health only steers *new*
//! selections).
//!
//! Everything runs **non-blocking in the event loop** — Sōzu has no worker
//! background threads. Probes are scheduled off `probe_interval_seconds` and
//! never block the loop.
//!
//! [`UdpHealthChecker`] opens no socket and reads no clock: like the HTTP
//! `HealthChecker` (`crates/proto/src/health_check.rs`), it is handed the time and
//! the network to probe over ([`UdpProbeNetwork`]).

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fmt,
    io::{self, ErrorKind},
    net::SocketAddr,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use sozu_command::{
    proto::command::{UdpHealthConfig, UdpHealthMode},
    state::ClusterId,
};

use crate::backends::{Backend, BackendMap, publish_availability, push_health_event};
use crate::metrics::names;
use crate::probe_schedule::ProbeSchedule;
use crate::probe_tokens::ProbeTokens;
use crate::transport::{Network, Transport};
use crate::{Interest, Token};

/// Canonical log envelope tag for the UDP health prober.
macro_rules! log_context {
    () => {
        "UDP-HEALTH"
    };
}

/// A [`Network`], whose connections serve `TCP_PROBE`, that also exchanges the
/// datagrams of `UDP_PROBE`.
pub trait UdpProbeNetwork: Network {
    /// A socket that only exchanges datagrams with one backend. Dropping it
    /// closes it. The logs name it by its `Debug`.
    type Datagram: fmt::Debug;

    /// Open a socket towards `address`. Nothing is sent, so this says nothing
    /// about the backend.
    fn connect_datagram(&self, address: SocketAddr) -> io::Result<Self::Datagram>;

    /// Report under `token` each time a datagram, or an error, reaches
    /// `socket`. Edge-triggered, as [`Network::register`] is.
    fn register_datagram(&self, socket: &mut Self::Datagram, token: Token) -> io::Result<()>;

    /// Report nothing more about `socket`.
    fn deregister_datagram(&self, socket: &mut Self::Datagram) -> io::Result<()>;

    /// Send `payload` as one datagram.
    fn send(&self, socket: &Self::Datagram, payload: &[u8]) -> io::Result<usize>;

    /// Receive one datagram, cut to the size of `buffer`.
    /// `ErrorKind::WouldBlock` means that none is waiting, another error that
    /// the backend refused a datagram.
    fn recv(&self, socket: &Self::Datagram, buffer: &mut [u8]) -> io::Result<usize>;
}

/// Base of the dedicated mio token namespace for UDP health-check sockets.
/// Chosen disjoint from the HTTP `HealthChecker` range (`1 << 24`) and from
/// slab session tokens: `[BASE, BASE + CAPACITY)`.
const UDP_HEALTH_TOKEN_BASE: usize = (1 << 24) + (1 << 20);
/// Maximum concurrent in-flight UDP health probes.
const UDP_HEALTH_TOKEN_CAPACITY: usize = 1 << 16;

/// Resolved per-cluster UDP health configuration, captured from the cluster's
/// `UdpHealthConfig` (proto) at registration time so the prober does not race a
/// mid-probe reconfig.
#[derive(Clone, Debug)]
pub struct UdpHealthSettings {
    /// The port of `TCP_PROBE`; `None` = the backend data port.
    pub tcp_port: Option<u16>,
    /// Consecutive successes before a backend is marked up.
    pub rise: u32,
    /// Consecutive failures before a backend is marked down.
    pub fall: u32,
    /// Seconds between probe cycles.
    pub interval: Duration,
    /// Per-probe response timeout.
    pub timeout: Duration,
    /// The datagram that `UDP_PROBE` sends. `None` = open a TCP connection
    /// instead.
    pub udp_probe_payload: Option<Vec<u8>>,
}

impl UdpHealthSettings {
    /// Build the resolved settings from a proto `UdpHealthConfig`, applying the
    /// documented defaults (rise 2, fall 3, interval 5s, timeout 2s). A value that
    /// no probe can work with is replaced: see `unusable_values`.
    ///
    /// `fail_open` is not a probing setting and is not kept here: it decides
    /// selection, so `Worker::add_cluster` (`crates/proto/src/server.rs`) hands it to
    /// the cluster's `BackendList` through `Cluster::effective_fail_open`
    /// (`crates/command/src/proto/mod.rs`).
    pub fn from_proto(cfg: &UdpHealthConfig) -> Self {
        let is_tcp_probe = cfg.mode == Some(UdpHealthMode::TcpProbe as i32);
        let seconds = |value: Option<u32>, default: u32| {
            Duration::from_secs(u64::from(value.unwrap_or(default).max(1)))
        };
        UdpHealthSettings {
            tcp_port: cfg.tcp_port.and_then(usable_port),
            rise: cfg.rise.unwrap_or(2),
            fall: cfg.fall.unwrap_or(3),
            interval: seconds(cfg.probe_interval_seconds, 5),
            timeout: seconds(cfg.probe_timeout_seconds, 2),
            udp_probe_payload: cfg.udp_probe_payload.clone().filter(|_| !is_tcp_probe),
        }
    }
}

/// `port` when it is one, from 1 to 65535.
fn usable_port(port: u32) -> Option<u16> {
    u16::try_from(port).ok().filter(|port| *port != 0)
}

/// The values of `cfg` that no probe can work with, each as its key, the value and
/// what [`UdpHealthSettings::from_proto`] uses instead. Nothing refuses them when a
/// configuration is loaded, so the worker says it when it adds the cluster.
pub(super) fn unusable_values(
    cfg: &UdpHealthConfig,
) -> impl Iterator<Item = (&'static str, u32, &'static str)> {
    let port = cfg.tcp_port.filter(|port| usable_port(*port).is_none());
    let [interval, timeout] = [cfg.probe_interval_seconds, cfg.probe_timeout_seconds]
        .map(|seconds| seconds.filter(|seconds| *seconds == 0));
    [
        ("tcp_port", port, "the data port of each backend"),
        ("probe_interval_seconds", interval, "1 second"),
        ("probe_timeout_seconds", timeout, "1 second"),
    ]
    .into_iter()
    .filter_map(|(key, value, instead)| Some((key, value?, instead)))
}

/// A batch of backends due for probing, grouped by cluster:
/// `(cluster_id, resolved settings, [(address, incarnation)])`.
type ProbeBatch = Vec<(ClusterId, UdpHealthSettings, Vec<ProbeTarget>)>;

/// A backend due for probing: `(address, incarnation)`.
type ProbeTarget = (SocketAddr, Weak<RefCell<Backend>>);

/// The transport of an in-flight probe.
///
/// - `Tcp` is that of `TCP_PROBE`: a writable, error-free connected TCP socket is
///   the liveness hint.
/// - `Udp` is that of `UDP_PROBE`: a configured payload was sent on a connected UDP
///   socket; **any** readable reply within the timeout is the success signal,
///   silence (timeout) is failure.
enum ProbeSocket<N: UdpProbeNetwork> {
    Tcp(N::Stream),
    Udp(N::Datagram),
}

impl<N: UdpProbeNetwork> ProbeSocket<N> {
    /// Deregister the underlying socket from the network on completion.
    fn deregister(&mut self, network: &N) {
        match self {
            ProbeSocket::Tcp(s) => {
                let _ = network.deregister(s);
            }
            ProbeSocket::Udp(s) => {
                let _ = network.deregister_datagram(s);
            }
        }
    }
}

/// An in-flight non-blocking probe.
struct InFlightProbe<N: UdpProbeNetwork> {
    socket: ProbeSocket<N>,
    token: Token,
    cluster_id: ClusterId,
    /// The backend incarnation this probe was launched for; see
    /// [`UdpHealthChecker::record`] (#1821).
    backend: Weak<RefCell<Backend>>,
    started_at: Instant,
    timeout: Duration,
    rise: u32,
    fall: u32,
}

impl<N: UdpProbeNetwork> InFlightProbe<N> {
    /// When the probe is judged, answered or not.
    fn deadline(&self) -> Instant {
        self.started_at + self.timeout
    }
}

/// Timer-driven, non-blocking UDP backend health prober. Owned by `UdpProxy`;
/// driven from the server event loop exactly like the HTTP `HealthChecker`
/// (`poll` once per iteration, `ready(token)` on owned readiness).
pub struct UdpHealthChecker<N: UdpProbeNetwork> {
    /// Per-cluster resolved settings, set when an `AddCluster` carries a `udp`
    /// block with a health config.
    settings: HashMap<ClusterId, UdpHealthSettings>,
    in_flight: Vec<InFlightProbe<N>>,
    /// The clusters of `settings`.
    schedule: ProbeSchedule,
    /// The tokens of `in_flight`.
    tokens: ProbeTokens,
    ready_tokens: HashSet<Token>,
}

impl<N: UdpProbeNetwork> Default for UdpHealthChecker<N> {
    fn default() -> Self {
        UdpHealthChecker {
            settings: HashMap::new(),
            in_flight: Vec::new(),
            schedule: ProbeSchedule::default(),
            tokens: ProbeTokens::new(UDP_HEALTH_TOKEN_BASE, UDP_HEALTH_TOKEN_CAPACITY),
            ready_tokens: HashSet::new(),
        }
    }
}

impl<N: UdpProbeNetwork> UdpHealthChecker<N> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of probes in flight, each with its socket.
    pub(crate) fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    /// Register (or replace) a cluster's health settings. `None` removes them
    /// (health disabled for that cluster). When removing, in-flight probes for
    /// the cluster are **deregistered from the network before being
    /// dropped** — mirroring the completion path in `Self::progress`. Skipping
    /// the deregister (as the old code did) leaked the probe fd's registration
    /// until the socket was eventually closed, and could leave a stale token
    /// mapping in the poller.
    ///
    /// Tell the `BackendMap` that [`Self::poll`] is given too
    /// (`BackendMap::set_udp_health_prober`, `crates/proto/src/backends.rs`): this is how
    /// the prober hears of a backend that joins the cluster.
    pub fn set_cluster(
        &mut self,
        cluster_id: &str,
        settings: Option<UdpHealthSettings>,
        network: &N,
    ) {
        match settings {
            Some(s) => {
                let cluster_id = ClusterId::from(cluster_id);
                self.schedule
                    .set_interval(cluster_id.to_owned(), s.interval);
                self.settings.insert(cluster_id, s);
            }
            None => {
                self.settings.remove(cluster_id);
                self.schedule.forget(cluster_id);
                // Partition in place: deregister the probes belonging to the
                // removed cluster, keep the rest. `retain` cannot deregister
                // (the predicate gets `&`, deregister needs `&mut`), so drain +
                // refill.
                let mut kept = Vec::with_capacity(self.in_flight.len());
                for mut probe in self.in_flight.drain(..) {
                    if *probe.cluster_id == *cluster_id {
                        probe.socket.deregister(network);
                        self.tokens.give_back(probe.token);
                    } else {
                        kept.push(probe);
                    }
                }
                self.in_flight = kept;
            }
        }
    }

    /// Drop all state for a removed cluster, deregistering any in-flight probes.
    pub fn remove_cluster(&mut self, cluster_id: &str, network: &N) {
        self.set_cluster(cluster_id, None, network);
    }

    /// Whether `token` falls in the reserved UDP-health namespace.
    pub fn owns_token(&self, token: Token) -> bool {
        token.0 >= UDP_HEALTH_TOKEN_BASE
            && token.0 < UDP_HEALTH_TOKEN_BASE + UDP_HEALTH_TOKEN_CAPACITY
    }

    /// Record readiness for an owned probe socket.
    pub fn ready(&mut self, token: Token) {
        self.ready_tokens.insert(token);
    }

    /// Lend a token to a new probe, or refuse the probe when all are in flight.
    fn allocate_token(&mut self) -> Option<Token> {
        let token = self.tokens.lend();
        // A freshly allocated probe token must fall in the reserved health
        // namespace (so the proxy demuxes its readiness back to the health
        // checker).
        debug_assert!(
            token.is_none_or(|token| self.owns_token(token)),
            "allocate_token returned a token outside the health namespace"
        );
        if token.is_none() {
            error!(
                "{} token table full ({} in-flight); refusing new probe slot",
                log_context!(),
                self.in_flight.len()
            );
        }
        token
    }

    /// Whether [`Self::poll`] has nothing to do: no cluster has health
    /// configured and nothing is in flight. The event loop asks before it reads
    /// the clock.
    pub fn is_idle(&self) -> bool {
        self.settings.is_empty() && self.in_flight.is_empty()
    }

    /// One event-loop step: start due probes, progress in-flight ones. Never
    /// blocks. No-op when no cluster has health configured and nothing is in
    /// flight. `now` never goes backwards from one call to the next.
    pub fn poll(&mut self, backends: &Rc<RefCell<BackendMap>>, network: &N, now: Instant) {
        if self.is_idle() {
            return;
        }
        self.initiate(backends, network, now);
        self.progress(backends, network, now);
        #[cfg(debug_assertions)]
        self.tokens
            .check_held(self.in_flight.iter().map(|probe| probe.token));
    }

    /// Whether a probe can be sent to `backend` now. One is in flight at a time per
    /// backend incarnation: one still draining for a removed incarnation does not
    /// delay the first probe of its replacement.
    fn can_probe(&self, backend: &Rc<RefCell<Backend>>) -> bool {
        !self
            .in_flight
            .iter()
            .any(|probe| std::ptr::eq(probe.backend.as_ptr(), Rc::as_ptr(backend)))
    }

    fn initiate(&mut self, backends: &Rc<RefCell<BackendMap>>, network: &N, now: Instant) {
        for cluster_id in backends.borrow_mut().udp_probed_clusters.take_changed() {
            self.schedule.wake(&cluster_id);
        }
        let backend_map = backends.borrow();

        // Collect (cluster, settings, [(address, incarnation)]) to probe.
        let mut to_probe: ProbeBatch = Vec::new();
        for cluster_id in self.schedule.take_due(now) {
            let settings = self.settings.get(&cluster_id);
            debug_assert!(settings.is_some(), "the schedule holds the probed clusters");
            if let Some(settings) = settings
                && let Some(list) = backend_map.backends.get(&cluster_id)
            {
                let targets: Vec<ProbeTarget> = list
                    .backends
                    .iter()
                    .filter(|b| self.can_probe(b))
                    .map(|b| (b.borrow().address, Rc::downgrade(b)))
                    .collect();
                if !targets.is_empty() {
                    to_probe.push((cluster_id, settings.clone(), targets));
                }
            }
        }
        drop(backend_map);

        for (cluster_id, settings, targets) in to_probe {
            self.schedule.begin(&cluster_id, now);
            for (address, incarnation) in targets {
                let spawn = match settings.udp_probe_payload {
                    Some(_) => Self::spawn_udp_probe,
                    None => Self::spawn_tcp_probe,
                };
                spawn(
                    self,
                    backends,
                    network,
                    &cluster_id,
                    address,
                    &incarnation,
                    &settings,
                    now,
                );
            }
        }
        debug_assert!(
            self.in_flight.iter().enumerate().all(|(index, probe)| {
                let mut others = self.in_flight[..index].iter();
                !others.any(|other| Weak::ptr_eq(&other.backend, &probe.backend))
            }),
            "a backend has at most one probe in flight"
        );
        #[cfg(debug_assertions)]
        self.check_nothing_missed(&backends.borrow(), now);
    }

    /// The schedule left out no cluster that is due and has a backend to probe. This
    /// reads every cluster, as each turn did before there was a schedule.
    #[cfg(debug_assertions)]
    fn check_nothing_missed(&self, backend_map: &BackendMap, now: Instant) {
        for (cluster_id, settings) in &self.settings {
            let is_due = self
                .schedule
                .last(cluster_id)
                .is_none_or(|last| last != now && now.duration_since(last) >= settings.interval);
            let list = backend_map.backends.get(cluster_id);
            let mut backends = list.iter().flat_map(|list| &list.backends);
            debug_assert!(
                !is_due || !backends.any(|backend| self.can_probe(backend)),
                "{cluster_id} is due, and it has a backend to probe"
            );
        }
    }

    /// Spawn one TCP probe (`TCP_PROBE`) toward `tcp_port` (override) or the
    /// backend data port. Failure to connect/register records a failure straight
    /// away (no in-flight slot).
    #[allow(clippy::too_many_arguments)]
    fn spawn_tcp_probe(
        &mut self,
        backends: &Rc<RefCell<BackendMap>>,
        network: &N,
        cluster_id: &str,
        address: SocketAddr,
        incarnation: &Weak<RefCell<Backend>>,
        settings: &UdpHealthSettings,
        now: Instant,
    ) {
        let probe_addr = match settings.tcp_port {
            Some(port) => SocketAddr::new(address.ip(), port),
            None => address,
        };
        let record_failure = || {
            Self::record(
                backends,
                cluster_id,
                incarnation,
                false,
                settings.rise,
                settings.fall,
            )
        };
        let mut stream = match network.dial(probe_addr, None) {
            Ok(stream) => stream,
            Err(_) => return record_failure(),
        };
        let Some(token) = self.allocate_token() else {
            return record_failure();
        };
        if network
            .register(&mut stream, token, Interest::WRITABLE)
            .is_err()
        {
            self.tokens.give_back(token);
            return record_failure();
        }
        self.in_flight.push(InFlightProbe {
            socket: ProbeSocket::Tcp(stream),
            token,
            cluster_id: cluster_id.into(),
            backend: incarnation.to_owned(),
            started_at: now,
            timeout: settings.timeout,
            rise: settings.rise,
            fall: settings.fall,
        });
    }

    /// Spawn one datagram probe (`UDP_PROBE`): a connected non-blocking UDP
    /// socket to the backend data port, the configured payload sent once, and
    /// readability armed so any reply wakes [`Self::progress`]. A send
    /// or socket-setup error records a failure immediately; silence is failed by
    /// the timeout in `progress`.
    #[allow(clippy::too_many_arguments)]
    fn spawn_udp_probe(
        &mut self,
        backends: &Rc<RefCell<BackendMap>>,
        network: &N,
        cluster_id: &str,
        address: SocketAddr,
        incarnation: &Weak<RefCell<Backend>>,
        settings: &UdpHealthSettings,
        now: Instant,
    ) {
        let Some(payload) = settings.udp_probe_payload.as_deref() else {
            return;
        };
        let record_failure = || {
            Self::record(
                backends,
                cluster_id,
                incarnation,
                false,
                settings.rise,
                settings.fall,
            )
        };
        // This probe always targets the backend data port (the UDP service),
        // never `tcp_port`, which is an override for the TCP probe only.
        let mut socket = match network.connect_datagram(address) {
            Ok(socket) => socket,
            Err(_) => return record_failure(),
        };
        // Best-effort send of the probe payload. `WouldBlock` is treated as a
        // soft failure to send (rare on a fresh connected socket); a hard error
        // (e.g. immediate ECONNREFUSED) is a failure signal.
        match network.send(&socket, payload) {
            Ok(_) => {}
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => return record_failure(),
            Err(_) => return record_failure(),
        }
        let Some(token) = self.allocate_token() else {
            return record_failure();
        };
        if network.register_datagram(&mut socket, token).is_err() {
            self.tokens.give_back(token);
            return record_failure();
        }
        self.in_flight.push(InFlightProbe {
            socket: ProbeSocket::Udp(socket),
            token,
            cluster_id: cluster_id.into(),
            backend: incarnation.to_owned(),
            started_at: now,
            timeout: settings.timeout,
            rise: settings.rise,
            fall: settings.fall,
        });
    }

    /// When the first of the probes in flight has to be judged, as
    /// `HealthChecker::next_deadline` (`crates/proto/src/health_check.rs`) says for the
    /// other checks.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.in_flight.iter().map(InFlightProbe::deadline).min()
    }

    fn progress(&mut self, backends: &Rc<RefCell<BackendMap>>, network: &N, now: Instant) {
        let ready = std::mem::take(&mut self.ready_tokens);
        let mut completed: Vec<(usize, bool)> = Vec::new();

        for (idx, probe) in self.in_flight.iter_mut().enumerate() {
            // Read once more before it is judged, as `HealthChecker` does
            // (`crates/proto/src/health_check.rs`): the reply waits in the socket when the
            // worker was held up.
            let is_late = now >= probe.deadline();
            if !is_late && !ready.contains(&probe.token) {
                continue;
            }
            let success = match &mut probe.socket {
                // `connect_outcome` returns `Ok(true)` once connected, `Ok(false)`
                // while the 3-way handshake is still in progress (early/spurious
                // readiness), and `Err(_)` when the connect failed. Keep an
                // in-progress connect in flight until a later edge or timeout.
                ProbeSocket::Tcp(stream) => match stream.connect_outcome() {
                    Ok(true) => true,
                    Ok(false) if !is_late => continue,
                    Ok(false) | Err(_) => false,
                },
                // ANY readable reply on the connected UDP probe socket is success; a
                // `WouldBlock` here means the readiness was spurious (no datagram
                // yet) — leave it in flight to either read a reply on a later edge or
                // time out.
                ProbeSocket::Udp(socket) => {
                    let mut scratch = [0u8; 16];
                    match network.recv(socket, &mut scratch) {
                        Ok(_) => true,
                        Err(ref e) if e.kind() == ErrorKind::WouldBlock && !is_late => continue,
                        // Too late, or a refusal: a connected UDP socket surfaces a
                        // prior ICMP port-unreachable as ECONNREFUSED on recv → failure.
                        Err(_) => false,
                    }
                }
            };
            completed.push((idx, success));
        }

        completed.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        for (idx, success) in completed {
            let mut probe = self.in_flight.swap_remove(idx);
            probe.socket.deregister(network);
            self.tokens.give_back(probe.token);
            Self::record(
                backends,
                &probe.cluster_id,
                &probe.backend,
                success,
                probe.rise,
                probe.fall,
            );
            self.schedule.wake(&probe.cluster_id);
        }
    }

    /// Apply a probe result to the `HealthState` of the backend
    /// `incarnation` it was launched for, with rise/fall hysteresis, log +
    /// count transitions, tell the readers of the events, and re-evaluate cluster
    /// availability so fail-open /
    /// recovery transitions surface. A result whose incarnation left the
    /// cluster (removed, or replaced by a re-add of the same id and address)
    /// is dropped; it never lands on a sibling at the same address nor on the
    /// replacement (#1821).
    fn record(
        backends: &Rc<RefCell<BackendMap>>,
        cluster_id: &str,
        incarnation: &Weak<RefCell<Backend>>,
        success: bool,
        rise: u32,
        fall: u32,
    ) {
        let mut backend_map = backends.borrow_mut();
        let Some(list) = backend_map.backends.get_mut(cluster_id) else {
            return;
        };
        let Some(backend_ref) = list.find_incarnation(incarnation) else {
            debug!(
                "{} dropping a result for a backend no longer in cluster {}",
                log_context!(),
                cluster_id
            );
            return;
        };
        let mut backend = backend_ref.borrow_mut();
        let backend_id = backend.backend_id.to_owned();
        let address = backend.address;
        if success {
            if backend.health.record_success(rise) {
                info!(
                    "{} backend {} at {} marked UP (cluster {})",
                    log_context!(),
                    backend_id,
                    address,
                    cluster_id
                );
                incr!(names::udp::BACKEND_HEALTH);
                publish_availability(&backend, Some(cluster_id), None);
                push_health_event(&backend, cluster_id);
            }
        } else if backend.health.record_failure(fall) {
            warn!(
                "{} backend {} at {} marked DOWN (cluster {})",
                log_context!(),
                backend_id,
                address,
                cluster_id
            );
            incr!(names::udp::BACKEND_HEALTH);
            publish_availability(&backend, Some(cluster_id), None);
            push_health_event(&backend, cluster_id);
        }
        drop(backend);
        backend_map.record_cluster_availability(cluster_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backends::HealthState, network::MioNetwork};

    /// The prober of a worker.
    type UdpHealthChecker = super::UdpHealthChecker<MioNetwork>;

    #[test]
    fn hysteresis_rise_fall() {
        // rise=2, fall=3: a single failure does not flip a healthy backend, and
        // a single success does not flip an unhealthy one.
        let mut state = HealthState::default();
        assert!(state.is_healthy());
        assert!(!state.record_failure(3));
        assert!(!state.record_failure(3));
        assert!(state.is_healthy());
        assert!(state.record_failure(3));
        assert!(!state.is_healthy());
        assert!(!state.record_success(2));
        assert!(state.record_success(2));
        assert!(state.is_healthy());
    }

    #[test]
    fn token_namespace_is_disjoint_and_owned() {
        let hc = UdpHealthChecker::new();
        assert!(hc.owns_token(Token(UDP_HEALTH_TOKEN_BASE)));
        assert!(hc.owns_token(Token(UDP_HEALTH_TOKEN_BASE + UDP_HEALTH_TOKEN_CAPACITY - 1)));
        assert!(!hc.owns_token(Token(UDP_HEALTH_TOKEN_BASE - 1)));
        assert!(!hc.owns_token(Token(UDP_HEALTH_TOKEN_BASE + UDP_HEALTH_TOKEN_CAPACITY)));
        // Disjoint from the HTTP HealthChecker base (1 << 24).
        assert!(!hc.owns_token(Token(1 << 24)));
    }

    #[test]
    fn settings_from_proto_defaults() {
        let cfg = UdpHealthConfig {
            mode: None,
            tcp_port: Some(5353),
            rise: None,
            fall: None,
            fail_open: None,
            udp_probe_payload: None,
            probe_interval_seconds: None,
            probe_timeout_seconds: None,
        };
        let s = UdpHealthSettings::from_proto(&cfg);
        assert_eq!(s.tcp_port, Some(5353));
        assert_eq!(s.rise, 2);
        assert_eq!(s.fall, 3);
        assert_eq!(s.interval, Duration::from_secs(5));
        assert_eq!(s.timeout, Duration::from_secs(2));
    }

    /// A value that no probe can work with is replaced, and only then does the
    /// worker have something to say about it.
    #[test]
    fn an_unusable_value_is_replaced_and_named() {
        let read = |cfg: UdpHealthConfig| {
            let settings = UdpHealthSettings::from_proto(&cfg);
            let delays = [settings.interval, settings.timeout].map(|delay| delay.as_secs());
            let named: Vec<_> = unusable_values(&cfg)
                .map(|(key, value, _)| (key, value))
                .collect();
            (settings.tcp_port, delays, named)
        };
        let port = |tcp_port| UdpHealthConfig {
            tcp_port,
            ..Default::default()
        };
        let delays = |seconds| UdpHealthConfig {
            probe_interval_seconds: Some(seconds),
            probe_timeout_seconds: Some(seconds),
            ..Default::default()
        };

        assert_eq!(read(port(None)), (None, [5, 2], vec![]));
        assert_eq!(read(port(Some(1))), (Some(1), [5, 2], vec![]));
        assert_eq!(read(port(Some(65_535))), (Some(65_535), [5, 2], vec![]));
        for value in [0, 65_536, 70_000, u32::MAX] {
            let expected = (None, [5, 2], vec![("tcp_port", value)]);
            assert_eq!(read(port(Some(value))), expected);
        }

        assert_eq!(read(delays(1)), (None, [1, 1], vec![]));
        let named = vec![("probe_interval_seconds", 0), ("probe_timeout_seconds", 0)];
        assert_eq!(read(delays(0)), (None, [1, 1], named));
    }

    #[test]
    fn udp_probe_payload_is_captured() {
        // `from_proto` must surface the payload: `initiate` sends a datagram when
        // there is one, and opens a TCP connection otherwise.
        let cfg = UdpHealthConfig {
            mode: Some(sozu_command::proto::command::UdpHealthMode::UdpProbe as i32),
            tcp_port: None,
            rise: Some(1),
            fall: Some(1),
            fail_open: None,
            udp_probe_payload: Some(b"PING".to_vec()),
            probe_interval_seconds: Some(1),
            probe_timeout_seconds: Some(1),
        };
        let s = UdpHealthSettings::from_proto(&cfg);
        assert_eq!(s.udp_probe_payload.as_deref(), Some(&b"PING"[..]));
        assert_eq!(s.tcp_port, None);
    }

    /// A cycle sends one probe to a backend, the one that its mode asks for. Two
    /// probes that disagreed would end each other's streaks.
    #[test]
    fn a_cycle_sends_the_probe_of_its_mode() {
        use crate::backends::{Backend, BackendMap};

        let cluster = "dns";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let poll = mio::Poll::new().unwrap();
        let backend_map = Rc::new(RefCell::new(BackendMap::new()));
        backend_map
            .borrow_mut()
            .add_backend(cluster, Backend::new("b1", address, None, None, None));

        for (mode, payload, is_datagram) in [
            (None, None, false),
            (None, Some("PING"), true),
            (Some(UdpHealthMode::TcpProbe), Some("PING"), false),
            (Some(UdpHealthMode::UdpProbe), Some("PING"), true),
            (Some(UdpHealthMode::UdpProbe), None, false),
        ] {
            let settings = UdpHealthSettings::from_proto(&UdpHealthConfig {
                mode: mode.map(Into::into),
                udp_probe_payload: payload.map(Into::into),
                ..Default::default()
            });
            let mut checker = UdpHealthChecker::new();
            checker.set_cluster(cluster, Some(settings), &MioNetwork::of(&poll).unwrap());

            checker.initiate(
                &backend_map,
                &MioNetwork::of(&poll).unwrap(),
                Instant::now(),
            );

            let probes = checker.in_flight.iter();
            let are_datagrams: Vec<bool> = probes
                .map(|probe| matches!(probe.socket, ProbeSocket::Udp(_)))
                .collect();
            assert_eq!(
                are_datagrams,
                [is_datagram],
                "mode {mode:?} with the payload {payload:?}"
            );
        }
    }

    /// Drive the result of a **datagram probe** through the SAME `record` path
    /// (and thus the same rise/fall hysteresis) the TCP probe uses, proving a
    /// silent backend flips DOWN and a reply flips it back UP. No real I/O: we
    /// call `record` with the success/failure a UDP probe would have produced.
    #[test]
    fn udp_probe_result_feeds_same_hysteresis() {
        use crate::backends::{Backend, BackendMap};

        let cluster = "dns";
        let address: SocketAddr = ([127, 0, 0, 1], 5353).into();
        let backend_map = Rc::new(RefCell::new(BackendMap::new()));
        backend_map
            .borrow_mut()
            .add_backend(cluster, Backend::new("b1", address, None, None, None));
        let (rise, fall) = (2u32, 3u32);
        let b1 = Rc::downgrade(&backend_map.borrow().backends[cluster].backends[0]);

        let is_healthy = |map: &Rc<RefCell<BackendMap>>| {
            let mut m = map.borrow_mut();
            let list = m.backends.get_mut(cluster).unwrap();
            let b = list.find_backend(&address).unwrap();
            b.borrow().health.is_healthy()
        };
        assert!(is_healthy(&backend_map));

        // The backend goes silent: `fall` failures flip it DOWN.
        for _ in 0..fall {
            UdpHealthChecker::record(&backend_map, cluster, &b1, false, rise, fall);
        }
        assert!(!is_healthy(&backend_map));

        // A reply arrives: `rise` successes flip it back UP (hysteresis holds —
        // one success is not enough).
        UdpHealthChecker::record(&backend_map, cluster, &b1, true, rise, fall);
        assert!(!is_healthy(&backend_map));
        UdpHealthChecker::record(&backend_map, cluster, &b1, true, rise, fall);
        assert!(is_healthy(&backend_map));
    }

    /// A backend marked DOWN, then UP, is said on the events as it is for the HTTP and TCP
    /// checks: once each time, with the backend.
    ///
    /// To SEE THIS RED: in `UdpHealthChecker::record`, drop a call of `push_health_event`.
    #[test]
    fn a_verdict_that_changes_is_an_event() {
        use sozu_command::proto::command::{Event, EventKind, response_content::ContentType};

        use crate::server::QUEUE;

        let cluster = "dns";
        let address: SocketAddr = ([127, 0, 0, 1], 5353).into();
        let backend_map = Rc::new(RefCell::new(BackendMap::new()));
        backend_map
            .borrow_mut()
            .add_backend(cluster, Backend::new("b1", address, None, None, None));
        let b1 = Rc::downgrade(&backend_map.borrow().backends[cluster].backends[0]);
        QUEUE.with(|queue| queue.borrow_mut().clear());

        // One more of each than it takes: only the change is an event.
        for success in [false, false, false, true, true, true] {
            UdpHealthChecker::record(&backend_map, cluster, &b1, success, 2, 2);
        }

        let queued = QUEUE.with(|queue| std::mem::take(&mut *queue.borrow_mut()));
        let verdicts: Vec<Event> = queued
            .into_iter()
            .filter_map(|response| match response.content?.content_type? {
                ContentType::Event(event) => Some(event),
                _ => None,
            })
            .filter(|event| event.backend_id.is_some())
            .collect();
        let expected = [
            EventKind::HealthCheckUnhealthy,
            EventKind::HealthCheckHealthy,
        ];
        let expected = expected.map(|kind| Event {
            kind: kind as i32,
            cluster_id: Some(cluster.to_owned()),
            backend_id: Some("b1".to_owned()),
            address: Some(address.into()),
            metric_detail: None,
            worker_id: None,
        });
        assert_eq!(verdicts, expected);
    }

    /// The health of the backend `backend_id` in `cluster`.
    fn is_healthy_by_id(map: &Rc<RefCell<BackendMap>>, cluster: &str, backend_id: &str) -> bool {
        map.borrow().backends[cluster]
            .backends
            .iter()
            .find(|backend| backend.borrow().backend_id == backend_id)
            .expect("backend id is present")
            .borrow()
            .health
            .is_healthy()
    }

    /// #1821: two ids may share an address; a probe result updates the id
    /// that was probed, never the first sibling at that address.
    #[test]
    fn probe_result_updates_the_backend_id_that_was_probed() {
        use crate::backends::{Backend, BackendMap};

        let cluster = "dns";
        let address: SocketAddr = ([127, 0, 0, 1], 5353).into();
        let backend_map = Rc::new(RefCell::new(BackendMap::new()));
        {
            let mut map = backend_map.borrow_mut();
            map.add_backend(cluster, Backend::new("a", address, None, None, None));
            map.add_backend(cluster, Backend::new("b", address, None, None, None));
        }
        let probed = Rc::downgrade(
            backend_map.borrow().backends[cluster]
                .find_backend_by_identity("b", &address)
                .expect("backend b is present"),
        );

        UdpHealthChecker::record(&backend_map, cluster, &probed, false, 1, 1);

        assert_eq!(
            (
                is_healthy_by_id(&backend_map, cluster, "a"),
                is_healthy_by_id(&backend_map, cluster, "b"),
            ),
            (true, false),
            "a failed probe for backend b must mutate b, not the first backend at its address"
        );
    }

    /// #1821: a probe launched before `RemoveBackend` that completes after
    /// the same id and address are added again must not mutate the
    /// replacement; a result for the replacement does apply.
    #[test]
    fn late_probe_result_after_remove_and_readd_does_not_mutate_replacement() {
        use crate::backends::{Backend, BackendMap};

        let cluster = "dns";
        let address: SocketAddr = ([127, 0, 0, 1], 5354).into();
        let backend_map = Rc::new(RefCell::new(BackendMap::new()));
        backend_map
            .borrow_mut()
            .add_backend(cluster, Backend::new("b1", address, None, None, None));
        // What `initiate` captures when it launches the probe, and a session
        // still holding the removed backend, which keeps it alive.
        let held = Rc::clone(&backend_map.borrow().backends[cluster].backends[0]);
        let stale = Rc::downgrade(&held);

        assert!(
            backend_map
                .borrow_mut()
                .remove_backend(cluster, "b1", &address)
        );
        backend_map
            .borrow_mut()
            .add_backend(cluster, Backend::new("b1", address, None, None, None));

        UdpHealthChecker::record(&backend_map, cluster, &stale, false, 1, 1);
        assert!(
            is_healthy_by_id(&backend_map, cluster, "b1"),
            "a late result from the removed incarnation must not mark its replacement DOWN"
        );

        let current = Rc::downgrade(&backend_map.borrow().backends[cluster].backends[0]);
        UdpHealthChecker::record(&backend_map, cluster, &current, false, 1, 1);
        assert!(
            !is_healthy_by_id(&backend_map, cluster, "b1"),
            "a result for the live incarnation must mark it DOWN"
        );
    }

    /// #1821: duplicate-probe detection is per backend incarnation. A probe
    /// still in flight for a removed incarnation (kept alive by a session)
    /// must not delay the first probe of a replacement re-added with the
    /// same id and address.
    #[test]
    fn in_flight_probe_for_removed_incarnation_does_not_block_replacement_probe() {
        use crate::backends::{Backend, BackendMap};

        let cluster = "dns";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let poll = mio::Poll::new().unwrap();
        let backend_map = Rc::new(RefCell::new(BackendMap::new()));
        backend_map
            .borrow_mut()
            .add_backend(cluster, Backend::new("b1", address, None, None, None));
        let settings = UdpHealthSettings::from_proto(&UdpHealthConfig {
            mode: None,
            tcp_port: None,
            rise: Some(1),
            fall: Some(1),
            fail_open: None,
            udp_probe_payload: None,
            probe_interval_seconds: Some(10),
            probe_timeout_seconds: Some(5),
        });
        let mut checker = UdpHealthChecker::new();
        checker.set_cluster(cluster, Some(settings), &MioNetwork::of(&poll).unwrap());

        checker.initiate(
            &backend_map,
            &MioNetwork::of(&poll).unwrap(),
            Instant::now(),
        );
        assert_eq!(
            checker.in_flight.len(),
            1,
            "the first cycle probes the backend"
        );

        // A session still holding the removed backend keeps it alive.
        let _held = Rc::clone(&backend_map.borrow().backends[cluster].backends[0]);
        assert!(
            backend_map
                .borrow_mut()
                .remove_backend(cluster, "b1", &address)
        );
        backend_map
            .borrow_mut()
            .add_backend(cluster, Backend::new("b1", address, None, None, None));
        let replacement = Rc::clone(&backend_map.borrow().backends[cluster].backends[0]);

        // Make the cluster due again while the removed incarnation's probe
        // is still in flight.
        let next_cycle = Instant::now() + Duration::from_secs(10);
        checker.initiate(&backend_map, &MioNetwork::of(&poll).unwrap(), next_cycle);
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
    /// not one interval later.
    #[test]
    fn a_cluster_that_is_due_is_probed_as_soon_as_it_can_be() {
        use crate::backends::{Backend, BackendMap};

        let cluster = "dns";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let poll = mio::Poll::new().unwrap();
        let backend_map = Rc::new(RefCell::new(BackendMap::new()));
        let add = |id| {
            let backend = Backend::new(id, address, None, None, None);
            backend_map.borrow_mut().add_backend(cluster, backend);
        };
        backend_map
            .borrow_mut()
            .set_udp_health_prober(cluster, true);
        let mut checker = UdpHealthChecker::new();
        let settings = UdpHealthSettings::from_proto(&UdpHealthConfig {
            probe_interval_seconds: Some(1_000),
            probe_timeout_seconds: Some(5_000),
            ..Default::default()
        });
        checker.set_cluster(cluster, Some(settings), &MioNetwork::of(&poll).unwrap());

        // What a turn leaves in flight: the second at which each probe left. The
        // checker is never told that a socket is ready, so they end at their deadline.
        let start = Instant::now();
        let mut turn = |second| {
            let now = start + Duration::from_secs(second);
            checker.poll(&backend_map, &MioNetwork::of(&poll).unwrap(), now);
            let left = checker.in_flight.iter().map(|probe| probe.started_at);
            left.map(|left| (left - start).as_secs())
                .collect::<Vec<_>>()
        };
        assert!(turn(0).is_empty(), "there is no backend to probe");
        assert!(turn(1).is_empty());
        add("b1");
        assert_eq!(turn(2), [2]);
        assert_eq!(turn(1_300), [2], "the cycle is due and `b1` is not free");
        add("b2");
        assert_eq!(turn(1_301), [2, 1_301]);
        assert_eq!(turn(5_003), [1_301], "the probe of `b1` ran out of time");
        assert_eq!(turn(5_004), [1_301, 5_004]);
    }

    /// As `a_probe_past_its_deadline_is_read_before_it_is_judged` of the other
    /// checker: a worker that was held up finds the reply in the socket.
    ///
    /// To SEE THIS RED: in `progress`, count a late probe as failed before it is
    /// read, or read it only when `ready` has its token.
    #[test]
    fn a_probe_past_its_deadline_is_read_before_it_is_judged() {
        use crate::backends::{Backend, BackendMap};

        let cluster = "dns";
        // (mode, whether the backend replied, whether the probe passes)
        let cases = [
            (UdpHealthMode::UdpProbe, true, true),
            (UdpHealthMode::UdpProbe, false, false),
            // The connection is all that it asks for.
            (UdpHealthMode::TcpProbe, false, true),
        ];
        for (mode, replies, passes) in cases {
            let case = format!("{mode:?}, replies: {replies}");
            // The UDP port of the same number may be taken.
            let (address, listener, service) = (0..100)
                .find_map(|_| {
                    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                    let address = listener.local_addr().unwrap();
                    let service = std::net::UdpSocket::bind(address).ok()?;
                    Some((address, listener, service))
                })
                .expect("a port free for both");
            let poll = mio::Poll::new().unwrap();
            let network = MioNetwork::of(&poll).unwrap();
            let backend_map = Rc::new(RefCell::new(BackendMap::new()));
            let backend = Backend::new("b1", address, None, None, None);
            backend_map.borrow_mut().add_backend(cluster, backend);
            let settings = UdpHealthSettings::from_proto(&UdpHealthConfig {
                mode: Some(mode as i32),
                rise: Some(1),
                fall: Some(1),
                udp_probe_payload: Some(b"ping".to_vec()),
                ..Default::default()
            });
            let mut checker = UdpHealthChecker::new();
            checker.set_cluster(cluster, Some(settings), &network);
            checker.initiate(&backend_map, &network, Instant::now());
            if mode == UdpHealthMode::UdpProbe {
                let (_, from) = service.recv_from(&mut [0; 16]).expect("the probe");
                if replies {
                    service.send_to(b"pong", from).unwrap();
                }
            }
            // Until it is there, `peek` finds nothing, and `accept` waits.
            match &mut checker.in_flight[0].socket {
                ProbeSocket::Udp(socket) if replies => {
                    while socket.peek(&mut [0; 16]).is_err() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                ProbeSocket::Tcp(_) => drop(listener.accept().expect("the probe")),
                _ => {}
            }
            let deadline = checker.next_deadline().expect("a probe is in flight");
            checker.progress(&backend_map, &network, deadline);

            assert_eq!(checker.next_deadline(), None, "{case}: it is over");
            assert_eq!(
                is_healthy_by_id(&backend_map, cluster, "b1"),
                passes,
                "{case}"
            );
        }
    }
}
