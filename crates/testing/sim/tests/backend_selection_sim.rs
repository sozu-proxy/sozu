//! Deterministic simulation of HTTP backend selection, driven by moonpool-sim
//! ([#1684](https://github.com/sozu-proxy/sozu/issues/1684)).
//!
//! The mux core reaches the worker's backends through one seam:
//! `Router::backend_from_request` borrows a `router::BackendSelector` for one
//! call and gets back an opaque `BackendId`, reserved but not dialled. This
//! harness owns that selector. It wraps a real `BackendMap` built with
//! `BackendMap::with_seed`, mints ids with `BackendId::new` from its own slot
//! table, and plays the embedder's half of the contract: it decides whether
//! each reserved dial connects, releases a failed dial's reservation with
//! `Backend::release_failed_dial`, records a connect's latency and success,
//! and closes connections it opened. It also plays the pool of idle connections
//! that a worker is about to have: half the requests are chosen a backend by
//! `BackendMap::select_for_request`, go on a connection of their session or on one
//! at rest when there is one, and dial otherwise. Reservation and resolution are separate
//! steps, so the harness can remove, re-add and upsert backends while a dial or
//! connection still holds the old `Rc`. Every load-balancing policy runs its
//! real code, including `LoadMetric::ConnectionTime` over `PeakEWMA` and
//! `LoadMetric::RequestLatency` over `RequestLatency`, which the harness feeds as
//! the mux does: a request waits for the dial it needs, which lasts, as the others
//! that share it over HTTP/2. Once on a backend it is answered, failed or given up
//! later, on the harness's clock.
//!
//! # What makes it deterministic
//!
//! Nothing here reads the wall clock after one base `Instant` is captured per
//! run, and nothing draws ambient entropy:
//!
//! - **Time.** The harness keeps its own virtual offset, advanced only by
//!   seeded draws, and hands `base + offset` to every selection, backoff and
//!   connection-time call. The core compares instants only relative to each
//!   other, so the base cannot leak into an outcome.
//! - **Randomness.** The map's generator (policy seeds and backoff jitter) is
//!   seeded from moonpool's seeded RNG, which also draws every workload step.
//!
//! The trace records what a selection decided — the cluster, the backend, the
//! `BackendId` slot in minting order, the sticky cookie answered — and every
//! reservation, release, close, add, remove and in-place upsert. It holds no
//! instant and no duration, so two runs of one seed must produce the same
//! bytes. `backend_selection_simulation_is_deterministic` checks exactly that,
//! and also checks absolute values, so a trace that is equal only because it
//! is empty cannot pass.
//!
//! # Why `run` never awaits
//!
//! Same constraint as `h2_simulation.rs`: `moonpool_sim::Workload` is
//! `#[async_trait]` without `?Send`, and `BackendMap` holds `Rc<RefCell<_>>`
//! backends. No `Rc` may live across a yield point, so the workload is one
//! synchronous loop and the clock is the harness's own, never
//! `ctx.time().sleep`.
//!
//! # Invariant
//!
//! After every step, each backend's `active_connections` equals the shadow
//! count this harness keeps: `+1` per reservation, `-1` per failed-dial release
//! and per close. A connection that comes to rest, and one taken from there,
//! move `Backend::connections_in_use` alone. Some clusters have a connection cap,
//! which changes at run time: a backend is chosen only with room for what is
//! asked, and nothing is refused while a backend that can open has some. That is LIFECYCLE §9 invariant 14's "selection reserves,
//! failure releases" rule, observed from outside the core. Removing a backend
//! with a pending reservation or live connection moves that exact allocation
//! from `Closing` to `Closed` only after its count drains to zero; a replacement
//! with the same `(backend_id, address)` is a distinct allocation and receives
//! every later selection. An upsert of a still-live identity preserves its
//! allocation and count. Each choice of a cluster that reads
//! `LoadMetric::RequestLatency` is judged as well, against the share of the request that the
//! harness works out for each backend from its weight, its expected latency and the requests
//! that the harness gave it: `LEAST_LOADED` chooses the backend that is owed the most, and over
//! the seeds of a sweep `POWER_OF_TWO` draws them by these shares. An end without an answer
//! never makes a backend look faster. A backend is silent only when it was asked for something
//! twice since it last gave a sign, and a request whose body its client still sends asks for
//! nothing. Each request that a backend was given counts there from
//! when it waits for its connection. Closing every connection at the end must bring every
//! backend incarnation back to zero.
//!
//! Every run proves those two pending/active scenarios first, with exactly two
//! adds, removes, upserts and retired drains. The seeded phase then weights
//! reservation, delayed resolution, close, add/re-add, in-place upsert, remove
//! and virtual-time advance as separate actions. Its counters make membership
//! coverage non-vacuous in the determinism campaign; a replay prints the exact
//! action trace.
//!
//! # Replay / sweep
//!
//! - `SOZU_BACKEND_SELECTION_SIM_SEED=<u64|0xhex>` — replay ONE seed and print
//!   its trace to stderr.
//! - `SOZU_BACKEND_SELECTION_SIM_SEEDS=<n>` — sweep `n` seeds (default 64).
//! - `SOZU_SIM_SEED_BASE=<u64|0xhex>` — start the sweep at that seed, rounded
//!   down to a multiple of four (default `0`); shared by every harness here.
//! - `SOZU_BACKEND_SELECTION_SIM_STEPS=<n>` — steps per seed (default 400).

use std::{
    cell::RefCell,
    collections::HashMap,
    fmt::Write as _,
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use moonpool_sim::{RandomProvider, SimContext, SimulationResult, Workload, current_sim_seed};
use rusty_ulid::Ulid;
use sozu_command_lib::proto::command::{LoadBalancingAlgorithms, LoadBalancingParams, LoadMetric};
use sozu_proto::{
    Protocol,
    backends::{Backend, BackendError, BackendMap, BackendStatus},
    protocol::{
        kawa_h1::editor::HttpContext,
        mux::{
            BackendId,
            router::{Affinity, BackendSelector, Router, SelectedBackend},
        },
    },
    request_latency::{SHORTEST, SUPPOSED},
    retry::{RetryAction, RetryPolicy},
};
use sozu_runtime_moonpool::net::SimStream;
use sozu_sim::{Campaign, run_seeds};

/// `SOZU_BACKEND_SELECTION_SIM_SEED`, `SOZU_BACKEND_SELECTION_SIM_SEEDS` and
/// `SOZU_BACKEND_SELECTION_SIM_STEPS`.
const CAMPAIGN: Campaign = Campaign {
    harness: env!("CARGO_CRATE_NAME"),
    knob: "BACKEND_SELECTION",
    seeds: 64,
    steps: 400,
};

const CLUSTERS: [&str; 2] = ["cluster-a", "cluster-b"];
const BACKENDS_PER_CLUSTER: u16 = 4;

/// The policies a cluster draws from, with the metric each reads.
const POLICIES: [(LoadBalancingAlgorithms, LoadMetric); 9] = [
    (LoadBalancingAlgorithms::RoundRobin, LoadMetric::Connections),
    (LoadBalancingAlgorithms::Random, LoadMetric::Connections),
    (
        LoadBalancingAlgorithms::LeastLoaded,
        LoadMetric::Connections,
    ),
    (
        LoadBalancingAlgorithms::LeastLoaded,
        LoadMetric::ConnectionTime,
    ),
    (
        LoadBalancingAlgorithms::LeastLoaded,
        LoadMetric::RequestLatency,
    ),
    (LoadBalancingAlgorithms::PowerOfTwo, LoadMetric::Connections),
    (
        LoadBalancingAlgorithms::PowerOfTwo,
        LoadMetric::ConnectionTime,
    ),
    (
        LoadBalancingAlgorithms::PowerOfTwo,
        LoadMetric::RequestLatency,
    ),
    (LoadBalancingAlgorithms::Hrw, LoadMetric::Connections),
];

/// The harness's selector: the worker's real backend map, and a slot table
/// of its own standing in for the session's `BackendRegistry`.
struct SimSelector<'a> {
    map: &'a mut BackendMap,
    slots: &'a mut Vec<Rc<RefCell<Backend>>>,
    retired: &'a [Rc<RefCell<Backend>>],
    selected_slot: &'a mut Option<usize>,
    needs: Needs,
    now: Instant,
}

/// What a request needs of the backend it is given.
#[derive(Clone, Copy, Debug)]
enum Needs {
    /// A new connection, reserved with the choice.
    Connection,
    /// What `BackendMap::select_for_request` says. Its session holds an HTTP/2
    /// connection to the backend of this slot, with room for a stream.
    Request { own: Option<usize> },
}

impl BackendSelector for SimSelector<'_> {
    fn select(
        &mut self,
        cluster_id: &str,
        affinity: Affinity<'_>,
        key: Option<u64>,
    ) -> Result<SelectedBackend, BackendError> {
        let cookie = match affinity {
            Affinity::Sticky(cookie) => cookie,
            Affinity::Unpinned => None,
        };
        let handle = match (self.needs, cookie) {
            (Needs::Connection, Some(cookie)) => self
                .map
                .reserve_sticky_backend(cluster_id, cookie, key, self.now)?,
            (Needs::Connection, None) => self.map.reserve_backend(cluster_id, key, self.now)?,
            (Needs::Request { own }, _) => {
                let own = own.map(|slot| &self.slots[slot]);
                let has_stream_room = |backend: &Rc<RefCell<Backend>>| {
                    own.is_some_and(|own| Rc::ptr_eq(own, backend))
                };
                self.map.select_for_request(
                    cluster_id,
                    cookie,
                    key,
                    self.now,
                    &[],
                    &has_stream_room,
                )?
            }
        };
        let (backend_id, address, cookie) = {
            let backend = handle.borrow();
            (
                backend.backend_id.clone(),
                backend.address,
                backend.sticky_cookie().to_owned(),
            )
        };
        let sticky_session = match affinity {
            Affinity::Sticky(_) => Some(cookie),
            Affinity::Unpinned => None,
        };
        // Slots in minting order, one per distinct backend, as the mux's
        // registry numbers them.
        let slot = match self
            .slots
            .iter()
            .position(|known| Rc::ptr_eq(known, &handle))
        {
            Some(slot) => slot,
            None => {
                self.slots.push(handle);
                self.slots.len() - 1
            }
        };
        assert!(
            self.retired
                .iter()
                .all(|retired| !Rc::ptr_eq(retired, &self.slots[slot])),
            "seed={:#x}: a retired backend allocation was selected again",
            current_sim_seed()
        );
        *self.selected_slot = Some(slot);
        Ok(SelectedBackend {
            backend: BackendId::new(slot, Rc::from(backend_id.as_str()), address),
            sticky_session,
        })
    }
}

/// What one run observed, for the determinism guard.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RunRecord {
    trace: Vec<u8>,
    selections: usize,
    failed_dials: usize,
    closes: usize,
    /// Requests that went on a connection at rest, and those of them whose
    /// backend was at its cap.
    reuses: usize,
    reuses_at_cap: usize,
    /// Requests that went on an HTTP/2 connection of their session.
    streams: usize,
    /// Requests of a cluster whose backends had no room.
    refusals: usize,
    sticky_answers: usize,
    /// Cookies that led a request to a backend without a sticky id.
    followed_backend_ids: usize,
    backend_adds: usize,
    backend_removes: usize,
    backend_upserts: usize,
    retired_drains: usize,
    random_reservations: usize,
    random_resolutions: usize,
    random_backend_adds: usize,
    random_backend_readds: usize,
    random_backend_removes: usize,
    random_backend_upserts: usize,
    /// Clusters whose policy draws from the map's generator (`Random`,
    /// `PowerOfTwo`), so the guard can require that the map's seed was
    /// exercised and not only the workload's.
    seeded_policies: usize,
    /// Requests that were answered, failed and given up.
    answers: usize,
    failures: usize,
    withdrawals: usize,
    /// Uploads whose last byte went, and times that a backend was silent for longer than what
    /// is known of it.
    uploads: usize,
    silences: usize,
    /// Requests that went to a backend when its connection opened, and those that waited for
    /// one that did not.
    releases: usize,
    unsent: usize,
    /// Choices by latency that were judged, with an average to compare.
    latency_choices: usize,
}

/// The requests that each backend of a list should have got by its shares, less those that it
/// got, since the list last changed.
#[derive(Default)]
struct Ledger {
    owed: HashMap<*const RefCell<Backend>, f64>,
    /// The requests that a backend got while none could open, each of them by a share that this
    /// harness did not judge.
    unseen: u32,
}

/// A backend may be owed a request for each of the others that are out for a while, and that
/// got theirs before.
const OWED_AT_MOST: f64 = 2.0;

/// What the policy rounds of a share adds up to less than this: it counts in parts of a request,
/// 2^32 of them.
const ROUNDED: f64 = 1e-6;

/// The choices by latency under `POWER_OF_TWO`, which draws: the chance that each chosen backend
/// had, less the average one of the backends when they are drawn by these chances, and the
/// variance of that sum.
///
/// One run has too few choices to tell a wrong share from a little luck. All the runs of a sweep
/// together do.
#[derive(Clone, Copy, Debug, Default)]
struct Draws {
    surplus: f64,
    variance: f64,
}

impl Draws {
    fn add(&mut self, chances: &[f64], chosen: usize) {
        let power = |n: i32| chances.iter().map(|chance| chance.powi(n)).sum::<f64>();
        self.surplus += chances[chosen] - power(2);
        self.variance += (power(3) - power(2).powi(2)).max(0.0);
    }

    /// Less than six standard deviations, or two draws when nearly all were certain.
    fn are_likely(&self) -> bool {
        self.surplus.powi(2) <= 36.0 * self.variance + 4.0
    }
}

type RecordSink = Arc<Mutex<Vec<RunRecord>>>;

struct BackendSelectionWorkload {
    steps: usize,
    verbose: bool,
    sink: Option<RecordSink>,
    /// Where each run adds its own.
    draws: Arc<Mutex<Draws>>,
}

#[derive(Clone, Debug)]
struct BackendIdentity {
    cluster_id: Arc<str>,
    backend_id: String,
    address: SocketAddr,
    sticky_id: Option<String>,
}

/// A request that a backend works on.
#[derive(Clone, Copy, Debug)]
struct Exchange {
    slot: usize,
    /// When it went there, and then when the last of it did.
    sent_at: Duration,
    /// Whether the last of it went there. It is an upload otherwise, which its client sends.
    is_whole: bool,
    /// Whether the head of its answer is still to come.
    is_due: bool,
}

#[derive(Clone, Copy, Debug)]
enum DialOutcome {
    Failed,
    Connected(Duration),
}

/// The state one run drives. Built and dropped inside `run`, never held across
/// a yield point (see the module docs).
struct Harness {
    map: BackendMap,
    slots: Vec<Rc<RefCell<Backend>>>,
    router: Router<SimStream>,
    /// Expected `active_connections` per slot.
    shadow: HashMap<usize, usize>,
    /// Slots of the connections this harness dialled successfully and has
    /// not closed yet, in dial order.
    open: Vec<usize>,
    /// Slots of the connections at rest, in the order of their return.
    idle: Vec<usize>,
    /// Slots reserved by selection whose dial has not resolved yet.
    pending: Vec<usize>,
    /// How many requests wait for each dial of `pending`.
    carried: Vec<usize>,
    /// What the backends work on, in the order of departure.
    exchanges: Vec<Exchange>,
    /// How many times each slot was asked for something, a connection or an answer, since it
    /// last gave a sign.
    asked: HashMap<usize, usize>,
    /// What each cluster that reads latencies under `LEAST_LOADED` owes to its backends.
    owed: [Ledger; CLUSTERS.len()],
    draws: Draws,
    /// The policy of each cluster, with its metric.
    policies: [(LoadBalancingAlgorithms, LoadMetric); CLUSTERS.len()],
    /// The connection cap of each backend, per cluster.
    caps: [Option<usize>; CLUSTERS.len()],
    /// Allocations removed from the live map while a pending dial or open
    /// connection still owns them.
    retired: Vec<Rc<RefCell<Backend>>>,
    /// Exact identities removed by the seeded workload and available for a
    /// later re-add as a distinct allocation.
    removed_identities: Vec<BackendIdentity>,
    next_dynamic_backend: u16,
    base: Instant,
    offset: Duration,
    record: RunRecord,
}

impl Harness {
    fn new(ctx: &SimContext) -> Self {
        let base = Instant::now();
        let mut map = BackendMap::with_seed(ctx.random().random_range(0..u64::MAX));
        let mut record = RunRecord::default();
        let mut policies = [POLICIES[0]; CLUSTERS.len()];
        for (cluster_index, cluster) in CLUSTERS.iter().enumerate() {
            let (policy, metric) = POLICIES[ctx.random().random_range(0..POLICIES.len())];
            policies[cluster_index] = (policy, metric);
            map.set_load_balancing_policy_for_cluster(cluster, policy, Some(metric));
            if matches!(
                policy,
                LoadBalancingAlgorithms::Random | LoadBalancingAlgorithms::PowerOfTwo
            ) {
                record.seeded_policies += 1;
            }
            let _ = writeln!(
                TraceLine(&mut record.trace),
                "cluster {cluster} policy={policy:?} metric={metric:?}"
            );
            for index in 0..BACKENDS_PER_CLUSTER {
                let port = 20_000 + 100 * cluster_index as u16 + index;
                // Half the backends carry a sticky id of their own; the others
                // answer with their backend id.
                let sticky_id = (index % 2 == 0).then(|| format!("{cluster}-sticky-{index}"));
                map.add_backend(
                    cluster,
                    Backend::new_at(
                        &format!("{cluster}-{index}"),
                        SocketAddr::from(([10, 0, cluster_index as u8, index as u8], port)),
                        sticky_id,
                        Some(LoadBalancingParams {
                            weight: 30 * i32::from(index + 1),
                        }),
                        None,
                        base,
                    ),
                );
            }
        }
        let mut harness = Harness {
            map,
            slots: Vec::new(),
            router: Router::new(Duration::from_secs(10), Duration::from_secs(10)),
            shadow: HashMap::new(),
            open: Vec::new(),
            idle: Vec::new(),
            pending: Vec::new(),
            carried: Vec::new(),
            exchanges: Vec::new(),
            asked: HashMap::new(),
            owed: Default::default(),
            draws: Draws::default(),
            policies,
            caps: [None; CLUSTERS.len()],
            retired: Vec::new(),
            removed_identities: Vec::new(),
            next_dynamic_backend: 0,
            base,
            offset: Duration::ZERO,
            record,
        };
        for cluster in 0..CLUSTERS.len() {
            harness.set_random_cap(ctx, cluster);
        }
        harness
    }

    /// Give the backends of a cluster another cap, or none. The connections at
    /// rest that it leaves no place for are closed, oldest first.
    fn set_random_cap(&mut self, ctx: &SimContext, cluster: usize) {
        let cap = ctx
            .random()
            .random_bool(0.6)
            .then(|| ctx.random().random_range(1..6u32));
        self.map
            .set_max_connections_per_backend_for_cluster(CLUSTERS[cluster], cap);
        self.caps[cluster] = cap.map(|cap| cap as usize);
        self.trace(format_args!("cap {} -> {cap:?}", CLUSTERS[cluster]));
        while let Some(index) = self.idle.iter().position(|&slot| {
            self.cluster_of(slot) == Some(cluster)
                && cap.is_some_and(|cap| self.count(slot) > cap as usize)
        }) {
            self.close_idle(index);
        }
    }

    /// The cluster of a backend that the configuration still has.
    fn cluster_of(&self, slot: usize) -> Option<usize> {
        CLUSTERS.iter().position(|cluster| {
            let backends = self.map.backends[*cluster].backends();
            backends
                .iter()
                .any(|live| Rc::ptr_eq(live, &self.slots[slot]))
        })
    }

    /// The connections to a backend that this harness counts, dials included.
    fn count(&self, slot: usize) -> usize {
        self.shadow.get(&slot).copied().unwrap_or(0)
    }

    /// Whether `backend` has room for a request that needs `needs`, as this
    /// harness counts.
    fn has_room(&self, cluster: usize, backend: &Rc<RefCell<Backend>>, needs: Needs) -> bool {
        let known = |handle: &Rc<RefCell<Backend>>| Rc::ptr_eq(handle, backend);
        let Some(slot) = self.slots.iter().position(known) else {
            // Nothing was ever opened to it.
            return true;
        };
        self.caps[cluster].is_none_or(|cap| self.count(slot) < cap)
            || match needs {
                Needs::Connection => false,
                Needs::Request { own } => own == Some(slot) || self.idle.contains(&slot),
            }
    }

    /// The connection at `index` of those at rest closes.
    fn close_idle(&mut self, index: usize) {
        let slot = self.idle.remove(index);
        self.slots[slot].borrow_mut().resume_connection();
        self.open.push(slot);
        self.close_slot(slot);
    }

    /// One of the open connections comes to rest, unless its backend left
    /// the configuration: it then closes.
    fn rest_one(&mut self, ctx: &SimContext) {
        if self.open.is_empty() {
            return;
        }
        let slot = self.open[ctx.random().random_range(0..self.open.len())];
        let Some(cluster) = self.cluster_of(slot) else {
            self.close_slot(slot);
            return;
        };
        if self.caps[cluster].is_some_and(|cap| self.count(slot) > cap) {
            self.close_slot(slot);
            return;
        }
        let open_index = self.open.iter().position(|open| *open == slot);
        self.open.swap_remove(open_index.expect("just drawn"));
        self.slots[slot].borrow_mut().rest_connection();
        self.idle.push(slot);
        self.trace(format_args!("rest slot={slot}"));
    }

    fn now(&self) -> Instant {
        self.base + self.offset
    }

    fn trace(&mut self, line: std::fmt::Arguments<'_>) {
        let _ = TraceLine(&mut self.record.trace).write_fmt(line);
        self.record.trace.push(b'\n');
    }

    /// Reserve one request through the real router and leave its dial pending.
    fn reserve_connection(
        &mut self,
        cluster: &str,
        sticks: bool,
        cookie: Option<String>,
    ) -> Option<usize> {
        self.reserve_request(cluster, sticks, cookie, Needs::Connection)
    }

    /// Give one request a backend through the real router. Its dial is left
    /// pending, unless it finds a connection as `needs` lets it.
    fn reserve_request(
        &mut self,
        cluster: &str,
        sticks: bool,
        cookie: Option<String>,
        needs: Needs,
    ) -> Option<usize> {
        let cluster_index = CLUSTERS.iter().position(|known| *known == cluster);
        let cluster_index = cluster_index.expect("a known cluster");
        let mut context = HttpContext::new(
            Ulid::from(0u128),
            Ulid::from(0u128),
            Protocol::HTTP,
            SocketAddr::from(([127, 0, 0, 1], 80)),
            None,
            "SOZUBALANCEID".to_owned(),
            "Sozu-Id".to_owned(),
            false,
            false,
        );
        context.sticky_session_found = cookie.clone();

        let now = self.now();
        // The backend the cookie names, by its sticky id or, when it has
        // none, by its backend id, if it has room.
        let named = cookie.as_deref().filter(|_| sticks).and_then(|cookie| {
            self.map
                .backends
                .get(cluster)?
                .backends()
                .iter()
                .find(|backend| {
                    let backend = backend.borrow();
                    match &backend.sticky_id {
                        Some(sticky_id) => sticky_id == cookie,
                        None => backend.backend_id == cookie,
                    }
                })
                .filter(|backend| backend.borrow().can_open(now))
                .filter(|backend| self.has_room(cluster_index, backend, needs))
                .cloned()
        });
        // The backends that may be chosen while one of them has room.
        let mut with_room = Vec::new();
        for backend in self.map.backends[cluster].backends() {
            if backend.borrow().can_open(now) && self.has_room(cluster_index, backend, needs) {
                with_room.push(Rc::clone(backend));
            }
        }
        // What each one should get, before the choice changes anything.
        let chances = self.latency_chances(cluster_index, &with_room);
        let mut selected_slot = None;
        let selected = {
            let mut selector = SimSelector {
                map: &mut self.map,
                slots: &mut self.slots,
                retired: &self.retired,
                selected_slot: &mut selected_slot,
                needs,
                now,
            };
            self.router
                .backend_from_request(cluster, sticks, &mut context, &mut selector)
        };
        let backend = match selected {
            Ok(backend) => backend,
            Err(_) => {
                assert!(
                    with_room.is_empty(),
                    "seed={:#x}: {needs:?} was refused, and {} has room for it",
                    current_sim_seed(),
                    with_room[0].borrow().backend_id
                );
                self.record.refusals += 1;
                self.trace(format_args!(
                    "select {cluster} stick={sticks} cookie={cookie:?} -> none"
                ));
                return None;
            }
        };
        let slot = selected_slot.expect("the selector records the slot it minted");
        assert!(
            self.has_room(cluster_index, &self.slots[slot], needs)
                && (with_room.is_empty()
                    || with_room
                        .iter()
                        .any(|backend| Rc::ptr_eq(backend, &self.slots[slot]))),
            "seed={:#x}: {} was selected, and has no room for {needs:?}",
            current_sim_seed(),
            backend.backend_id
        );
        if let Some(named) = named {
            assert!(
                Rc::ptr_eq(&named, &self.slots[slot]),
                "seed={:#x}: the cookie {cookie:?} names a live backend, and {} was selected",
                current_sim_seed(),
                backend.backend_id
            );
            self.record.followed_backend_ids += usize::from(named.borrow().sticky_id.is_none());
        } else if let Some(chances) = chances {
            self.judge_latency_choice(cluster_index, slot, &with_room, &chances);
        } else {
            self.owed[cluster_index].unseen += 1;
        }
        let how = self.connect(cluster_index, slot, needs);
        self.record.selections += 1;
        if context.sticky_session.is_some() {
            self.record.sticky_answers += 1;
        }
        assert_eq!(
            context.backend_id.as_deref(),
            Some(&*backend.backend_id),
            "seed={:#x}: the request must be stamped with the selected backend",
            current_sim_seed()
        );
        assert_eq!(
            context.sticky_session.is_some(),
            sticks,
            "seed={:#x}: a sticky answer exactly when the frontend sticks",
            current_sim_seed()
        );
        self.trace(format_args!(
            "select {cluster} stick={sticks} cookie={cookie:?} -> slot={slot} backend={} sticky={:?} \
             {how}",
            backend.backend_id, context.sticky_session
        ));
        Some(slot)
    }

    /// The share of the next request that the backend at `rank` should get among those at
    /// `among`, in a cluster that compares latencies: its weight, divided by the square of how
    /// many times slower than the fastest one it is, and of how many times more requests than
    /// its weight gives it, and one more, it was given by this harness.
    fn latency_share(
        &self,
        with_room: &[Rc<RefCell<Backend>>],
        among: &[usize],
        rank: usize,
    ) -> f64 {
        // A backend without a weight counts as one of weight 100.
        let weight = |rank: usize| {
            let backend = with_room[rank].borrow();
            let parameters = backend.load_balancing_parameters.as_ref();
            parameters.map_or(100.0, |its| f64::from(its.weight))
        };
        let given = |rank: usize| self.given(&with_room[rank]) as f64;
        let averages = among
            .iter()
            .filter_map(|&rank| with_room[rank].borrow().average_latency());
        let fastest = averages.min_by(f64::total_cmp).unwrap_or(SUPPOSED);
        let expected = with_room[rank]
            .borrow()
            .expected_latency(fastest, self.now());
        assert!(
            expected >= fastest,
            "seed={:#x}: an answer should take {expected} ns, and the fastest takes {fastest}",
            current_sim_seed()
        );
        let (weights, all_given) = among.iter().fold((0.0, 0.0), |(weights, all), &rank| {
            (weights + weight(rank), all + given(rank))
        });
        let crowding = given(rank) / (all_given * weight(rank) / weights + 1.0);
        weight(rank) / (expected / fastest * crowding.max(1.0)).powi(2)
    }

    /// How likely each backend of `with_room` is to be chosen, in a cluster that compares
    /// latencies. Under `LEAST_LOADED` that is what the request adds to what it is owed.
    fn latency_chances(
        &self,
        cluster: usize,
        with_room: &[Rc<RefCell<Backend>>],
    ) -> Option<Vec<f64>> {
        if self.policies[cluster].1 != LoadMetric::RequestLatency || with_room.is_empty() {
            return None;
        }
        let all: Vec<usize> = (0..with_room.len()).collect();
        let chances = match self.policies[cluster].0 {
            LoadBalancingAlgorithms::LeastLoaded => {
                let shares = all
                    .iter()
                    .map(|&rank| self.latency_share(with_room, &all, rank));
                let shares: Vec<f64> = shares.collect();
                let whole: f64 = shares.iter().sum();
                shares.iter().map(|share| share / whole).collect()
            }
            LoadBalancingAlgorithms::PowerOfTwo if all.len() == 1 => vec![1.0],
            LoadBalancingAlgorithms::PowerOfTwo => {
                // Each pair is drawn as often, and the two share the request.
                let pairs = (all.len() * (all.len() - 1) / 2) as f64;
                let chance = |rank: usize| {
                    let others = all.iter().filter(|&&other| other != rank);
                    let wins = others.map(|&other| {
                        let share = |rank| self.latency_share(with_room, &[rank, other], rank);
                        let its = share(rank);
                        let others = self.latency_share(with_room, &[rank, other], other);
                        its / (its + others)
                    });
                    wins.sum::<f64>() / pairs
                };
                all.iter().map(|&rank| chance(rank)).collect()
            }
            policy => unreachable!("{policy:?} reads no load"),
        };
        Some(chances)
    }

    /// Judge the choice of the backend of `slot`, when those of `with_room` had `chances`
    /// ([`Self::latency_chances`]).
    ///
    /// Under `LEAST_LOADED`, the backend that is owed the most gets the request, so that none is
    /// ever owed two of them. `POWER_OF_TWO` draws, and its choices are judged together
    /// ([`Draws`]).
    fn judge_latency_choice(
        &mut self,
        cluster: usize,
        slot: usize,
        with_room: &[Rc<RefCell<Backend>>],
        chances: &[f64],
    ) {
        let chosen = with_room
            .iter()
            .position(|backend| Rc::ptr_eq(backend, &self.slots[slot]))
            .expect("a backend with room is chosen while there is one");
        let sum: f64 = chances.iter().sum();
        assert!((sum - 1.0).abs() < 1e-9, "premise: {chances:?}");
        self.record.latency_choices += usize::from(with_room.len() > 1);
        if self.policies[cluster].0 == LoadBalancingAlgorithms::PowerOfTwo {
            self.draws.add(chances, chosen);
            return;
        }
        let ledger = &mut self.owed[cluster];
        let mut owed = Vec::new();
        for (rank, backend) in with_room.iter().enumerate() {
            let its = ledger.owed.entry(Rc::as_ptr(backend)).or_default();
            *its += chances[rank];
            owed.push(*its);
            *its -= f64::from(u8::from(rank == chosen));
        }
        let most = owed.iter().copied().fold(f64::MIN, f64::max);
        assert!(
            ledger.unseen > 0 || owed[chosen] > most - ROUNDED,
            "seed={:#x}: {} was chosen by latency, and is the backend {chosen} of those that are \
             owed {owed:?} requests, this one included, which is shared by {chances:?}",
            current_sim_seed(),
            self.slots[slot].borrow().backend_id,
        );
        for backend in with_room {
            let owed = ledger.owed[&Rc::as_ptr(backend)];
            // A request that was chosen a backend while none could open is not in this ledger.
            let most = OWED_AT_MOST + f64::from(ledger.unseen);
            assert!(
                owed.abs() <= most,
                "seed={:#x}: {} was chosen by latency, and {} is owed {owed} requests, when the \
                 next one is shared by {chances:?}",
                current_sim_seed(),
                self.slots[slot].borrow().backend_id,
                backend.borrow().backend_id
            );
        }
    }

    /// The requests that `backend` was given and that have not ended, by what this harness did.
    fn given(&self, backend: &Rc<RefCell<Backend>>) -> usize {
        let is_there = |slot: usize| Rc::ptr_eq(&self.slots[slot], backend);
        let dials = self.pending.iter().zip(&self.carried);
        let held = dials.filter(|(slot, _)| is_there(**slot));
        let sent = self.exchanges.iter().filter(|its| is_there(its.slot));
        held.map(|(_, count)| count).sum::<usize>() + sent.count()
    }

    /// One more request waits for one of the dials, or one waits no longer: its client left.
    fn join_or_leave_dial(&mut self, ctx: &SimContext, joins: bool) {
        if self.pending.is_empty() {
            return;
        }
        let index = ctx.random().random_range(0..self.pending.len());
        let slot = self.pending[index];
        let now = self.now();
        let latency = &mut self.slots[slot].borrow_mut().request_latency;
        if joins {
            latency.hold(now);
            *self.asked.entry(slot).or_default() += 1;
            self.carried[index] += 1;
        } else if self.carried[index] > 0 {
            latency.withdraw(now);
            self.carried[index] -= 1;
            self.record.unsent += 1;
        }
    }

    /// A request goes on one of the open connections, whole or not.
    fn send_request(&mut self, ctx: &SimContext) {
        if self.open.is_empty() {
            return;
        }
        let slot = self.open[ctx.random().random_range(0..self.open.len())];
        let is_whole = ctx.random().random_range(0..4u8) > 0;
        let mut backend = self.slots[slot].borrow_mut();
        backend.request_latency.requests_sent(1);
        backend.active_requests += 1;
        drop(backend);
        self.exchanges.push(Exchange {
            slot,
            sent_at: self.offset,
            is_whole,
            is_due: true,
        });
        if is_whole {
            self.ask(slot);
        }
        self.trace(format_args!("request slot={slot}, whole={is_whole}"));
    }

    /// The backend of `slot` has the last of a request.
    fn ask(&mut self, slot: usize) {
        let now = self.now();
        self.slots[slot].borrow_mut().request_latency.asked(now);
        *self.asked.entry(slot).or_default() += 1;
    }

    /// One of the requests goes on: the last of it goes to its backend, or it is answered, and
    /// ends then or later, or it ends without an answer.
    fn move_exchange(&mut self, ctx: &SimContext) {
        if self.exchanges.is_empty() {
            return;
        }
        let index = ctx.random().random_range(0..self.exchanges.len());
        let outcome = ctx.random().random_range(0..10u8);
        let exchange = &mut self.exchanges[index];
        if exchange.is_due && !exchange.is_whole && outcome % 2 == 0 {
            (exchange.is_whole, exchange.sent_at) = (true, self.offset);
            let slot = exchange.slot;
            self.ask(slot);
            self.record.uploads += 1;
            return;
        }
        self.end_or_answer(index, outcome);
    }

    fn end_or_answer(&mut self, index: usize, outcome: u8) {
        let Exchange {
            slot,
            sent_at,
            is_whole,
            is_due,
        } = self.exchanges[index];
        let now = self.now();
        let took = self.offset - sent_at;
        // A backend that has not the whole of a request may wait for its client.
        let waited = if is_whole { took } else { Duration::ZERO };
        let mut backend = self.slots[slot].borrow_mut();
        let mut has_ended = true;
        let what = match (is_due, outcome) {
            (false, _) => "ended",
            (true, 0..6) => {
                backend.request_latency.answered(took, now);
                self.asked.remove(&slot);
                self.record.answers += 1;
                // Its body may be long.
                has_ended = outcome < 4;
                "answered"
            }
            (true, _) => {
                let settled = |backend: &Backend| backend.request_latency.settled(SHORTEST, now);
                let before = settled(&backend);
                let what = if outcome < 8 {
                    backend.request_latency.failed(waited, now);
                    self.asked.remove(&slot);
                    self.record.failures += 1;
                    "failed"
                } else {
                    backend.request_latency.given_up(waited, now);
                    self.record.withdrawals += 1;
                    "given up"
                };
                assert!(
                    settled(&backend) >= before,
                    "seed={:#x}: a request made slot {slot} look faster as it was {what}",
                    current_sim_seed()
                );
                what
            }
        };
        assert!(backend.expected_latency(SHORTEST, now).is_finite());
        if has_ended {
            backend.active_requests -= 1;
        }
        drop(backend);
        if has_ended {
            self.exchanges.remove(index);
        } else {
            self.exchanges[index].is_due = false;
        }
        self.trace(format_args!(
            "request slot={slot} -> {what}, ends={has_ended}"
        ));
    }

    /// Put on a connection the request that was given the backend of `slot`: on
    /// that of its session, on the last one that came to rest, or on a new one.
    fn connect(&mut self, cluster: usize, slot: usize, needs: Needs) -> &'static str {
        if let Needs::Request { own } = needs {
            if own == Some(slot) {
                self.record.streams += 1;
                return "on a stream";
            }
            if let Some(index) = self.idle.iter().rposition(|idle| *idle == slot) {
                self.idle.remove(index);
                self.slots[slot].borrow_mut().resume_connection();
                self.open.push(slot);
                self.record.reuses += 1;
                let is_full = self.caps[cluster].is_some_and(|cap| self.count(slot) >= cap);
                self.record.reuses_at_cap += usize::from(is_full);
                return "reused";
            }
            self.map
                .reserve_chosen(CLUSTERS[cluster], &self.slots[slot])
                .expect("a chosen backend is in the configuration");
        }
        let now = self.now();
        self.slots[slot].borrow_mut().request_latency.hold(now);
        *self.asked.entry(slot).or_default() += 1;
        self.pending.push(slot);
        self.carried.push(1);
        *self.shadow.entry(slot).or_default() += 1;
        "to dial"
    }

    /// Resolve one pending dial. A connected dial keeps the reservation until
    /// the matching connection closes; a failed dial releases it immediately.
    fn resolve_pending(&mut self, slot: usize, outcome: DialOutcome) {
        let pending_index = self
            .pending
            .iter()
            .position(|pending| *pending == slot)
            .expect("the dial being resolved is pending");
        self.pending.swap_remove(pending_index);
        let carried = self.carried.swap_remove(pending_index);
        let now = self.now();

        match outcome {
            DialOutcome::Failed => {
                let handle = Rc::clone(&self.slots[slot]);
                handle.borrow_mut().release_failed_dial(now, self.map.rng());
                for _ in 0..carried {
                    handle.borrow_mut().request_latency.withdraw(now);
                }
                self.record.unsent += carried;
                *self.shadow.get_mut(&slot).expect("reserved above") -= 1;
                self.record.failed_dials += 1;
                self.trace(format_args!("dial slot={slot} -> failed, released"));
            }
            DialOutcome::Connected(latency) => {
                {
                    let mut connected = self.slots[slot].borrow_mut();
                    connected.set_connection_time(latency, now);
                    connected.retry_policy.succeed(now);
                    connected.failures = 0;
                    if carried > 0 {
                        connected.request_latency.release(carried);
                        connected.active_requests += carried;
                    }
                }
                if carried > 0 {
                    self.asked.remove(&slot);
                    self.ask(slot);
                }
                let sent_at = self.offset;
                self.exchanges.extend((0..carried).map(|_| Exchange {
                    slot,
                    sent_at,
                    is_whole: true,
                    is_due: true,
                }));
                self.record.releases += carried;
                self.open.push(slot);
                self.trace(format_args!(
                    "dial slot={slot} -> connected in {}ms",
                    latency.as_millis()
                ));
            }
        }
    }

    /// One request of a random cluster selects a backend, and its dial, if it
    /// needs one, connects or fails.
    fn select_and_dial(&mut self, ctx: &SimContext) {
        let dials = self.pending.len();
        let Some(slot) = self.reserve_random_request(ctx) else {
            return;
        };
        if self.pending.len() == dials {
            return;
        }
        let outcome = if ctx.random().random_bool(0.2) {
            DialOutcome::Failed
        } else {
            DialOutcome::Connected(Duration::from_millis(ctx.random().random_range(1..200)))
        };
        self.resolve_pending(slot, outcome);
    }

    fn reserve_random_request(&mut self, ctx: &SimContext) -> Option<usize> {
        let cluster = CLUSTERS[ctx.random().random_range(0..CLUSTERS.len())];
        let sticks = ctx.random().random_bool(0.4);
        let cookie = match ctx.random().random_range(0..4u8) {
            0 => None,
            1 => Some(format!(
                "{cluster}-sticky-{}",
                2 * ctx.random().random_range(0..BACKENDS_PER_CLUSTER / 2)
            )),
            2 => Some(format!(
                "{cluster}-{}",
                2 * ctx.random().random_range(0..BACKENDS_PER_CLUSTER / 2) + 1
            )),
            _ => Some("no-such-backend".to_owned()),
        };
        let needs = if ctx.random().random_bool(0.5) {
            Needs::Connection
        } else {
            let holds_http2 = !self.open.is_empty() && ctx.random().random_bool(0.2);
            let own = holds_http2.then(|| self.open[ctx.random().random_range(0..self.open.len())]);
            Needs::Request { own }
        };
        self.reserve_request(cluster, sticks, cookie, needs)
    }

    fn live_identity_for_slot(&self, slot: usize) -> BackendIdentity {
        let handle = &self.slots[slot];
        for (cluster_id, list) in &self.map.backends {
            if let Some(live) = list.backends().iter().find(|live| Rc::ptr_eq(live, handle)) {
                let backend = live.borrow();
                return BackendIdentity {
                    cluster_id: cluster_id.clone(),
                    backend_id: backend.backend_id.clone(),
                    address: backend.address,
                    sticky_id: backend.sticky_id.clone(),
                };
            }
        }
        panic!("slot {slot} is not in the live backend map");
    }

    fn live_backend(&self, identity: &BackendIdentity) -> Option<Rc<RefCell<Backend>>> {
        self.map
            .backends
            .get(identity.cluster_id.as_ref())
            .and_then(|list| list.find_backend_by_identity(&identity.backend_id, &identity.address))
            .cloned()
    }

    /// A list that changes starts its round robin afresh.
    fn forget_what_is_owed(&mut self, cluster_id: &str) {
        let cluster = CLUSTERS.iter().position(|its| *its == cluster_id);
        self.owed[cluster.expect("one of the clusters")] = Ledger::default();
    }

    /// Update one live backend in place and prove its allocation and count did
    /// not change. Only the exact `(backend_id, address)` identity is used.
    fn upsert_slot(&mut self, slot: usize, sticky_id: String) -> BackendIdentity {
        let identity = self.live_identity_for_slot(slot);
        let before = Rc::clone(&self.slots[slot]);
        let (connections, status) = {
            let backend = before.borrow();
            (backend.active_connections, backend.status.clone())
        };
        self.forget_what_is_owed(&identity.cluster_id);
        self.map.add_backend(
            &identity.cluster_id,
            Backend::new_at(
                &identity.backend_id,
                identity.address,
                Some(sticky_id.clone()),
                None,
                None,
                self.now(),
            ),
        );
        let updated_identity = BackendIdentity {
            sticky_id: Some(sticky_id.clone()),
            ..identity
        };
        let after = self
            .live_backend(&updated_identity)
            .expect("an upsert keeps the backend live");
        assert!(
            Rc::ptr_eq(&before, &after),
            "seed={:#x}: upsert must keep the live backend allocation",
            current_sim_seed()
        );
        let after = after.borrow();
        assert_eq!(after.active_connections, connections);
        assert_eq!(after.status, status);
        assert_eq!(after.sticky_id.as_deref(), Some(sticky_id.as_str()));
        drop(after);
        self.record.backend_upserts += 1;
        self.trace(format_args!(
            "upsert {} {} -> slot={slot} count={connections}",
            updated_identity.cluster_id, updated_identity.backend_id
        ));
        updated_identity
    }

    /// Remove the live allocation of `identity`, keeping the session-owned
    /// `Rc` so its drain can be observed independently of a replacement.
    fn remove_slot(&mut self, slot: usize, identity: &BackendIdentity) -> Rc<RefCell<Backend>> {
        let handle = self
            .live_backend(identity)
            .expect("the backend being removed is live");
        assert!(Rc::ptr_eq(&handle, &self.slots[slot]));
        let connections = handle.borrow().active_connections;
        assert!(
            connections > 0,
            "seed={:#x}: removal coverage must hold a reservation or connection",
            current_sim_seed()
        );
        self.forget_what_is_owed(&identity.cluster_id);
        assert!(self.map.remove_backend(
            &identity.cluster_id,
            &identity.backend_id,
            &identity.address
        ));
        {
            let removed = handle.borrow();
            assert_eq!(removed.status, BackendStatus::Closing);
            assert_eq!(removed.active_connections, connections);
        }
        self.retired.push(Rc::clone(&handle));
        self.record.backend_removes += 1;
        self.trace(format_args!(
            "remove {} {} -> slot={slot} closing count={connections}",
            identity.cluster_id, identity.backend_id
        ));
        handle
    }

    fn readd_backend(&mut self, identity: &BackendIdentity) -> Rc<RefCell<Backend>> {
        self.forget_what_is_owed(&identity.cluster_id);
        self.map.add_backend(
            &identity.cluster_id,
            Backend::new_at(
                &identity.backend_id,
                identity.address,
                identity.sticky_id.clone(),
                None,
                None,
                self.now(),
            ),
        );
        let replacement = self
            .live_backend(identity)
            .expect("the re-added backend is live");
        assert!(
            self.retired
                .iter()
                .all(|retired| !Rc::ptr_eq(retired, &replacement)),
            "seed={:#x}: re-add must create a new backend allocation",
            current_sim_seed()
        );
        {
            let replacement = replacement.borrow();
            assert_eq!(replacement.status, BackendStatus::Normal);
            assert_eq!(replacement.active_connections, 0);
        }
        self.record.backend_adds += 1;
        self.trace(format_args!(
            "add {} {} -> allocation",
            identity.cluster_id, identity.backend_id
        ));
        replacement
    }

    fn assert_retired_drained(&mut self, handle: &Rc<RefCell<Backend>>, slot: usize) {
        {
            let backend = handle.borrow();
            assert_eq!(backend.status, BackendStatus::Closed);
            assert_eq!(backend.active_connections, 0);
        }
        self.record.retired_drains += 1;
        self.trace(format_args!("retired slot={slot} -> closed count=0"));
    }

    /// Deterministic membership coverage around one real backend identity.
    /// It holds a pending reservation across the first remove/re-add, then a
    /// connected session across the second, while every replacement selection
    /// still travels through `Router::backend_from_request`.
    fn exercise_membership_mutations(&mut self) {
        let pending_slot = self
            .reserve_connection("cluster-a", true, Some("cluster-a-sticky-0".to_owned()))
            .expect("the initial sticky backend is selectable");
        let pending_identity =
            self.upsert_slot(pending_slot, "cluster-a-sticky-0-pending-upsert".to_owned());
        let retired_pending = self.remove_slot(pending_slot, &pending_identity);
        let first_replacement = self.readd_backend(&pending_identity);
        assert!(!Rc::ptr_eq(&retired_pending, &first_replacement));
        let replacement_slot = self
            .reserve_connection(
                &pending_identity.cluster_id,
                true,
                pending_identity.sticky_id.clone(),
            )
            .expect("the replacement backend is selectable");
        assert!(!Rc::ptr_eq(&retired_pending, &self.slots[replacement_slot]));
        assert!(Rc::ptr_eq(
            &first_replacement,
            &self.slots[replacement_slot]
        ));

        self.resolve_pending(pending_slot, DialOutcome::Failed);
        self.assert_retired_drained(&retired_pending, pending_slot);
        self.resolve_pending(
            replacement_slot,
            DialOutcome::Connected(Duration::from_millis(7)),
        );

        let active_identity = self.upsert_slot(
            replacement_slot,
            "cluster-a-sticky-0-active-upsert".to_owned(),
        );
        let retired_active = self.remove_slot(replacement_slot, &active_identity);
        let second_replacement = self.readd_backend(&active_identity);
        assert!(!Rc::ptr_eq(&retired_active, &second_replacement));
        let second_replacement_slot = self
            .reserve_connection(
                &active_identity.cluster_id,
                true,
                active_identity.sticky_id.clone(),
            )
            .expect("the second replacement backend is selectable");
        assert!(!Rc::ptr_eq(
            &retired_active,
            &self.slots[second_replacement_slot]
        ));
        assert!(Rc::ptr_eq(
            &second_replacement,
            &self.slots[second_replacement_slot]
        ));
        self.resolve_pending(second_replacement_slot, DialOutcome::Failed);
        self.close_slot(replacement_slot);
        self.assert_retired_drained(&retired_active, replacement_slot);
    }

    fn live_active_slots(&self) -> Vec<usize> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(slot, handle)| {
                let is_live = self
                    .map
                    .backends
                    .values()
                    .any(|list| list.backends().iter().any(|live| Rc::ptr_eq(live, handle)));
                (is_live && handle.borrow().active_connections > 0).then_some(slot)
            })
            .collect()
    }

    fn resolve_random_pending(&mut self, ctx: &SimContext) {
        if self.pending.is_empty() {
            if self.reserve_random_request(ctx).is_some() {
                self.record.random_reservations += 1;
            }
            return;
        }
        let slot = self.pending[ctx.random().random_range(0..self.pending.len())];
        let outcome = if ctx.random().random_bool(0.25) {
            DialOutcome::Failed
        } else {
            DialOutcome::Connected(Duration::from_millis(ctx.random().random_range(1..200)))
        };
        self.resolve_pending(slot, outcome);
        self.record.random_resolutions += 1;
    }

    fn upsert_random_live_backend(&mut self, ctx: &SimContext, step: usize) {
        let candidates = self.live_active_slots();
        if candidates.is_empty() {
            if self.reserve_random_request(ctx).is_some() {
                self.record.random_reservations += 1;
            }
            return;
        }
        let slot = candidates[ctx.random().random_range(0..candidates.len())];
        self.upsert_slot(slot, format!("random-upsert-{}-{step}", current_sim_seed()));
        self.record.random_backend_upserts += 1;
    }

    fn remove_random_live_backend(&mut self, ctx: &SimContext) {
        let candidates = self.live_active_slots();
        if candidates.is_empty() {
            if self.reserve_random_request(ctx).is_some() {
                self.record.random_reservations += 1;
            }
            return;
        }
        let slot = candidates[ctx.random().random_range(0..candidates.len())];
        let identity = self.live_identity_for_slot(slot);
        self.remove_slot(slot, &identity);
        // Nothing more is asked of its connections at rest.
        while let Some(index) = self.idle.iter().position(|idle| *idle == slot) {
            self.close_idle(index);
        }
        self.removed_identities.push(identity);
        self.record.random_backend_removes += 1;
    }

    fn add_random_backend(&mut self, ctx: &SimContext) {
        let readd = !self.removed_identities.is_empty() && ctx.random().random_bool(0.75);
        let identity = if readd {
            let index = ctx.random().random_range(0..self.removed_identities.len());
            self.removed_identities.swap_remove(index)
        } else {
            let ordinal = self.next_dynamic_backend;
            self.next_dynamic_backend = self
                .next_dynamic_backend
                .checked_add(1)
                .expect("the bounded simulation cannot exhaust backend ordinals");
            let cluster_id: Arc<str> =
                Arc::from(CLUSTERS[ctx.random().random_range(0..CLUSTERS.len())]);
            BackendIdentity {
                cluster_id,
                backend_id: format!("dynamic-{ordinal}"),
                address: SocketAddr::from(([10, 1, (ordinal >> 8) as u8, ordinal as u8], 30_000)),
                sticky_id: Some(format!("dynamic-sticky-{ordinal}")),
            }
        };
        self.readd_backend(&identity);
        self.record.random_backend_adds += 1;
        self.record.random_backend_readds += readd as usize;
    }

    fn seeded_step(&mut self, ctx: &SimContext, step: usize) {
        // The requests go on, whatever else this step does.
        match ctx.random().random_range(0..8u8) {
            0..2 => self.send_request(ctx),
            2..5 => self.move_exchange(ctx),
            5 => self.join_or_leave_dial(ctx, true),
            6 => self.join_or_leave_dial(ctx, false),
            _ => {}
        }
        match ctx.random().random_range(0..19u8) {
            0..6 => {
                if self.reserve_random_request(ctx).is_some() {
                    self.record.random_reservations += 1;
                }
            }
            6..8 => self.resolve_random_pending(ctx),
            8..10 => self.close_one(ctx),
            10 => self.upsert_random_live_backend(ctx, step),
            11 => self.remove_random_live_backend(ctx),
            12 => self.add_random_backend(ctx),
            13 => self.select_and_dial(ctx),
            14..16 => self.rest_one(ctx),
            16 => {
                let cluster = ctx.random().random_range(0..CLUSTERS.len());
                self.set_random_cap(ctx, cluster);
            }
            _ => {
                // Advance the harness's clock: sometimes within a backoff
                // window, sometimes past the longest one.
                let millis = if ctx.random().random_bool(0.2) {
                    ctx.random().random_range(1_000..70_000)
                } else {
                    ctx.random().random_range(1..500)
                };
                self.offset += Duration::from_millis(millis);
                self.trace(format_args!("advance {millis}ms"));
            }
        }
    }

    fn close_slot(&mut self, slot: usize) {
        let open_index = self
            .open
            .iter()
            .position(|open| *open == slot)
            .expect("the connection being closed is open");
        self.open.swap_remove(open_index);
        self.slots[slot].borrow_mut().dec_connections();
        *self
            .shadow
            .get_mut(&slot)
            .expect("an open connection was reserved") -= 1;
        self.record.closes += 1;
        self.trace(format_args!("close slot={slot}"));
    }

    /// Close one of the open connections, releasing its count.
    fn close_one(&mut self, ctx: &SimContext) {
        if self.open.is_empty() {
            return;
        }
        let slot = self.open[ctx.random().random_range(0..self.open.len())];
        self.close_slot(slot);
    }

    /// A backend is silent, and slower for it than by what is known of it, only when it was
    /// asked for something twice since it last gave a sign: one request that waits, alone, tells
    /// nothing, and neither do those that another one overtook, nor those that are not whole.
    fn check_silence(&mut self) {
        let now = self.now();
        for (slot, handle) in self.slots.iter().enumerate() {
            let latency = &handle.borrow().request_latency;
            let is_silent = latency.expected(SHORTEST, now) > latency.settled(SHORTEST, now);
            let asked = self.asked.get(&slot).copied().unwrap_or(0);
            assert!(
                !is_silent || asked > 1,
                "seed={:#x}: slot {slot} was asked {asked} times, and its silence counts",
                current_sim_seed()
            );
            self.record.silences += usize::from(is_silent);
        }
    }

    /// Every backend holds exactly the connections the shadow says it does.
    fn check(&self, step: usize) {
        for (slot, handle) in self.slots.iter().enumerate() {
            let expected = self.shadow.get(&slot).copied().unwrap_or(0);
            let actual = handle.borrow().active_connections;
            assert_eq!(
                actual,
                expected,
                "seed={:#x} step={step}: slot {slot} ({}) holds {actual} connections, the \
                 reservations, releases and closes this harness made add up to {expected}",
                current_sim_seed(),
                handle.borrow().backend_id
            );
            let idle = self.idle.iter().filter(|idle| **idle == slot).count();
            assert_eq!(
                handle.borrow().connections_in_use(),
                expected - idle,
                "seed={:#x} step={step}: slot {slot} has {idle} connections at rest among {expected}",
                current_sim_seed()
            );
            let its = || self.exchanges.iter().filter(|its| its.slot == slot);
            let backend = handle.borrow();
            assert_eq!(
                (backend.active_requests, backend.request_latency.due()),
                (its().count(), its().filter(|its| its.is_due).count()),
                "seed={:#x} step={step}: the requests of slot {slot}, and those that wait",
                current_sim_seed()
            );
            assert_eq!(
                backend.requests_given(),
                self.given(handle),
                "seed={:#x} step={step}: the requests of slot {slot}, with those that wait for a \
                 dial",
                current_sim_seed()
            );
        }
    }
}

/// `fmt::Write` over the trace buffer.
struct TraceLine<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for TraceLine<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

#[async_trait]
impl Workload for BackendSelectionWorkload {
    fn name(&self) -> &'static str {
        "backend_selection_simulation"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let mut harness = Harness::new(ctx);
        harness.exercise_membership_mutations();
        assert_eq!(harness.record.backend_adds, 2);
        assert_eq!(harness.record.backend_removes, 2);
        assert_eq!(harness.record.backend_upserts, 2);
        assert_eq!(harness.record.retired_drains, 2);
        harness.check(0);
        for step in 0..self.steps {
            harness.seeded_step(ctx, step);
            harness.check(step);
            harness.check_silence();
        }

        // Drain every unresolved reservation, then every open connection, so
        // every live and retired incarnation returns to zero.
        while let Some(slot) = harness.pending.last().copied() {
            harness.resolve_pending(slot, DialOutcome::Failed);
        }
        while !harness.idle.is_empty() {
            harness.close_idle(0);
        }
        while !harness.exchanges.is_empty() {
            harness.end_or_answer(0, 9);
        }
        while let Some(slot) = harness.open.pop() {
            harness.slots[slot].borrow_mut().dec_connections();
            *harness.shadow.get_mut(&slot).expect("reserved") -= 1;
            harness.record.closes += 1;
        }
        harness.check(self.steps);
        assert!(
            harness.draws.are_likely(),
            "seed={:#x}: POWER_OF_TWO did not choose by the shares: {:?}",
            current_sim_seed(),
            harness.draws
        );
        let mut total = self.draws.lock().expect("the draws are not poisoned");
        total.surplus += harness.draws.surplus;
        total.variance += harness.draws.variance;
        drop(total);

        // Absolute check on the clock itself (a leaked wall-clock read would
        // make two runs agree vacuously): a backend's first failure opens a
        // one-second backoff window, which must close exactly one second
        // later on the HARNESS's clock, although almost no real time passes.
        if let Some(probe) = harness.slots.first().map(Rc::clone) {
            let at = harness.now();
            {
                let mut backend = probe.borrow_mut();
                backend.retry_policy.succeed(at);
                backend.retry_policy.fail(at, harness.map.rng());
            }
            assert_eq!(
                probe.borrow().retry_policy.can_try(harness.now()),
                Some(RetryAction::WAIT),
                "seed={:#x}: a fresh failure must open a backoff window",
                current_sim_seed()
            );
            harness.offset += Duration::from_secs(1);
            assert_eq!(
                probe.borrow().retry_policy.can_try(harness.now()),
                Some(RetryAction::OKAY),
                "seed={:#x}: the window must close one second later on the harness's clock",
                current_sim_seed()
            );
        }

        for (slot, handle) in harness.slots.iter().enumerate() {
            assert_eq!(
                handle.borrow().active_connections,
                0,
                "seed={:#x}: slot {slot} still holds connections after every one closed",
                current_sim_seed()
            );
        }
        for retired in &harness.retired {
            let retired = retired.borrow();
            assert_eq!(retired.status, BackendStatus::Closed);
            assert_eq!(retired.active_connections, 0);
        }
        assert_eq!(
            harness.retired.len(),
            2 + harness.record.random_backend_removes,
            "every seeded removal must preserve its retired allocation for the drain oracle"
        );

        if self.verbose {
            eprintln!("{}", String::from_utf8_lossy(&harness.record.trace));
        }
        if let Some(sink) = &self.sink {
            sink.lock()
                .expect("the record sink is not poisoned")
                .push(harness.record.clone());
        }
        Ok(())
    }
}

/// The workload runs no logical time through moonpool (see the module docs),
/// so a small budget is ample.
const RUN_BUDGET: Duration = Duration::from_secs(3_600);

/// Seed sweep: every invariant checked after every step of every seed.
///
/// TO SEE THIS RED: in `LatencyShares::of` (`crates/proto/src/load_balancing.rs`), leave out the
/// weight, or divide by the load and not by its square.
#[test]
fn backend_selection_simulation_seed_sweep() {
    let draws = Arc::new(Mutex::new(Draws::default()));
    let report = CAMPAIGN.sweep(
        |_| RUN_BUDGET,
        |run| BackendSelectionWorkload {
            steps: run.steps,
            verbose: run.verbose,
            sink: None,
            draws: Arc::clone(&draws),
        },
    );
    let draws = *draws.lock().expect("the draws are not poisoned");
    println!("the choices of POWER_OF_TWO by latency: {draws:?}");
    assert!(
        draws.are_likely(),
        "over all the seeds, POWER_OF_TWO did not choose by the shares: {draws:?}"
    );
    if let Some(report) = report {
        let seeds = CAMPAIGN.seeds();
        assert_eq!(
            report.successful_runs, seeds,
            "every one of the {seeds} seeds must run to completion"
        );
    }
}

/// Determinism guard: one seed, run twice, must produce byte-identical
/// traces. Paired with absolute checks, so two empty or degenerate traces
/// cannot pass: the run must have selected, failed dials, closed connections
/// and answered sticky cookies, and every count returned to zero (asserted
/// inside the workload).
#[test]
fn backend_selection_simulation_is_deterministic() {
    fn run(seed: u64) -> RunRecord {
        let sink: RecordSink = Arc::new(Mutex::new(Vec::new()));
        run_seeds(
            vec![seed],
            RUN_BUDGET,
            BackendSelectionWorkload {
                steps: 600,
                verbose: false,
                sink: Some(sink.clone()),
                draws: Default::default(),
            },
        );
        let records = sink.lock().expect("the record sink is not poisoned");
        records
            .first()
            .cloned()
            .expect("the workload recorded its run")
    }

    // Several seeds, each run twice: between them they draw every kind of
    // policy, including the ones that consume the map's own generator.
    let mut seeded_policies = 0;
    let mut followed_backend_ids = 0;
    let (mut reuses, mut reuses_at_cap, mut streams, mut refusals) = (0, 0, 0, 0);
    let mut latency_choices = 0;
    let mut runs = Vec::new();
    for seed in 0x1684..0x1684 + 8 {
        let first = run(seed);
        let second = run(seed);
        assert_eq!(
            first.trace,
            second.trace,
            "seed={seed:#x}: one seed must yield one byte-identical trace:\n--- first ---\n{}\n--- \
             second ---\n{}",
            String::from_utf8_lossy(&first.trace),
            String::from_utf8_lossy(&second.trace)
        );
        assert_eq!(first, second, "seed={seed:#x}: and identical counts");
        assert!(
            first.selections >= 100,
            "seed={seed:#x}: the trace must record real selections, got {}",
            first.selections
        );
        assert!(
            first.failed_dials > 0,
            "seed={seed:#x}: some dials must fail and release"
        );
        assert!(
            first.closes > 0,
            "seed={seed:#x}: some connections must close"
        );
        assert!(
            first.sticky_answers > 0,
            "seed={seed:#x}: some selections must answer a sticky cookie"
        );
        assert_eq!(first.backend_adds, 2 + first.random_backend_adds);
        assert_eq!(first.backend_removes, 2 + first.random_backend_removes);
        assert_eq!(first.backend_upserts, 2 + first.random_backend_upserts);
        assert_eq!(
            first.retired_drains, 2,
            "seed={seed:#x}: both retired backend incarnations must drain to zero"
        );
        assert!(
            first.random_reservations > 0,
            "seed={seed:#x}: the seeded workload must leave dials pending"
        );
        assert!(
            first.random_resolutions > 0,
            "seed={seed:#x}: the seeded workload must resolve pending dials"
        );
        assert!(
            first.random_backend_adds > 0,
            "seed={seed:#x}: the seeded workload must add backend incarnations"
        );
        assert!(
            first.random_backend_readds > 0,
            "seed={seed:#x}: the seeded workload must re-add a removed identity"
        );
        assert!(
            first.random_backend_removes > 0,
            "seed={seed:#x}: the seeded workload must remove live backend incarnations"
        );
        assert!(
            first.random_backend_upserts > 0,
            "seed={seed:#x}: the seeded workload must upsert live backend incarnations"
        );
        seeded_policies += first.seeded_policies;
        followed_backend_ids += first.followed_backend_ids;
        reuses += first.reuses;
        reuses_at_cap += first.reuses_at_cap;
        streams += first.streams;
        refusals += first.refusals;
        latency_choices += first.latency_choices;
        assert!(
            first.answers > 0 && first.failures > 0 && first.withdrawals > 0,
            "seed={seed:#x}: requests must end in each way"
        );
        assert!(
            first.uploads > 0 && first.silences > 0,
            "seed={seed:#x}: uploads must end, and backends be silent"
        );
        assert!(
            first.releases > 0 && first.unsent > 0,
            "seed={seed:#x}: dials must open, and fail, with requests that wait for them"
        );
        runs.push(first.trace);
    }
    assert!(
        seeded_policies > 0,
        "no seed drew a Random or PowerOfTwo cluster, so the map's generator went untested"
    );
    assert!(
        followed_backend_ids > 0,
        "no cookie led to a backend without a sticky id"
    );
    assert!(
        reuses > reuses_at_cap && reuses_at_cap > 0 && streams > 0 && refusals > 0,
        "{reuses} requests went on a connection at rest, {reuses_at_cap} of them to a backend at \
         its cap, {streams} on a stream, and {refusals} were refused"
    );
    assert!(
        latency_choices > 0,
        "no seed chose between backends by latency"
    );
    runs.dedup();
    assert_eq!(
        runs.len(),
        8,
        "the trace must come from the seed: different seeds must differ"
    );
}
