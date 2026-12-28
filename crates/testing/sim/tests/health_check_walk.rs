//! A random walk ([`moonpool_walk`]) over the two health checkers of a worker,
//! [`HealthChecker`] and [`UdpHealthChecker`], against a model of what they owe
//! to the backends, to the traffic and to whoever watches them.
//!
//! # What must hold
//!
//! 1. A backend goes down, or comes back, on the result that makes as many in a
//!    row as its cluster asks for, not before and not after.
//! 2. A result counts for the backend that was probed, and for no other. One
//!    that is removed and added again at the same address under the same id is
//!    another backend.
//! 3. A probe judges the final status, however its bytes come. It ends at its
//!    deadline at the latest, and gives its connection back.
//! 4. A cycle probes every backend of the cluster but the ones that a probe
//!    still waits for. The first one comes at once, the next one after the
//!    interval, or up to a fifth of it later.
//! 5. A new configuration applies from the next cycle on, and the probes in
//!    flight end under the one they left with. A cluster that is removed, or
//!    left without a check, is probed no more, and all its backends are back.
//! 6. A probe carries the headers of its cluster with the values that came with
//!    them. None leaves while the worker lacks these values.
//!    None leaves in cleartext, or for a backend that did not prove who it is, when the
//!    check asks for TLS; and none is sent any other way than the one it was given for.
//! 7. Traffic only goes to the backends that are up, unless there is none: it
//!    then goes to all of them, or nowhere if the cluster wants it so.
//! 8. The events, the counters and the gauges tell just that. A backend that
//!    failed connections keep out as well is only available once both reasons
//!    are gone.
//! 9. Once the backends stop changing, each ends up where its probes say.
//!
//! # How it is driven
//!
//! As the event loop does (`worker.rs`): orders, then what moved on the
//! network, then a poll of each checker. The walk decides when the loop turns
//! and what time it is. The backends are at the other end of a simulated network
//! ([`sozu_sim::net`]), and the walk also decides how each connection goes
//! (`network.rs`): refused, slow, cut, silent, or answered in pieces that end
//! where it hurts (`exchange.rs`). The model (`model.rs`) is told what the
//! backends said, not what the checkers read.
//!
//! The clock never falls on the very instant of a deadline: nothing says which
//! side wins.
//!
//! What a worker does with its probes while it stops is out of reach: that is
//! up to `Server` (`crates/lib/src/server.rs`), which polls the checkers until
//! it exits.

use std::{convert::Infallible, net::SocketAddr, time::Duration};

use moonpool_walk::{Cx, Model as Walked, Phase, Rng, Walk};
use sozu_command_lib::proto::command::{
    AddBackend, BackendTlsConfig, BackendTlsVerification, Cluster, Event, EventKind,
    HealthCheckAlpn, HealthCheckConfig, HealthCheckHeader, HealthCheckHeaderValue,
    HealthCheckMethod, HealthCheckMode, HttpStatusRange, OnError, ProtectedHealthCheckOrder,
    ProtectedHealthCheckPhase, RemoveBackend, SetHealthCheck, SetProtectedHealthCheck,
    UdpClusterConfig, UdpHealthConfig, UdpHealthMode, request::RequestType,
};
use sozu_lib::metrics::names::health_check::MISSING_SECRET;
use sozu_sim::Campaign;

#[path = "health_check_walk/exchange.rs"]
mod exchange;
#[path = "health_check_walk/model.rs"]
mod model;
#[path = "health_check_walk/network.rs"]
mod network;
#[path = "health_check_walk/secure.rs"]
mod secure;
#[path = "health_check_walk/worker.rs"]
mod worker;

use model::{METRICS, Model, Prober, Secret};
use network::{Behaviour, Endpoint, Network};
use secure::{CA, Credential, Front, NAME, OTHER_CA, Protocols};
use worker::{Choice, Worker};

/// `SOZU_HEALTH_CHECK_SIM_SEED`, `SOZU_HEALTH_CHECK_SIM_SEEDS` and
/// `SOZU_HEALTH_CHECK_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "HEALTH_CHECK",
    seeds: 256,
    steps: 600,
};

/// The port that some checks probe instead of the one that takes the traffic.
const PROBE_PORT: u16 = 9000;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    /// The event loop turns.
    Turn,
    /// It turns after a while.
    Wait,
    /// It turns just before or just after a deadline or a cycle.
    Sleep,
    /// All that can happen on the network happens, then the event loop turns.
    Rush,
    /// A few things happen on the network.
    Exchange,
    /// The event loop is told what happened on the network. The orders that
    /// follow come in the same turn.
    Listen,
    /// The event loop is told that a connection moved, and it did not.
    Wake,
    /// A backend begins to behave in another way.
    Behave,
    AddBackend,
    RemoveBackend,
    /// A backend is removed and added again at once.
    ReplaceBackend,
    AddCluster,
    RemoveCluster,
    SetCheck,
    RemoveCheck,
    /// The next order of a change of the check that carries header values.
    Protect,
    /// A client comes.
    Request,
}

/// What does not change in a cluster.
#[derive(Clone, Debug)]
struct Site {
    id: String,
    /// It takes datagrams, so it has a prober of its own.
    udp: bool,
    /// Its probes may carry headers. Only one cluster does: the metric that
    /// counts the missing values does not say which cluster lacks them.
    headers: bool,
}

/// A change of a check that comes with header values. The main process sends
/// no other change of that cluster in the meantime.
#[derive(Clone, Debug)]
struct Change {
    site: usize,
    version: u64,
    check: HealthCheckConfig,
    secrets: Vec<Secret>,
    /// What it replaced, once it is applied.
    before: Option<(Option<HealthCheckConfig>, Vec<Secret>)>,
}

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "read through `Debug`, in the log of a failed seed"
)]
enum Entry {
    World(Vec<Site>),
    Behaves(Endpoint, Behaviour, Front),
    Order { order: String, refused: bool },
    Now(Duration),
    Opened(Prober, Endpoint),
    Ended(Prober, Endpoint, bool),
    Selected(String, Option<Choice>),
    Connected(bool),
    Published(EventKind, String),
}

struct Checks {
    sites: Vec<Site>,
    network: Network,
    worker: Worker,
    model: Model,
    now: Duration,
    /// How many times the clock moved.
    ticks: u64,
    change: Option<Change>,
    /// Of the last change.
    version: u64,
    headers: Vec<HealthCheckHeader>,
    /// The events that the worker published in this step.
    events: Vec<Event>,
}

/// An order, for the log. `RequestType` only prints its name, and `Cluster`
/// little of its health checks.
fn describe(order: &RequestType) -> String {
    match order {
        RequestType::AddCluster(cluster) => format!(
            "AddCluster({}, http2: {:?}, fail_open: {:?}, error_limit: {:?}, {:?}, {:?}, {:?})",
            cluster.cluster_id,
            cluster.http2,
            cluster.fail_open,
            cluster.error_limit,
            cluster.on_error(),
            cluster.health_check,
            cluster.udp
        ),
        RequestType::RemoveCluster(id) => format!("RemoveCluster({id})"),
        RequestType::SetHealthCheck(set) => format!("{set:?}"),
        RequestType::RemoveHealthCheck(id) => format!("RemoveHealthCheck({id})"),
        RequestType::AddBackend(add) | RequestType::AddUnixBackend(add) => format!("{add:?}"),
        RequestType::RemoveBackend(remove) => format!("{remove:?}"),
        RequestType::ProtectedHealthCheckOrder(order) => format!("{order:?}"),
        other => format!("{other:?}"),
    }
}

/// One of `choices`, which is not empty.
fn pick<T: Clone>(rng: &mut Rng, choices: &[T]) -> T {
    rng.pick(choices).expect("a choice").to_owned()
}

fn milliseconds(rng: &mut Rng, below: u64) -> Duration {
    Duration::from_millis(rng.below(below))
}

fn draw_behaviour(rng: &mut Rng) -> Behaviour {
    let answers = [200, 200, 200, 101, 204, 302, 404, 500, 503];
    match rng.below(16) {
        0..=6 => Behaviour::Answers(pick(rng, &answers)),
        7 => Behaviour::Rambles,
        8 | 9 => Behaviour::Leaves,
        10 => Behaviour::Babbles,
        11 => Behaviour::Mute,
        12 => Behaviour::Refuses,
        13 => Behaviour::Unreachable,
        14 => Behaviour::NoRoute,
        _ => Behaviour::Erratic,
    }
}

fn draw_front(rng: &mut Rng) -> Front {
    use Credential::{Elsewhere, Named, Stranger, Whole};
    let credentials = [Whole, Whole, Whole, Whole, Named, Elsewhere, Stranger];
    let protocols = [
        Protocols::Both,
        Protocols::Both,
        Protocols::Http1,
        Protocols::Unsaid,
    ];
    Front {
        credential: pick(rng, &credentials),
        protocols: pick(rng, &protocols),
        is_old: rng.chance(1, 4),
    }
}

/// How a check verifies its backends.
fn draw_tls(rng: &mut Rng) -> BackendTlsConfig {
    use BackendTlsVerification::{CaCertificates, None as Nothing, SystemRoots};
    let clients = [
        (Some(CaCertificates), Some(CA)),
        (Some(CaCertificates), Some(CA)),
        (Some(CaCertificates), Some(OTHER_CA)),
        (Some(SystemRoots), None),
        (None, None),
        (Some(Nothing), None),
    ];
    let (verification, authority) = pick(rng, &clients);
    BackendTlsConfig {
        server_name: pick(rng, &[Some(NAME), None]).map(ToOwned::to_owned),
        verification: verification.map(Into::into),
        ca_certificates: authority.map(ToOwned::to_owned).into_iter().collect(),
    }
}

/// Whether a check needs every backend of its cluster to have an address: it has a port of
/// its own, or it verifies the address.
fn needs_address(check: &HealthCheckConfig) -> bool {
    let verifies_address = |tls: &BackendTlsConfig| {
        tls.server_name.is_none() && tls.verification != Some(BackendTlsVerification::None.into())
    };
    check.port.is_some() || check.tls.as_ref().is_some_and(verifies_address)
}

/// A check, without headers.
fn draw_check(rng: &mut Rng) -> HealthCheckConfig {
    let mut check = HealthCheckConfig {
        uri: pick(rng, &["/", "/health?deep=1"]).to_owned(),
        interval: pick(rng, &[1, 2, 3, 5]),
        timeout: pick(rng, &[1, 2, 4]),
        healthy_threshold: pick(rng, &[1, 2, 3]),
        unhealthy_threshold: pick(rng, &[1, 2, 3]),
        port: pick(rng, &[None, None, Some(PROBE_PORT.into())]),
        ..Default::default()
    };
    let statuses: &[(u32, u32)] = match rng.below(8) {
        0 | 1 => {
            check.set_mode(HealthCheckMode::Tcp);
            &[]
        }
        2 => &[(200, 299), (404, 404)],
        3 => &[(200, 399)],
        4 => &[(101, 101)],
        5 => {
            check.expected_status = pick(rng, &[200, 404, 503]);
            &[]
        }
        _ => &[],
    };
    let range = |&(start, end): &(u32, u32)| HttpStatusRange { start, end };
    check.accepted_statuses = statuses.iter().map(range).collect();
    // A TCP probe sends no request, and takes no method.
    if check.mode() == HealthCheckMode::Http {
        let methods = [
            None,
            Some(HealthCheckMethod::Get),
            Some(HealthCheckMethod::Head),
        ];
        check.method = pick(rng, &methods).map(Into::into);
    }
    if rng.chance(1, 3) {
        check.tls = Some(draw_tls(rng));
        if check.mode() == HealthCheckMode::Tcp {
            check.set_mode(HealthCheckMode::Tls);
        } else {
            check.set_mode(HealthCheckMode::Https);
            let versions = [
                None,
                Some(HealthCheckAlpn::Http11),
                Some(HealthCheckAlpn::H2),
            ];
            check.alpn = pick(rng, &versions).map(Into::into);
        }
    }
    check
}

/// One or two headers, with their values.
fn draw_secrets(rng: &mut Rng) -> Vec<Secret> {
    let names = ["Authorization", "x-probe"];
    let count = 1 + rng.index(names.len()).expect("not empty");
    let secret = |(index, name): (u64, &str)| {
        let value = 2 * rng.below(3) + index;
        Secret {
            header: HealthCheckHeader {
                name: name.to_owned(),
                fingerprint: format!("sozu-hc-hmac-sha256:v1:{:032x}:{value:064x}", 0),
            },
            value: format!("secret {value}"),
        }
    };
    (0..).zip(names).take(count).map(secret).collect()
}

/// These headers, as a check names them.
fn names(secrets: &[Secret]) -> Vec<HealthCheckHeader> {
    let headers = secrets.iter().map(|secret| &secret.header);
    headers.cloned().collect()
}

fn draw_udp(rng: &mut Rng) -> UdpClusterConfig {
    let health = UdpHealthConfig {
        mode: pick(
            rng,
            &[
                None,
                Some(UdpHealthMode::TcpProbe),
                Some(UdpHealthMode::UdpProbe),
                Some(UdpHealthMode::UdpProbe),
                Some(UdpHealthMode::HealthOff),
            ],
        )
        .map(Into::into),
        // The last two are no ports.
        tcp_port: pick(
            rng,
            &[
                None,
                Some(PROBE_PORT.into()),
                Some(PROBE_PORT.into()),
                Some(0),
                Some(0x1_0000 + u32::from(PROBE_PORT)),
            ],
        ),
        rise: pick(rng, &[None, Some(0), Some(1), Some(3)]),
        fall: pick(rng, &[None, Some(0), Some(1), Some(2)]),
        fail_open: pick(rng, &[None, Some(true), Some(false)]),
        probe_interval_seconds: pick(rng, &[None, Some(0), Some(1), Some(3)]),
        probe_timeout_seconds: pick(rng, &[None, Some(0), Some(1), Some(4)]),
        udp_probe_payload: pick(rng, &[None, Some("ping"), Some("ping"), Some("")]).map(Into::into),
    };
    UdpClusterConfig {
        health: rng.chance(4, 5).then_some(health),
        ..Default::default()
    }
}

impl Checks {
    /// A cluster that the main process knows, and that no change is under way
    /// for.
    fn pick_cluster(&self, rng: &mut Rng) -> Option<usize> {
        let mut known: Vec<usize> = (0..self.sites.len()).collect();
        known.retain(|site| self.model.clusters.contains_key(&self.sites[*site].id));
        known.retain(|site| {
            self.change
                .as_ref()
                .is_none_or(|change| change.site != *site)
        });
        rng.pick(&known).copied()
    }

    fn pick_backend(&self, rng: &mut Rng) -> Option<(String, Choice)> {
        let mut all = Vec::new();
        for (id, cluster) in &self.model.clusters {
            all.extend(cluster.backends.iter().map(|one| {
                let (backend, address) = (one.id.to_owned(), one.address);
                (
                    id.to_owned(),
                    Choice {
                        id: backend,
                        address,
                    },
                )
            }));
        }
        rng.pick(&all).cloned()
    }

    fn draw_cluster(&self, site: usize, rng: &mut Rng) -> Cluster {
        let site = &self.sites[site];
        let mut cluster = Cluster {
            cluster_id: site.id.to_owned(),
            http2: pick(rng, &[None, Some(true), Some(true), Some(false)]),
            fail_open: pick(rng, &[None, Some(true), Some(false)]),
            error_limit: pick(rng, &[None, Some(1), Some(1), Some(2)]),
            udp: site.udp.then(|| draw_udp(rng)),
            ..Default::default()
        };
        cluster.set_on_error(pick(rng, &[OnError::Backoff, OnError::MarkDown]));
        // A cluster whose probes carry headers often begins without a check, so
        // that its first one comes with their values.
        let checked = if site.headers { 1 } else { 2 };
        if cluster.on_error() == OnError::MarkDown || rng.chance(checked, 3) {
            cluster.health_check = Some(self.draw_named_check(site, rng));
        }
        cluster
    }

    /// A check as an order that carries no value gives it: it may name headers.
    fn draw_named_check(&self, site: &Site, rng: &mut Rng) -> HealthCheckConfig {
        let mut check = draw_check(rng);
        let current = self.model.clusters.get(&site.id);
        let current = current.and_then(|cluster| cluster.check.as_ref());
        // Nobody gives a value to a backend that proves nothing.
        let asks_whoever = check
            .tls
            .as_ref()
            .is_some_and(|tls| tls.verification == Some(BackendTlsVerification::None.into()));
        let mode = check.mode();
        let asks = matches!(mode, HealthCheckMode::Http | HealthCheckMode::Https);
        if site.headers && asks && !asks_whoever {
            check.headers = match (rng.below(6), current) {
                (0..=2, Some(current)) => current.headers.to_owned(),
                // The worker may not hold their values any more.
                (3, _) => self.headers.to_owned(),
                (4, _) => names(&draw_secrets(rng)),
                _ => Vec::new(),
            };
        }
        check
    }

    fn draw_backend(&self, site: usize, rng: &mut Rng) -> AddBackend {
        let host = 1 + rng.below(3);
        let id = if rng.chance(1, 6) {
            1 + rng.below(3)
        } else {
            host
        };
        let unix = !self.sites[site].udp && rng.chance(1, 6);
        AddBackend {
            cluster_id: self.sites[site].id.to_owned(),
            backend_id: format!("backend-{id}"),
            address: address(site, host, 8000).into(),
            unix_path: unix.then(|| format!("/run/{site}-{host}.sock")),
            backup: rng.chance(1, 4).then_some(true),
            ..Default::default()
        }
    }

    /// Send an order to the worker, which must refuse it if it is to be
    /// `refused`. Returns whether it was applied.
    fn order(&mut self, order: RequestType, refused: bool, cx: &mut Cx<'_, Self>) -> bool {
        cx.record(Entry::Order {
            order: describe(&order),
            refused,
        });
        let answer = self.worker.order(order.to_owned(), self.now);
        assert_eq!(answer.is_err(), refused, "{answer:?} for {order:?}");
        !refused
    }

    /// Whether a cluster has a backend behind a UNIX socket, which has no other
    /// port to probe, and no address to verify.
    fn has_unix_backend(&self, id: &str) -> bool {
        let cluster = self.model.clusters.get(id);
        cluster.is_some_and(|cluster| cluster.backends.iter().any(|one| one.unix_path.is_some()))
    }

    fn add_cluster(&mut self, site: usize, cx: &mut Cx<'_, Self>) {
        let cluster = self.draw_cluster(site, cx.rng());
        let is_pinned = cluster.health_check.as_ref().is_some_and(needs_address);
        let refused = is_pinned && self.has_unix_backend(&cluster.cluster_id);
        if self.order(RequestType::AddCluster(cluster.to_owned()), refused, cx) {
            self.model.add_cluster(cluster);
        }
    }

    fn add_backend(&mut self, add: AddBackend, cx: &mut Cx<'_, Self>) {
        let cluster = self.model.clusters.get(&add.cluster_id);
        let is_pinned = cluster.map(|cluster| cluster.check.as_ref().is_some_and(needs_address));
        let refused = is_pinned.is_none_or(|is_pinned| is_pinned && add.unix_path.is_some());
        let order = match add.unix_path {
            Some(_) => RequestType::AddUnixBackend(add.to_owned()),
            None => RequestType::AddBackend(add.to_owned()),
        };
        if self.order(order, refused, cx) {
            let backend = Choice {
                id: add.backend_id,
                address: add.address.into(),
            };
            let backup = add.backup.unwrap_or(false);
            self.model
                .add_backend(&add.cluster_id, backend, add.unix_path, backup);
        }
    }

    fn remove_backend(&mut self, cluster: &str, gone: &Choice, cx: &mut Cx<'_, Self>) {
        let order = RequestType::RemoveBackend(RemoveBackend {
            cluster_id: cluster.to_owned(),
            backend_id: gone.id.to_owned(),
            address: gone.address.into(),
        });
        self.order(order, false, cx);
        self.model.remove_backend(cluster, gone);
    }

    /// Send the next order of a change of the check that carries header values,
    /// after `sozu_command_lib::protected_transaction`.
    fn protect(&mut self, give_up: bool, cx: &mut Cx<'_, Self>) {
        let Some(mut change) = self.change.take() else {
            self.prepare(cx);
            return;
        };
        let id = self.sites[change.site].id.to_owned();
        let mut send = |phase: ProtectedHealthCheckPhase, cx: &mut Cx<'_, Self>| {
            let order = ProtectedHealthCheckOrder {
                phase: phase.into(),
                cluster_id: id.to_owned(),
                version: change.version,
                prepare: None,
            };
            self.order(RequestType::ProtectedHealthCheckOrder(order), false, cx);
        };
        match (give_up, change.before.take()) {
            (true, before) => {
                send(ProtectedHealthCheckPhase::ProtectedHealthCheckAbort, cx);
                if let Some((check, secrets)) = before {
                    self.model.replace_protected(&id, check, secrets);
                }
            }
            (false, None) => {
                send(ProtectedHealthCheckPhase::ProtectedHealthCheckCommit, cx);
                let cluster = &self.model.clusters[&id];
                change.before = Some((cluster.check.to_owned(), cluster.secrets.to_owned()));
                let (check, secrets) = (change.check.to_owned(), change.secrets.to_owned());
                self.model.replace_protected(&id, Some(check), secrets);
                self.change = Some(change);
            }
            (false, Some(_)) => send(ProtectedHealthCheckPhase::ProtectedHealthCheckRelease, cx),
        }
    }

    fn prepare(&mut self, cx: &mut Cx<'_, Self>) {
        let mut sites = (0..).zip(&self.sites);
        let Some((site, _)) =
            sites.find(|(_, site)| site.headers && self.model.clusters.contains_key(&site.id))
        else {
            return;
        };
        let id = self.sites[site].id.to_owned();
        let (mut check, secrets) = (draw_check(cx.rng()), draw_secrets(cx.rng()));
        match check.mode() {
            HealthCheckMode::Tcp => check.set_mode(HealthCheckMode::Http),
            HealthCheckMode::Tls => check.set_mode(HealthCheckMode::Https),
            HealthCheckMode::Http | HealthCheckMode::Https => {}
        }
        if let Some(tls) = &mut check.tls {
            tls.verification = Some(BackendTlsVerification::CaCertificates.into());
            tls.ca_certificates = vec![CA.to_owned()];
        }
        if self.has_unix_backend(&id) {
            check.port = None;
            if let Some(tls) = &mut check.tls {
                tls.server_name = Some(NAME.to_owned());
            }
        }
        check.headers = names(&secrets);
        self.headers = names(&secrets);
        let value = |secret: &Secret| HealthCheckHeaderValue {
            name: secret.header.name.to_owned(),
            value: secret.value.to_owned().into_bytes(),
        };
        self.version += 1;
        let order = ProtectedHealthCheckOrder {
            phase: ProtectedHealthCheckPhase::ProtectedHealthCheckPrepare.into(),
            cluster_id: id.to_owned(),
            version: self.version,
            prepare: Some(SetProtectedHealthCheck {
                cluster_id: id,
                config: check.to_owned(),
                values: secrets.iter().map(value).collect(),
            }),
        };
        self.order(RequestType::ProtectedHealthCheckOrder(order), false, cx);
        self.change = Some(Change {
            site,
            version: self.version,
            check,
            secrets,
            before: None,
        });
    }

    /// A client comes for a cluster, and connects to the backend it is given.
    fn request(&mut self, cx: &mut Cx<'_, Self>) {
        let site = pick(cx.rng(), &self.sites);
        let chosen = self.worker.select(&site.id, site.udp, self.now);
        cx.record(Entry::Selected(site.id.to_owned(), chosen.to_owned()));
        self.model.select(&site.id, site.udp, chosen.as_ref());
        let Some(chosen) = chosen.filter(|_| !site.udp) else {
            return;
        };
        let mut backends = self.model.clusters[&site.id].backends.iter();
        let backend = backends.find(|one| one.id == chosen.id && one.address == chosen.address);
        let endpoint = backend.expect("a backend").endpoint(None);
        let accepted = match self.network.behaviour(&endpoint) {
            Some(Behaviour::Erratic) => cx.rng().chance(1, 2),
            // Any backend may be too busy for one connection.
            behaviour => behaviour.is_some_and(Behaviour::accepts) && cx.rng().chance(2, 3),
        };
        cx.record(Entry::Connected(accepted));
        self.worker.connected(&site.id, &chosen, accepted, self.now);
        self.model.connect(&site.id, &chosen, accepted);
    }

    /// Let some time go by. The nanoseconds count the calls, so that the clock
    /// never falls on the instant of a deadline, which an earlier call set.
    fn pass(&mut self, time: Duration, cx: &mut Cx<'_, Self>) {
        self.ticks += 1;
        let now = self.now + time;
        let whole = u64::try_from(now.as_millis()).expect("a short run");
        self.now = Duration::from_millis(whole) + Duration::from_nanos(self.ticks);
        cx.record(Entry::Now(self.now));
    }

    /// The event loop turns: it learns what moved, then polls the checkers.
    fn turn(&mut self, cx: &mut Cx<'_, Self>) {
        self.worker.listen();
        let opened = self.worker.poll(self.now);
        let count = worker::metrics(&[MISSING_SECRET]);
        let missed = count.get(MISSING_SECRET) != self.model.metrics.get(MISSING_SECRET);
        self.network.look(|connections| {
            for (prober, opened) in [Prober::Check, Prober::Udp].into_iter().zip(opened) {
                for connection in &connections[opened.clone()] {
                    cx.record(Entry::Opened(prober, connection.endpoint.to_owned()));
                }
                let ended = self
                    .model
                    .turn(prober, self.now, connections, opened, missed);
                for (probe, passed) in ended {
                    let endpoint = connections[probe.connection].endpoint.to_owned();
                    cx.record(Entry::Ended(prober, endpoint, passed));
                }
            }
        });
    }

    /// Sleep until just before or just after something is due.
    fn sleep(&mut self, cx: &mut Cx<'_, Self>) {
        let mut dates: Vec<Duration> = self.model.probes.iter().map(|one| one.deadline()).collect();
        for cluster in self.model.clusters.values() {
            for prober in [Prober::Check, Prober::Udp] {
                if let Some(next) = cluster.next_cycle(prober) {
                    let spread = cluster
                        .policy(prober)
                        .map_or(Duration::ZERO, |one| one.spread);
                    dates.extend([next, next + spread]);
                }
            }
        }
        let Some(date) = cx.rng().pick(&dates).copied() else {
            return;
        };
        let margin = Duration::from_millis(1);
        let date = if cx.rng().chance(1, 2) {
            date + margin
        } else {
            date.saturating_sub(margin)
        };
        self.pass(date.saturating_sub(self.now), cx);
    }

    fn behave(&mut self, behaviour: Behaviour, endpoint: Endpoint, cx: &mut Cx<'_, Self>) {
        let front = draw_front(cx.rng());
        cx.record(Entry::Behaves(endpoint.to_owned(), behaviour, front));
        self.network.behave(endpoint, behaviour, front);
    }
}

fn address(site: usize, host: u64, port: u16) -> SocketAddr {
    let address = format!("10.0.{site}.{host}:{port}");
    address.parse().expect("an address")
}

/// Where the backends of a cluster may be.
fn endpoints(site: usize) -> Vec<Endpoint> {
    let endpoints = (1..=3).map(|host| {
        let tcp = [8000, PROBE_PORT].map(|port| Endpoint::Tcp(address(site, host, port)));
        let udp = Endpoint::Udp(address(site, host, 8000));
        let unix = Endpoint::Unix(format!("/run/{site}-{host}.sock"));
        tcp.into_iter().chain([udp, unix])
    });
    endpoints.flatten().collect()
}

impl Walked for Checks {
    type Msg = Infallible;
    type Node = ();
    type Action = Action;
    type Event = Entry;

    fn new(cx: &mut Cx<'_, Self>) -> Self {
        let rng = cx.rng();
        let count = 1 + rng.below(3);
        let mut site = |index| Site {
            // The date of a cycle depends on the name of the cluster.
            id: format!("cluster-{index}-{}", rng.below(1000)),
            udp: rng.chance(1, 3),
            headers: index == 0,
        };
        let sites: Vec<Site> = (0..count).map(&mut site).collect();
        let network = Network::new(rng.fork());
        let mut checks = Checks {
            worker: Worker::new(network.clone(), rng.next_u64()),
            sites: sites.to_owned(),
            network,
            model: Model::default(),
            now: Duration::ZERO,
            ticks: 0,
            change: None,
            version: 0,
            headers: Vec::new(),
            events: Vec::new(),
        };
        cx.record(Entry::World(sites));
        for site in 0..checks.sites.len() {
            for endpoint in endpoints(site) {
                let behaviour = draw_behaviour(cx.rng());
                checks.behave(behaviour, endpoint, cx);
            }
            checks.add_cluster(site, cx);
            for _ in 0..1 + cx.rng().below(3) {
                let backend = checks.draw_backend(site, cx.rng());
                checks.add_backend(backend, cx);
            }
        }
        checks.events = worker::events();
        checks
    }

    fn actions() -> &'static [Action] {
        &[
            Action::Turn,
            Action::Wait,
            Action::Sleep,
            Action::Rush,
            Action::Exchange,
            Action::Listen,
            Action::Wake,
            Action::Behave,
            Action::AddBackend,
            Action::RemoveBackend,
            Action::ReplaceBackend,
            Action::AddCluster,
            Action::RemoveCluster,
            Action::SetCheck,
            Action::RemoveCheck,
            Action::Protect,
            Action::Request,
        ]
    }

    fn weight(action: Action, phase: Phase) -> u32 {
        match (action, phase) {
            (Action::Rush, _) => 12,
            // The backends are left alone in the tail.
            (_, Phase::Quiet | Phase::Settle) => 0,
            (Action::Turn | Action::Wait | Action::Sleep | Action::Exchange, _) => 12,
            (Action::Behave | Action::Request, _) => 6,
            (Action::Listen | Action::Protect, _) => 4,
            (Action::Wake | Action::AddBackend | Action::SetCheck | Action::AddCluster, _) => 3,
            (Action::RemoveBackend | Action::ReplaceBackend | Action::RemoveCheck, _) => 2,
            (Action::RemoveCluster, _) => 1,
        }
    }

    fn act(&mut self, action: Action, cx: &mut Cx<'_, Self>) {
        match action {
            Action::Turn => {
                let time = milliseconds(cx.rng(), 100);
                self.pass(time, cx);
                self.turn(cx);
            }
            Action::Wait => {
                let time = milliseconds(cx.rng(), 3_000);
                self.pass(time, cx);
                self.turn(cx);
            }
            Action::Sleep => {
                self.sleep(cx);
                self.turn(cx);
            }
            Action::Rush => {
                let moved = self.network.rush();
                // In the tail the turns of an exchange follow each other closely: a
                // backend that answers must not fail its checks for lack of time.
                let is_prompt = moved && cx.phase() == Phase::Settle;
                let time = milliseconds(cx.rng(), if is_prompt { 100 } else { 500 });
                self.pass(time, cx);
                self.turn(cx);
            }
            Action::Exchange => (0..=cx.rng().below(8)).for_each(|_| self.network.step()),
            Action::Listen => self.worker.listen(),
            Action::Wake => {
                let mut probes = self.model.probes.to_owned();
                // The prober of UDP clusters takes a connection that is still being
                // made for a failure, and no system announces one.
                probes.retain(|probe| probe.prober == Prober::Check || probe.is_ping());
                let token = |probe: &model::Probe| self.network.token(probe.connection);
                if let Some(token) = cx.rng().pick(&probes).and_then(token) {
                    self.worker.wake(token);
                }
            }
            Action::Behave => {
                let site = cx.rng().index(self.sites.len()).expect("a cluster");
                let endpoint = pick(cx.rng(), &endpoints(site));
                let behaviour = draw_behaviour(cx.rng());
                self.behave(behaviour, endpoint, cx);
            }
            Action::AddBackend => {
                let site = cx.rng().index(self.sites.len()).expect("a cluster");
                let mut backend = self.draw_backend(site, cx.rng());
                if self
                    .change
                    .as_ref()
                    .is_some_and(|change| change.site == site)
                {
                    // The check that comes, or that comes back, may have a port.
                    backend.unix_path = None;
                }
                self.add_backend(backend, cx);
            }
            Action::RemoveBackend => {
                if let Some((cluster, gone)) = self.pick_backend(cx.rng()) {
                    self.remove_backend(&cluster, &gone, cx);
                }
            }
            Action::ReplaceBackend => {
                if let Some((cluster, gone)) = self.pick_backend(cx.rng()) {
                    self.remove_backend(&cluster, &gone, cx);
                    let add = AddBackend {
                        cluster_id: cluster,
                        backend_id: gone.id,
                        address: gone.address.into(),
                        ..Default::default()
                    };
                    self.add_backend(add, cx);
                }
            }
            Action::AddCluster => {
                let site = cx.rng().index(self.sites.len()).expect("a cluster");
                if self
                    .change
                    .as_ref()
                    .is_none_or(|change| change.site != site)
                {
                    self.add_cluster(site, cx);
                }
            }
            Action::RemoveCluster => {
                if let Some(site) = self.pick_cluster(cx.rng()) {
                    let id = self.sites[site].id.to_owned();
                    self.order(RequestType::RemoveCluster(id.to_owned()), false, cx);
                    self.model.remove_cluster(&id);
                }
            }
            Action::SetCheck => {
                if let Some(site) = self.pick_cluster(cx.rng()) {
                    let check = self.draw_named_check(&self.sites[site], cx.rng());
                    let id = self.sites[site].id.to_owned();
                    let refused = needs_address(&check) && self.has_unix_backend(&id);
                    let order = SetHealthCheck {
                        cluster_id: id.to_owned(),
                        config: check.to_owned(),
                    };
                    if self.order(RequestType::SetHealthCheck(order), refused, cx) {
                        self.model.replace_check(&id, Some(check));
                    }
                }
            }
            Action::RemoveCheck => {
                if let Some(site) = self.pick_cluster(cx.rng()) {
                    let id = self.sites[site].id.to_owned();
                    let refused = self.model.clusters[&id].keeps_check();
                    let order = RequestType::RemoveHealthCheck(id.to_owned());
                    if self.order(order, refused, cx) {
                        self.model.replace_check(&id, None);
                    }
                }
            }
            Action::Protect => {
                let give_up = cx.rng().chance(1, 2);
                self.protect(give_up, cx);
            }
            Action::Request => self.request(cx),
        }
        self.events = worker::events();
        for event in &self.events {
            let about = format!("{:?} {:?}", event.cluster_id, event.backend_id);
            cx.record(Entry::Published(event.kind(), about));
        }
    }

    fn deliver(&mut self, message: Infallible, _cx: &mut Cx<'_, Self>) {
        match message {}
    }

    fn check(&mut self) {
        for site in &self.sites {
            let held = self.worker.held(&site.id, self.now);
            self.model.check_backends(&site.id, &held);
        }
        self.network
            .look(|connections| self.model.check_connections(connections));
        self.model.check_events(&self.events);
        self.events.clear();
        self.model.check_metrics(worker::metrics(METRICS));
        assert_eq!(
            self.worker.is_idle(),
            self.model.is_idle(),
            "nothing to poll"
        );
    }

    fn calm(&mut self, cx: &mut Cx<'_, Self>) {
        while self.change.is_some() {
            self.protect(false, cx);
        }
        for endpoint in (0..self.sites.len()).flat_map(endpoints) {
            let steady = [
                Behaviour::Answers(200),
                Behaviour::Answers(404),
                Behaviour::Answers(500),
                Behaviour::Rambles,
                Behaviour::Mute,
                Behaviour::Refuses,
            ];
            let behaviour = pick(cx.rng(), &steady);
            self.behave(behaviour, endpoint, cx);
        }
    }

    fn converged(&self) -> Result<(), String> {
        let backend = |endpoint: &Endpoint| self.network.backend(endpoint);
        self.model
            .settled(|endpoint| backend(endpoint).expect("a backend"))
    }

    fn sometimes_sites() -> &'static [&'static str] {
        model::SITES
    }

    fn describe(&self) -> String {
        format!("at {:?}: {:#?}", self.now, self.model)
    }
}

fn walk() -> Walk<Checks> {
    // No message and nothing to crash: every step is one of the actions.
    Walk::new()
        .deliver_weights(0, 0)
        .crash_weights(0, 0)
        .quiet_steps(0)
        // About 50 seconds, even if all the turns are short. A backend ends where its
        // probes say within 30: at worst it takes three probes that all last until a
        // timeout of 4 seconds, and only every other cycle can begin one.
        .settle_rounds(1000)
}

#[test]
fn health_check_walk_seed_sweep() {
    CAMPAIGN.walk(walk);
}

#[test]
fn health_check_walk_is_deterministic() {
    for seed in [0, 1, 0x5EED] {
        walk().check_determinism(seed).expect("a seed replays");
    }
}
