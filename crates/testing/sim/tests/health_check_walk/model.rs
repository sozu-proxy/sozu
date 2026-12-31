//! What a worker must make of its health checks, written from what Sōzu
//! promises (`doc/health_checks.md`, `doc/configure.md`) and not from how the
//! checkers do it. Where they count, the model keeps every result; where they
//! read bytes as these come, it knows what the backend said.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    ops::Range,
    time::Duration,
};

use moonpool_walk::sometimes;
use sozu_command_lib::proto::command::{
    self as proto, BackendTlsConfig, Event, EventKind, HealthCheckAlpn, HealthCheckConfig,
    HealthCheckHeader, HealthCheckMode, OnError, UdpHealthConfig, UdpHealthMode,
};
use sozu_proto::metrics::names::{backend, cluster, health_check, udp};

use crate::{
    exchange::{LIMIT, Request, SEGMENT, Truth, sent},
    network::{Behaviour, Connection, Endpoint, Farewell},
    secure::{Demand, Front},
    worker::{Choice, Held},
};

/// Every metric that the model predicts.
pub const METRICS: &[&str] = &[
    health_check::SUCCESS,
    health_check::FAILURE,
    health_check::UP,
    health_check::DOWN,
    health_check::MISSING_SECRET,
    health_check::HEALTHY_BACKENDS,
    udp::BACKEND_HEALTH,
    backend::AVAILABLE,
    backend::FAIL_OPEN,
    backend::FAIL_CLOSED,
    cluster::AVAILABLE_BACKENDS,
    cluster::TOTAL_BACKENDS,
];

/// What the walk must have met at least once in a sweep.
pub const SITES: &[&str] = &[
    BACK,
    REPLIES,
    REINSTATED,
    HELD,
    FORGIVEN,
    REPLACED,
    OUTLIVED,
    SLOW,
    LONG,
    EDGE,
    GOODBYE,
    OVERLAP,
    SPREAD,
    MISSING,
    DROPPED,
    KEPT,
    RECOVERED,
    FAIL_OPEN,
    FAIL_CLOSED,
    SHAKEN,
    SECURED,
    OLD,
    DISTRUSTED,
    MISUNDERSTOOD,
    CROWDED,
    WITHDRAWN,
];
const BACK: &str = "a backend that was down passes often enough to come back";
const REPLIES: &str = "a backend comes back because it replies to datagrams";
const REINSTATED: &str = "the check lifts the mark that failed requests put on a backend";
const HELD: &str = "a backend passes its checks again, and failed connections keep it out";
const FORGIVEN: &str = "a new limit forgives failed connections, and the check keeps a backend out";
const REPLACED: &str = "a probe ends after its backend was replaced by a twin";
const OUTLIVED: &str = "a probe ends after the check of its cluster was replaced";
const SLOW: &str = "a probe runs out of time in the middle of an answer";
const LONG: &str = "a probe passes on an answer that takes several reads";
const EDGE: &str = "a probe passes, in several turns, on a status that ends close to its limit";
const GOODBYE: &str = "a backend ends the connection of a probe, and has not closed it yet";
const OVERLAP: &str = "a cycle begins while a probe of the last one still runs";
const SPREAD: &str = "a cycle waits a little longer than the interval";
const MISSING: &str = "a cycle is skipped for want of header values";
const DROPPED: &str = "a check goes away while its probes are in flight";
const KEPT: &str = "a check goes away and the other prober keeps a backend down";
const RECOVERED: &str = "a cluster without any available backend gets one back";
const FAIL_OPEN: &str = "a request goes to a backend that is down";
const FAIL_CLOSED: &str = "a request is refused because every backend is down";
const SHAKEN: &str = "a probe passes on a handshake alone";
const SECURED: &str = "a probe passes on an answer that came inside TLS";
const OLD: &str = "a probe passes on a backend that only knows TLS 1.2";
const DISTRUSTED: &str = "a probe leaves a backend that does not prove who it is";
const MISUNDERSTOOD: &str = "a probe leaves a backend that speaks another version of HTTP";
const CROWDED: &str = "the end of a handshake waits for room to leave";
const WITHDRAWN: &str =
    "the values of the headers are lost: their backends are reached another way";

/// The two probers of a cluster, which judge the same backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prober {
    /// `health_check`.
    Check,
    /// `udp.health`.
    Udp,
}

/// Something that the health of a backend depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fact {
    Passed,
    Failed,
    /// Too many connections to it failed (`on_error = mark_down`).
    Marked,
}

/// A backend, from the order that adds it to the one that removes it.
#[derive(Clone, Debug)]
pub struct Backend {
    /// Another one never has it, not even at the same address under the same
    /// id.
    life: usize,
    pub id: String,
    pub address: SocketAddr,
    pub unix_path: Option<String>,
    pub backup: bool,
    up: bool,
    marked: bool,
    facts: Vec<Fact>,
    /// How many connections to it failed in a row, up to the limit of its
    /// cluster.
    failures: u32,
    /// They reached the limit.
    gave_up: bool,
    /// Its retry policy says not to try it for now. The model takes it from the
    /// worker: it is the subject of another simulation
    /// (`backend_selection_sim.rs`).
    waits: bool,
}

impl Backend {
    /// Where the traffic goes, and the probes that do not go to another `port`.
    pub fn endpoint(&self, port: Option<u32>) -> Endpoint {
        match (&self.unix_path, port) {
            (Some(path), None) => Endpoint::Unix(path.to_owned()),
            _ => Endpoint::Tcp(self.probed(port)),
        }
    }

    fn probed(&self, port: Option<u32>) -> SocketAddr {
        let port = port.map(|port| u16::try_from(port).expect("a port"));
        SocketAddr::new(self.address.ip(), port.unwrap_or(self.address.port()))
    }

    fn is_available(&self) -> bool {
        self.up && !self.gave_up
    }

    /// Hold its failed connections against the limit of its cluster.
    fn settle(&mut self, cluster: &Limits) {
        self.failures = self.failures.min(cluster.error_limit);
        self.gave_up = self.failures == cluster.error_limit;
        if self.gave_up && cluster.marks_down && !self.marked {
            self.marked = true;
            self.facts.push(Fact::Marked);
        }
    }

    /// How many times in a row it passed.
    fn passed(&self) -> usize {
        let facts = self.facts.iter().rev();
        facts.take_while(|fact| **fact == Fact::Passed).count()
    }

    /// How many times in a row it failed.
    fn failed(&self) -> usize {
        let results = self
            .facts
            .iter()
            .rev()
            .filter(|fact| **fact != Fact::Marked);
        results.take_while(|fact| **fact == Fact::Failed).count()
    }
}

/// A header of the probes, with its value.
#[derive(Clone, Debug, PartialEq)]
pub struct Secret {
    pub header: HealthCheckHeader,
    pub value: String,
}

/// What a cluster makes of the connections that its backends fail.
#[derive(Clone, Copy, Debug, Default)]
struct Limits {
    /// How many in a row put a backend out of the selection.
    error_limit: u32,
    /// Whether only its check brings it back.
    marks_down: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Cluster {
    http2: bool,
    fail_open: bool,
    limits: Limits,
    pub check: Option<HealthCheckConfig>,
    /// Whether it had a check before its last change.
    was_checked: bool,
    /// `udp.health`, unless it is off.
    udp: Option<UdpHealthConfig>,
    /// The values that the worker holds for the headers of its probes.
    pub secrets: Vec<Secret>,
    /// The way to reach the backends that they were given for.
    secrets_for: Option<Way>,
    pub backends: Vec<Backend>,
    /// When each prober last began a cycle.
    cycles: [Option<Duration>; 2],
}

/// How a check reaches its backends: in cleartext or not, and whom it trusts.
type Way = (i32, Option<BackendTlsConfig>);

fn way(check: &HealthCheckConfig) -> Way {
    (check.mode, check.tls.to_owned())
}

/// How a prober treats a cluster.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub interval: Duration,
    /// How much later than that a cycle may begin.
    pub spread: Duration,
    pub timeout: Duration,
    pub port: Option<u32>,
    rise: usize,
    fall: usize,
}

impl Cluster {
    fn configure(&mut self, config: proto::Cluster) {
        let udp = config.udp.and_then(|udp| udp.health);
        let udp_fail_open = udp.as_ref().and_then(|health| health.fail_open);
        self.http2 = config.http2.unwrap_or(false);
        self.fail_open = config.fail_open.or(udp_fail_open).unwrap_or(true);
        self.limits = Limits {
            error_limit: config.error_limit.unwrap_or(6),
            marks_down: config.on_error == Some(OnError::MarkDown.into()),
        };
        self.check = config.health_check;
        // Without a mode, it is on.
        self.udp = udp.filter(|health| health.mode != Some(UdpHealthMode::HealthOff.into()));
    }

    /// Whether the worker must refuse to remove its check, for want of another
    /// way to bring its backends back.
    pub fn keeps_check(&self) -> bool {
        self.limits.marks_down
    }

    /// `None` when that prober leaves the cluster alone.
    pub fn policy(&self, prober: Prober) -> Option<Policy> {
        let seconds = |count: u32| Duration::from_secs(count.into());
        let count = |count: u32| usize::try_from(count).expect("a small number");
        Some(match prober {
            Prober::Check => {
                let check = self.check.as_ref()?;
                Policy {
                    interval: seconds(check.interval),
                    spread: seconds(check.interval) / 5,
                    timeout: seconds(check.timeout),
                    port: check.port,
                    rise: count(check.healthy_threshold),
                    fall: count(check.unhealthy_threshold),
                }
            }
            Prober::Udp => {
                // A zero acts as a one, and what is no port is ignored.
                let health = self.udp.as_ref()?;
                Policy {
                    interval: seconds(health.probe_interval_seconds().max(1)),
                    spread: Duration::ZERO,
                    timeout: seconds(health.probe_timeout_seconds().max(1)),
                    port: health.tcp_port.filter(|port| (1..=65535).contains(port)),
                    rise: count(health.rise().max(1)),
                    fall: count(health.fall().max(1)),
                }
            }
        })
    }

    /// When `prober` may begin its next cycle. `None` when nothing holds it.
    pub fn next_cycle(&self, prober: Prober) -> Option<Duration> {
        let last = self.cycles[prober as usize]?;
        Some(last + self.policy(prober)?.interval)
    }

    /// Whether the worker holds the value of every header that its probes need.
    fn has_secrets(&self) -> bool {
        let check = self.check.as_ref();
        let needed = check.map_or(&[][..], |check| &check.headers);
        needed.is_empty()
            || needed
                .iter()
                .eq(self.secrets.iter().map(|held| &held.header))
                && self.secrets_for == check.map(way)
    }

    /// Where a probe of `backend` goes, and what it does there.
    fn errand(&self, prober: Prober, backend: &Backend) -> Option<(Endpoint, Errand)> {
        let port = self.policy(prober)?.port;
        if prober == Prober::Udp {
            let health = self.udp.as_ref()?;
            let payload = health.udp_probe_payload.as_ref();
            return Some(
                match payload.filter(|_| health.mode != Some(UdpHealthMode::TcpProbe.into())) {
                    Some(payload) => (
                        Endpoint::Udp(backend.address),
                        Errand::Ping(payload.to_owned()),
                    ),
                    None => (Endpoint::Tcp(backend.probed(port)), Errand::Connect),
                },
            );
        }
        let check = self.check.as_ref()?;
        let errand = match check.mode() {
            HealthCheckMode::Tcp => Errand::Connect,
            HealthCheckMode::Tls => Errand::Shake,
            HealthCheckMode::Http | HealthCheckMode::Https => {
                Errand::Ask(self.request(check, backend), Box::new(check.to_owned()))
            }
        };
        Some((backend.endpoint(port), errand))
    }

    /// Whether the probes speak HTTP/2 (`doc/health_checks.md`).
    fn speaks_http2(&self, check: &HealthCheckConfig) -> bool {
        let own = check.alpn.map(|alpn| alpn == HealthCheckAlpn::H2 as i32);
        own.unwrap_or(self.http2)
    }

    /// What the probes of `prober` ask of TLS. `None` when they go in cleartext.
    fn demand(&self, prober: Prober) -> Option<Demand> {
        let check = self.check.as_ref().filter(|_| prober == Prober::Check)?;
        let asks = check.mode() == HealthCheckMode::Https;
        Some(Demand {
            tls: check.tls.to_owned()?,
            http2: asks.then(|| self.speaks_http2(check)),
        })
    }

    /// The request that a probe sends to `backend`.
    fn request(&self, check: &HealthCheckConfig, backend: &Backend) -> Request {
        let http2 = self.speaks_http2(check);
        let mut headers = Vec::new();
        if !http2 {
            headers.push(("Connection".to_owned(), "close".to_owned()));
        }
        let needed = self.secrets.iter().take(check.headers.len());
        headers.extend(needed.map(|secret| {
            let name = secret.header.name.to_owned();
            let name = if http2 { name.to_lowercase() } else { name };
            (name, secret.value.to_owned())
        }));
        Request {
            http2,
            // Unset, it is a GET (`doc/health_checks.md`).
            method: match check.method {
                Some(1) => "HEAD",
                _ => "GET",
            }
            .to_owned(),
            uri: check.uri.to_owned(),
            authority: match check.tls.as_ref().and_then(|tls| tls.server_name.as_ref()) {
                Some(name) => format!("{name}:{}", backend.probed(check.port).port()),
                None => backend.probed(check.port).to_string(),
            },
            headers,
        }
    }
}

/// What a probe has to do.
#[derive(Clone, Debug)]
enum Errand {
    /// Connect, and nothing else.
    Connect,
    /// Connect, and go through the handshake of TLS.
    Shake,
    /// Send this request, and get a response that passes this check.
    Ask(Request, Box<HealthCheckConfig>),
    /// Send this datagram, and get any reply.
    Ping(Vec<u8>),
}

/// Whether a response with this status passes `check`.
fn accepts(check: &HealthCheckConfig, status: u32) -> bool {
    let ranges = check.accepted_statuses.iter();
    let mut ranges = ranges.map(|range| range.start..=range.end);
    match check.expected_status {
        _ if ranges.len() > 0 => ranges.any(|range| range.contains(&status)),
        0 => (200..=299).contains(&status),
        expected => status == expected,
    }
}

/// A probe in flight, with the policy that its cluster had when it left.
#[derive(Clone, Debug)]
pub struct Probe {
    pub connection: usize,
    pub prober: Prober,
    pub cluster: String,
    endpoint: Endpoint,
    life: usize,
    started: Duration,
    policy: Policy,
    errand: Errand,
    demand: Option<Demand>,
    /// How much of the answer it had read after its last turn.
    seen: usize,
}

/// What must have become of a probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Passed,
    Failed,
    Running,
    /// It may have passed already, or wait until its last bytes leave.
    Passing,
    /// It may have failed already, or wait for its deadline.
    Doomed,
}

impl Probe {
    /// Whether it sent a datagram.
    pub fn is_ping(&self) -> bool {
        matches!(self.errand, Errand::Ping(_))
    }

    pub fn deadline(&self) -> Duration {
        self.started + self.policy.timeout
    }

    /// What must have become of the probe at `now`. Past its deadline, it is judged on
    /// what had come by the turn that found it so.
    fn verdict(&self, connection: &Connection, now: Duration) -> Verdict {
        match self.judge(connection) {
            Verdict::Running | Verdict::Passing | Verdict::Doomed if now > self.deadline() => {
                Verdict::Failed
            }
            verdict => verdict,
        }
    }

    /// What must have become of a probe that has all its time.
    fn judge(&self, connection: &Connection) -> Verdict {
        if connection.accepted == Some(false) {
            return Verdict::Failed;
        }
        if connection.accepted.is_none() {
            return Verdict::Running;
        }
        if let Some(verdict) = self.demand.as_ref().and_then(|demand| {
            let shakes = matches!(self.errand, Errand::Shake);
            Self::handshake(demand, shakes, connection)
        }) {
            return verdict;
        }
        let Errand::Ask(_, check) = &self.errand else {
            return match connection.farewell {
                Some(Farewell::Reset) => Verdict::Failed,
                _ => Verdict::Passed,
            };
        };
        match connection.truth {
            Truth::Status { status, at } if at <= connection.arrived.min(LIMIT) => {
                if accepts(check, status) {
                    Verdict::Passed
                } else {
                    Verdict::Failed
                }
            }
            Truth::GoAway { at } if at <= connection.arrived => Verdict::Failed,
            _ if connection.farewell.is_some() || connection.arrived >= LIMIT => Verdict::Failed,
            Truth::Hopeless { at } if at <= connection.arrived => Verdict::Doomed,
            _ => Verdict::Running,
        }
    }

    /// What must have become of a probe that asks this of TLS, `None` when the answer
    /// decides.
    fn handshake(demand: &Demand, shakes: bool, connection: &Connection) -> Option<Verdict> {
        let (shown, front) = (connection.shown(), connection.front);
        let trusts = demand.trusts(front.credential);
        let is_refused = shown.refusal
            || shown.proof && !trusts
            || shown.ready && !demand.agrees(front.protocols);
        let is_over = match connection.farewell {
            Some(Farewell::Reset) => shakes || !shown.ready,
            Some(Farewell::Close) => !shown.ready,
            None => false,
        };
        if is_refused || is_over {
            return Some(Verdict::Failed);
        }
        if shown.something && !demand.accepts(front) {
            // It may see what is wrong before the last byte.
            return Some(Verdict::Doomed);
        }
        if !shakes {
            return None;
        }
        Some(match connection.truth {
            Truth::Hopeless { at } if at <= connection.arrived => Verdict::Doomed,
            _ if !shown.ready => Verdict::Running,
            _ if connection.has_room() => Verdict::Passed,
            _ => Verdict::Passing,
        })
    }

    /// Check what the probe said of itself, in cleartext, and to whom it said the rest.
    fn check_secrecy(&self, connection: &Connection) {
        let Some(demand) = &self.demand else {
            assert!(!connection.secure, "a probe in cleartext: {self:?}");
            return;
        };
        if !connection.secure {
            assert_eq!(connection.request, b"", "a probe that only speaks TLS");
        }
        if let Some(name) = connection.asked_for() {
            // An address is no name (RFC 6066 §3).
            assert_eq!(name, demand.tls.server_name.as_deref(), "the SNI");
        }
        if !demand.accepts(connection.front) {
            assert_eq!(connection.request, b"", "what an impostor can read");
        }
        if let Errand::Ask(request, _) = &self.errand {
            for (_, value) in &request.headers {
                let mut windows = connection.wire.windows(value.len());
                let leaks = value.len() > 5 && windows.any(|part| part == value.as_bytes());
                assert!(!leaks, "a value of a header in cleartext");
            }
        }
    }

    /// Check what the probe sent, once all of it is there.
    fn check_request(&self, connection: &Connection) {
        self.check_secrecy(connection);
        match &self.errand {
            Errand::Connect | Errand::Shake => {
                assert_eq!(connection.request, b"", "a probe that only connects")
            }
            Errand::Ask(expected, _) => {
                if let Some(request) = Request::read(&connection.request, connection.secure) {
                    assert_eq!(request, *expected, "the request of {self:?}");
                }
            }
            // A backend that cannot be reached gets nothing.
            Errand::Ping(_) if connection.accepted == Some(false) => {}
            Errand::Ping(payload) => assert_eq!(connection.request, *payload, "the datagram"),
        }
    }
}

/// An event about one backend: its kind, its cluster, its id and its address.
type Notice = (EventKind, String, String, SocketAddr);

/// The model of a worker.
#[derive(Debug, Default)]
pub struct Model {
    pub clusters: BTreeMap<String, Cluster>,
    pub probes: Vec<Probe>,
    pub metrics: BTreeMap<String, i64>,
    /// The metrics that nothing is said about: two backends of a cluster have
    /// the same id, which is all that their gauge has to tell them apart.
    vague: BTreeSet<String>,
    lives: usize,
    /// The events that the worker still has to publish.
    notices: Vec<Notice>,
    /// The clusters that the worker last said to have no available backend.
    out: BTreeSet<String>,
    /// The clusters whose backends the worker just looked at, and whether none
    /// was available.
    looked: BTreeMap<String, bool>,
}

impl Model {
    fn count(&mut self, name: &str) {
        *self.metrics.entry(name.to_owned()).or_default() += 1;
    }

    fn gauge(&mut self, cluster: &str, name: &str, value: usize) {
        let value = i64::try_from(value).expect("a small gauge");
        self.metrics.insert(format!("{cluster}/{name}"), value);
    }

    fn gauge_available(&mut self, cluster: &str, id: &str, available: bool) {
        let name = format!("{id}/{}", backend::AVAILABLE);
        self.gauge(cluster, &name, available.into());
    }

    /// The worker counts the backends that no probe marked down.
    fn count_healthy(&mut self, id: &str) {
        let backends = &self.clusters[id].backends;
        if !backends.is_empty() {
            let healthy = backends.iter().filter(|one| one.up).count();
            self.gauge(id, health_check::HEALTHY_BACKENDS, healthy);
        }
    }

    /// The worker looks at how many backends of a cluster are available.
    fn look(&mut self, id: &str) {
        let Some(cluster) = self.clusters.get(id) else {
            return;
        };
        let total = cluster.backends.len();
        let available = cluster.backends.iter().filter(|one| one.is_available());
        let available = available.count();
        self.looked
            .insert(id.to_owned(), total > 0 && available == 0);
        self.gauge(id, cluster::AVAILABLE_BACKENDS, available);
        self.gauge(id, cluster::TOTAL_BACKENDS, total);
    }

    /// `AddCluster`, for a cluster that is there already or not.
    pub fn add_cluster(&mut self, config: proto::Cluster) {
        let id = config.cluster_id.to_owned();
        let cluster = self.clusters.entry(id.to_owned()).or_default();
        cluster.configure(config);
        let is_probed = cluster.policy(Prober::Udp).is_some();
        self.set_limits(&id);
        if !is_probed {
            self.stop(&id, Prober::Udp);
        }
        self.set_check(&id);
    }

    /// The limits of a cluster were replaced: they apply to the failures that its
    /// backends already have.
    fn set_limits(&mut self, id: &str) {
        let cluster = self.clusters.get_mut(id).expect("a cluster");
        let limits = cluster.limits;
        let (mut moved, mut is_marked) = (Vec::new(), false);
        for backend in &mut cluster.backends {
            let (gave_up, marked) = (backend.gave_up, backend.marked);
            backend.marked &= limits.marks_down;
            if backend.marked {
                // Only its check lifts a mark.
                backend.failures = limits.error_limit;
            }
            backend.settle(&limits);
            is_marked |= backend.marked && !marked;
            if backend.gave_up != gave_up {
                sometimes!(gave_up && !backend.up, FORGIVEN);
                let kind = if gave_up {
                    EventKind::BackendUp
                } else {
                    EventKind::BackendDown
                };
                self.notices
                    .push((kind, id.to_owned(), backend.id.to_owned(), backend.address));
                moved.push((backend.id.to_owned(), backend.is_available()));
            }
        }
        if is_marked || !moved.is_empty() {
            self.look(id);
        }
        for (backend, available) in moved {
            self.gauge_available(id, &backend, available);
        }
    }

    /// `RemoveCluster`.
    pub fn remove_cluster(&mut self, id: &str) {
        self.stop(id, Prober::Check);
        self.stop(id, Prober::Udp);
        self.clusters.remove(id);
        self.looked.insert(id.to_owned(), false);
        let of_cluster = |name: &String| name.starts_with(&format!("{id}/"));
        self.metrics.retain(|name, _| !of_cluster(name));
        self.vague.retain(|name| !of_cluster(name));
    }

    /// The check of a cluster was replaced or removed.
    fn set_check(&mut self, id: &str) {
        let cluster = self.clusters.get_mut(id).expect("a cluster");
        let check = cluster.check.as_ref();
        if let Some(check) = check
            && !check.headers.is_empty()
            && cluster
                .secrets
                .iter()
                .map(|held| &held.header)
                .eq(&check.headers)
        {
            sometimes!(cluster.secrets_for != Some(way(check)), WITHDRAWN);
        }
        if check.is_none_or(|check| check.headers.is_empty()) || !cluster.has_secrets() {
            cluster.secrets.clear();
        }
        let was_checked = std::mem::replace(&mut cluster.was_checked, cluster.check.is_some());
        if cluster.check.is_some() {
            return;
        }
        self.stop(id, Prober::Check);
        self.reset(id);
        if was_checked {
            self.count_healthy(id);
        }
    }

    /// Its check went away: nothing would bring its backends back, unless there
    /// is another prober.
    fn reset(&mut self, id: &str) {
        let cluster = self.clusters.get_mut(id).expect("a cluster");
        if cluster.policy(Prober::Udp).is_some() {
            sometimes!(cluster.backends.iter().any(|one| !one.up), KEPT);
            return;
        }
        let mut back = Vec::new();
        for backend in &mut cluster.backends {
            if !std::mem::replace(&mut backend.up, true) {
                back.push((backend.id.to_owned(), backend.is_available()));
            }
            backend.facts.clear();
        }
        for (backend, available) in back {
            self.gauge_available(id, &backend, available);
        }
        self.look(id);
    }

    /// Drop the probes in flight of a prober that leaves a cluster alone.
    fn stop(&mut self, id: &str, prober: Prober) {
        let running = self.probes.len();
        self.probes
            .retain(|probe| probe.cluster != id || probe.prober != prober);
        sometimes!(self.probes.len() < running, DROPPED);
        if let Some(cluster) = self.clusters.get_mut(id) {
            cluster.cycles[prober as usize] = None;
        }
    }

    /// `SetHealthCheck`, or `RemoveHealthCheck`.
    pub fn replace_check(&mut self, id: &str, check: Option<HealthCheckConfig>) {
        self.clusters.get_mut(id).expect("a cluster").check = check;
        self.set_check(id);
    }

    /// A protected change, or its cancellation: the check comes with the values
    /// of its headers.
    pub fn replace_protected(
        &mut self,
        id: &str,
        check: Option<HealthCheckConfig>,
        secrets: Vec<Secret>,
    ) {
        let cluster = self.clusters.get_mut(id).expect("a cluster");
        (cluster.secrets, cluster.secrets_for) = (secrets, check.as_ref().map(way));
        self.replace_check(id, check);
    }

    /// `AddBackend`, for a backend that is there already or not.
    pub fn add_backend(&mut self, id: &str, add: Choice, unix_path: Option<String>, backup: bool) {
        let cluster = self.clusters.get_mut(id).expect("a cluster");
        let same = |one: &&mut Backend| one.id == add.id && one.address == add.address;
        if let Some(backend) = cluster.backends.iter_mut().find(same) {
            (backend.unix_path, backend.backup) = (unix_path, backup);
        } else {
            if cluster.backends.iter().any(|one| one.id == add.id) {
                let name = format!("{id}/{}/{}", add.id, backend::AVAILABLE);
                self.vague.insert(name);
            }
            self.lives += 1;
            cluster.backends.push(Backend {
                life: self.lives,
                id: add.id,
                address: add.address,
                unix_path,
                backup,
                up: true,
                marked: false,
                facts: Vec::new(),
                failures: 0,
                gave_up: false,
                waits: false,
            });
        }
        self.look(id);
    }

    /// `RemoveBackend`. Its probes in flight go on, for nothing.
    pub fn remove_backend(&mut self, id: &str, gone: &Choice) {
        let cluster = self.clusters.get_mut(id).expect("a cluster");
        let is_gone = |one: &Backend| one.id == gone.id && one.address == gone.address;
        cluster.backends.retain(|one| !is_gone(one));
        if !cluster.backends.iter().any(|one| one.id == gone.id) {
            let name = format!("{id}/{}/{}", gone.id, backend::AVAILABLE);
            self.metrics.remove(&name);
            self.vague.remove(&name);
        }
        self.look(id);
    }

    /// A checker ended a turn of the event loop at `now`, in which it opened
    /// some connections. `missed` says that it gave up on a cycle for want of
    /// the values of its headers.
    pub fn turn(
        &mut self,
        prober: Prober,
        now: Duration,
        connections: &[Connection],
        opened: Range<usize>,
        missed: bool,
    ) -> Vec<(Probe, bool)> {
        let of_prober = |probe: &Probe| probe.prober == prober;
        let running: Vec<Probe> = self
            .probes
            .iter()
            .filter(|p| of_prober(p))
            .cloned()
            .collect();
        self.probes.retain(|probe| !of_prober(probe));
        let launched = self.launch(prober, now, connections, opened, missed, &running);

        let mut ended = Vec::new();
        let first_look = launched.into_iter().map(|probe| {
            // The checker looks at a new connection on its next turn.
            let failed = connections[probe.connection].accepted == Some(false);
            let verdict = if failed {
                Verdict::Failed
            } else {
                Verdict::Running
            };
            (probe, verdict)
        });
        let looked = running.into_iter().map(|probe| {
            let verdict = probe.verdict(&connections[probe.connection], now);
            (probe, verdict)
        });
        for (mut probe, verdict) in first_look.chain(looked).collect::<Vec<_>>() {
            let connection = &connections[probe.connection];
            probe.check_request(connection);
            let over = !connection.open;
            match verdict {
                Verdict::Passing => sometimes!(!over, CROWDED),
                Verdict::Running => assert!(!over, "it ends too early: {probe:?}, {connection:?}"),
                Verdict::Doomed => {}
                _ => assert!(
                    over,
                    "it must be over ({verdict:?}): {probe:?}, {connection:?}"
                ),
            }
            if over {
                let passed = matches!(verdict, Verdict::Passed | Verdict::Passing);
                if let Some(demand) = &probe.demand {
                    let (shown, front) = (connection.shown(), connection.front);
                    let asks = demand.http2.is_some();
                    sometimes!(passed && !asks, SHAKEN);
                    sometimes!(passed && asks, SECURED);
                    sometimes!(passed && front.is_old, OLD);
                    let trusts = demand.trusts(front.credential);
                    sometimes!(!passed && shown.proof && !trusts, DISTRUSTED);
                    let agrees = demand.agrees(front.protocols);
                    let is_told = shown.ready || shown.refusal;
                    sometimes!(!passed && is_told && trusts && !agrees, MISUNDERSTOOD);
                }
                sometimes!(passed && connection.arrived > 512, LONG);
                let end = match connection.truth {
                    Truth::Status { at, .. } => at,
                    _ => 0,
                };
                sometimes!(passed && probe.seen > 0 && end > LIMIT - SEGMENT, EDGE);
                sometimes!(now > probe.deadline() && connection.arrived > 0, SLOW);
                let goodbye = matches!(connection.truth, Truth::GoAway { .. });
                sometimes!(goodbye && connection.farewell.is_none(), GOODBYE);
                self.record(&probe, passed);
                ended.push((probe, passed));
            } else {
                probe.seen = connection.arrived;
                self.probes.push(probe);
            }
        }
        ended
    }

    /// The cycles that begin at `now`. Each opens a connection to every backend
    /// of its cluster that has no probe in flight.
    fn launch(
        &mut self,
        prober: Prober,
        now: Duration,
        connections: &[Connection],
        opened: Range<usize>,
        missed: bool,
        running: &[Probe],
    ) -> Vec<Probe> {
        let mut opened = opened.peekable();
        let (mut launched, mut skipped) = (Vec::new(), false);
        // Every probe in cleartext leaves before the first one of TLS.
        let is_secure = |cluster: &Cluster| cluster.demand(prober).is_some();
        let (secure, plain): (Vec<_>, Vec<_>) = self
            .clusters
            .iter_mut()
            .partition(|(_, cluster)| is_secure(cluster));
        for (id, cluster) in plain.into_iter().chain(secure) {
            let Some(policy) = cluster.policy(prober) else {
                continue;
            };
            let next = cluster.next_cycle(prober);
            if next.is_some_and(|next| now < next) {
                continue;
            }
            let due = next.is_none_or(|next| now >= next + policy.spread);
            if prober == Prober::Check && !cluster.has_secrets() {
                if due || missed {
                    skipped = true;
                    cluster.cycles[prober as usize] = Some(now);
                }
                continue;
            }
            let idle = |one: &&Backend| running.iter().all(|probe| probe.life != one.life);
            let errand = |one| Some((one, cluster.errand(prober, one)?));
            let targets: Vec<_> = cluster
                .backends
                .iter()
                .filter(idle)
                .filter_map(errand)
                .collect();
            let is_target = |index: &usize| {
                let mut endpoints = targets.iter().map(|(_, (endpoint, _))| endpoint);
                endpoints.any(|endpoint| *endpoint == connections[*index].endpoint)
            };
            if targets.is_empty() {
                continue;
            }
            let begins = due || opened.peek().is_some_and(is_target);
            sometimes!(!begins, SPREAD);
            if !begins {
                continue;
            }
            sometimes!(targets.len() < cluster.backends.len(), OVERLAP);
            for (target, (endpoint, errand)) in targets {
                let connection = opened.next_if(|index| connections[*index].endpoint == endpoint);
                launched.push(Probe {
                    connection: connection.unwrap_or_else(|| {
                        panic!("{prober:?} should probe {id}/{} at {now:?}", target.id)
                    }),
                    prober,
                    cluster: id.to_owned(),
                    endpoint,
                    life: target.life,
                    started: now,
                    policy,
                    errand,
                    demand: cluster.demand(prober),
                    seen: 0,
                });
            }
            cluster.cycles[prober as usize] = Some(now);
        }
        if let Some(index) = opened.next() {
            let endpoint = &connections[index].endpoint;
            panic!("nothing asks {prober:?} for a probe of {endpoint:?} at {now:?}");
        }
        sometimes!(skipped, MISSING);
        if skipped {
            self.count(health_check::MISSING_SECRET);
        }
        launched
    }

    /// The result of a probe reaches the backend it was sent to, if it is still
    /// there.
    fn record(&mut self, probe: &Probe, passed: bool) {
        let id = probe.cluster.to_owned();
        let Some(cluster) = self.clusters.get_mut(&id) else {
            return;
        };
        let twin = |one: &Backend| one.endpoint(probe.policy.port) == probe.endpoint;
        let is_probed = |one: &&mut Backend| one.life == probe.life;
        let is_replaced = cluster.backends.iter().any(twin);
        let Some(backend) = cluster.backends.iter_mut().find(is_probed) else {
            sometimes!(is_replaced, REPLACED);
            return;
        };
        let is_outlived = match &probe.errand {
            Errand::Ask(_, check) => cluster.check.as_ref() != Some(check),
            _ => false,
        };
        sometimes!(is_outlived, OUTLIVED);
        backend
            .facts
            .push(if passed { Fact::Passed } else { Fact::Failed });
        let was_up = backend.up;
        if was_up {
            backend.up = backend.failed() < probe.policy.fall;
        } else {
            backend.up = backend.passed() >= probe.policy.rise;
        }
        let changed = backend.up != was_up;
        let is_check = probe.prober == Prober::Check;
        let reinstated = is_check && backend.marked && backend.passed() >= probe.policy.rise;
        sometimes!(changed && backend.up, BACK);
        sometimes!(changed && backend.up && probe.is_ping(), REPLIES);
        sometimes!(reinstated, REINSTATED);
        if reinstated {
            // Its failed connections are forgotten too.
            (backend.marked, backend.gave_up, backend.failures) = (false, false, 0);
        }
        sometimes!(changed && backend.up && backend.gave_up, HELD);
        let (up, available) = (backend.up, backend.is_available());
        let identity = (backend.id.to_owned(), backend.address);
        let mut notice = |kind| {
            let (backend, address) = identity.to_owned();
            self.notices.push((kind, id.to_owned(), backend, address));
        };
        if is_check {
            if changed {
                notice(if up {
                    EventKind::HealthCheckHealthy
                } else {
                    EventKind::HealthCheckUnhealthy
                });
            }
            if reinstated {
                notice(EventKind::BackendUp);
            }
            if changed {
                self.count(if up {
                    health_check::UP
                } else {
                    health_check::DOWN
                });
            }
            self.count(if passed {
                health_check::SUCCESS
            } else {
                health_check::FAILURE
            });
            self.count_healthy(&id);
        } else if changed {
            self.count(udp::BACKEND_HEALTH);
        }
        if changed || reinstated {
            self.gauge_available(&id, &identity.0, available);
        }
        self.look(&id);
    }

    /// The worker chose a backend of a cluster for a flow or for a connection.
    pub fn select(&mut self, id: &str, flow: bool, choice: Option<&Choice>) {
        let Some(cluster) = self.clusters.get(id) else {
            assert_eq!(choice, None, "a backend of {id}, which has none");
            return;
        };
        let backends = &cluster.backends;
        let tier = |backup| {
            let ready = |one: &&Backend| one.up && !one.marked && !one.waits;
            let ready = backends.iter().filter(ready);
            ready.filter(|one| one.backup == backup).collect::<Vec<_>>()
        };
        let mut allowed = tier(false);
        if allowed.is_empty() {
            allowed = tier(true);
        }
        let last_resort: Vec<_> = backends.iter().filter(|one| !one.waits).collect();
        let resorts = allowed.is_empty() && !last_resort.is_empty();
        let fail_open = cluster.fail_open;
        if resorts && fail_open {
            allowed = last_resort;
        }
        let is_choice = |one: &&Backend| {
            choice.is_some_and(|choice| one.id == choice.id && one.address == choice.address)
        };
        assert!(
            allowed.iter().any(is_choice) || (allowed.is_empty() && choice.is_none()),
            "{choice:?} chosen for {id}, among {allowed:#?}"
        );
        sometimes!(resorts && fail_open, FAIL_OPEN);
        sometimes!(resorts && !fail_open, FAIL_CLOSED);
        if resorts {
            self.count(if fail_open {
                backend::FAIL_OPEN
            } else {
                backend::FAIL_CLOSED
            });
        }
        if !flow || choice.is_none() {
            self.look(id);
        }
    }

    /// The connection to a chosen backend was accepted, or it failed. No metric
    /// says so: that is up to the session it is for, and there is none here.
    pub fn connect(&mut self, id: &str, to: &Choice, accepted: bool) {
        let cluster = self.clusters.get_mut(id).expect("a cluster");
        let is_chosen = |one: &&mut Backend| one.id == to.id && one.address == to.address;
        let backend = cluster.backends.iter_mut().find(is_chosen);
        let backend = backend.expect("a chosen backend");
        if !accepted {
            backend.failures += 1;
        } else if !backend.marked {
            backend.failures = 0;
        }
        backend.settle(&cluster.limits);
    }

    /// Compare the backends of a cluster with those that the worker holds.
    pub fn check_backends(&mut self, id: &str, held: &[Held]) {
        let mut none = Vec::new();
        let cluster = self.clusters.get_mut(id);
        let backends = cluster.map_or(&mut none, |cluster| &mut cluster.backends);
        for (backend, held) in backends.iter_mut().zip(held) {
            // Only the end of a wait can change it here.
            backend.waits = held.waits;
        }
        let expected = backends.iter().map(|one| Held {
            id: one.id.to_owned(),
            address: one.address,
            up: one.up,
            marked: one.marked,
            waits: one.waits,
            gave_up: one.gave_up,
        });
        let expected: Vec<Held> = expected.collect();
        assert_eq!(held, expected, "the backends of {id}: worker, then model");
    }

    /// Whether there is nothing to probe and no probe in flight.
    pub fn is_idle(&self) -> bool {
        let probers = [Prober::Check, Prober::Udp];
        let mut clusters = self.clusters.values();
        self.probes.is_empty()
            && clusters.all(|one| probers.iter().all(|prober| one.policy(*prober).is_none()))
    }

    /// Check that the only connections left are those of the probes in flight.
    pub fn check_connections(&self, connections: &[Connection]) {
        let mut open: Vec<usize> = (0..connections.len()).collect();
        open.retain(|index| connections[*index].open);
        let mut expected: Vec<usize> = self.probes.iter().map(|one| one.connection).collect();
        expected.sort_unstable();
        assert_eq!(open, expected, "open connections: worker, then model");
    }

    pub fn check_metrics(&self, mut metrics: BTreeMap<String, i64>) {
        let mut expected = self.metrics.to_owned();
        for name in &self.vague {
            metrics.remove(name);
            expected.remove(name);
        }
        // Nothing is counted in a cluster that never had a backend.
        let is_empty = |(_, one): &(&String, &Cluster)| one.backends.is_empty();
        for (id, _) in self.clusters.iter().filter(is_empty) {
            for name in [cluster::AVAILABLE_BACKENDS, cluster::TOTAL_BACKENDS] {
                let name = format!("{id}/{name}");
                metrics.entry(name.to_owned()).or_default();
                expected.entry(name).or_default();
            }
        }
        assert_eq!(metrics, expected, "the metrics: worker, then model");
    }

    /// Check the events that the worker published in one step.
    pub fn check_events(&mut self, events: &[Event]) {
        let mut notices = Vec::new();
        for event in events {
            let cluster = event.cluster_id.as_deref().expect("a cluster");
            // A cluster may lose its last backend and get one back in one step.
            let changed = match event.kind() {
                EventKind::NoAvailableBackends => self.out.insert(cluster.to_owned()),
                EventKind::ClusterRecovered => self.out.remove(cluster),
                kind => {
                    let id = event.backend_id.to_owned().expect("a backend");
                    let address = event.address.expect("an address").into();
                    notices.push((kind, cluster.to_owned(), id, address));
                    true
                }
            };
            assert!(changed, "said twice: {event:?}");
            sometimes!(event.kind() == EventKind::ClusterRecovered, RECOVERED);
        }
        for (id, out) in std::mem::take(&mut self.looked) {
            let said = self.out.contains(&id);
            assert_eq!(
                said, out,
                "no available backend in {id}: worker, then model"
            );
        }
        let key = |(kind, cluster, id, address): &Notice| {
            (cluster.to_owned(), id.to_owned(), *address, *kind as i32)
        };
        let mut expected = std::mem::take(&mut self.notices);
        expected.sort_by_key(key);
        notices.sort_by_key(key);
        assert_eq!(notices, expected, "the events: worker, then model");
    }

    /// Whether every backend is where its probes must bring it, when all of
    /// them behave as `behaviour` says for long enough.
    pub fn settled(
        &self,
        backend_at: impl Fn(&Endpoint) -> (Behaviour, Front),
    ) -> Result<(), String> {
        for (id, cluster) in &self.clusters {
            if !cluster.has_secrets() {
                continue;
            }
            for backend in &cluster.backends {
                let passes = |prober| {
                    let (endpoint, errand) = cluster.errand(prober, backend)?;
                    let (behaviour, front) = backend_at(&endpoint);
                    let demand = cluster.demand(prober);
                    if demand.is_some_and(|demand| !demand.accepts(front)) {
                        return Some(false);
                    }
                    Some(match (errand, behaviour) {
                        (Errand::Shake, Behaviour::Answers(_) | Behaviour::Rambles) => true,
                        (Errand::Shake, _) => false,
                        (Errand::Connect, _) => behaviour.accepts(),
                        (Errand::Ping(_), _) => behaviour.replies(),
                        (Errand::Ask(request, check), Behaviour::Answers(status)) => {
                            accepts(&check, sent(status, request.http2))
                        }
                        (Errand::Ask(..), _) => false,
                    })
                };
                let (check, udp) = (passes(Prober::Check), passes(Prober::Udp));
                let up = match (check, udp) {
                    // They keep contradicting each other.
                    (Some(check), Some(udp)) if check != udp => continue,
                    (check, udp) => check.or(udp).unwrap_or(true),
                };
                if backend.up != up || (up && backend.marked) {
                    return Err(format!("{id}: up should be {up} for {backend:?}"));
                }
            }
        }
        Ok(())
    }
}
