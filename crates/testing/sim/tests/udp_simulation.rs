// Gated on `--cfg tokio_unstable`: moonpool-sim seeds tokio's runtime RNG via the
// unstable `RngSeed` API. Without the flag this whole test crate compiles to an
// empty (0-test) binary and pulls no moonpool/tokio deps (see Cargo.toml), so a
// plain `cargo test --workspace` stays free of tokio_unstable. Run the real sweep
// with `RUSTFLAGS="--cfg tokio_unstable" cargo test -p sozu-sim`.
#![cfg(tokio_unstable)]
//! Deterministic simulation of the sans-io UDP core (`sozu_lib::protocol::udp`)
//! driven by the [moonpool-sim] engine.
//!
//! This is the sole UDP deterministic-sim, driven by moonpool-sim; it replaced
//! an earlier handmade synchronous harness. moonpool supplies the seeded runtime,
//! the virtual clock ([`SimContext::time`]), the seeded RNG ([`SimContext::random`])
//! and the `buggify` fault-injection vocabulary; this file supplies the
//! adversarial workload, the shadow model, and the cross-step invariants that
//! drive [`UdpManager`] hard across many seeds.
//!
//! `crates/lib/` stays async-free — this crate is the only async home for the UDP
//! simulation (moonpool/tokio are dev-dependencies, gated on `tokio_unstable`).
//!
//! # Why a `std::time::Instant` base
//!
//! moonpool's clock yields a [`Duration`] since simulation start; the UDP core
//! takes a `std::time::Instant`. A base `Instant` is captured once per seed and
//! the simulated `Duration` is added to it. The core only ever compares
//! `Instant`s relatively, so the absolute base is irrelevant and observable
//! outputs stay a pure function of the seed.
//!
//! # Swarm configurations (Groce et al., "Swarm Testing", ISSTA 2012)
//!
//! Each seed draws a [`SwarmConfig`] from the seeded RNG BEFORE the first
//! operation: a random subset of the OPTIONAL/SUPPRESSOR grammar features
//! (50% inclusion each), with the MANDATORY `ClientDatagram` always retained
//! and the remaining weights renormalized. Omitting a SUPPRESSOR (`Drain`,
//! `CloseAll`, `AbortFlow`, `SetMaxFlows` — each repairs or prevents the very
//! full-table state a capacity bug needs) lets a seed drive the manager into
//! states the all-features grammar repairs too eagerly; omitting other
//! features concentrates the step budget on the survivors. Seeds divisible
//! by four keep the inclusive all-features configuration (the paper is
//! explicit that swarm subsets complement, never replace, it: a bug needing
//! `k` features together appears in a coin-toss subset with probability
//! `1/2^k`); campaign seeds are fixed to `0..n`, which reserves exactly one
//! inclusive run in each four-seed cohort. Degenerate all-off and all-on subset
//! draws are repaired to
//! non-empty proper subsets. Each buggify arm is
//! gated by its sibling grammar feature and skipped (never redrawn) when that
//! feature is disabled. The drawn configuration is a pure function of the
//! seed and is printed as one canonical `swarm-config` line before the
//! workload runs, so any failing seed's configuration is always in the
//! captured output. `SOZU_SIM_SWARM=0` disables the draw entirely (zero extra
//! RNG consumption — byte-identical to the historical all-features grammar)
//! for direct swarm-vs-inclusive campaign comparison.
//!
//! # Replay / sweep ergonomics
//!
//! - `SOZU_UDP_SIM_SEED=<u64|0xhex>` — replay that ONE seed verbosely.
//! - `SOZU_UDP_SIM_SEEDS=<n>` — sweep `n` iterations (default 256).
//! - `SOZU_SIM_SEED_BASE=<u64|0xhex>` — start the sweep at that seed, rounded
//!   down to a multiple of four (default `0`); shared by every harness here.
//! - `SOZU_UDP_SIM_STEPS=<n>` — steps per seed (default 3000).
//! - `SOZU_SIM_SWARM=0|1` — draw per-seed swarm configurations (default `1`;
//!   `0` pins every seed to the historical all-features configuration).
//!
//! On a hard invariant violation the panic carries the failing seed (via
//! `current_sim_seed`) + step; moonpool also records it in the report's
//! `seeds_failing`. (Seed values are moonpool's, not portable from the former
//! handmade harness — the RNG engine differs.)
//!
//! [moonpool-sim]: https://crates.io/crates/moonpool-sim

use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use moonpool_sim::{
    RandomProvider, SimContext, SimulationBuilder, SimulationReport, SimulationResult,
    TimeProvider, Workload, buggify_with_prob, current_sim_seed,
};
use sozu_lib::protocol::udp::{
    BackendSource, CloseReason, ClusterConfig, ConfigEvent, FlowId, ManagerInput, MetricEvent,
    Output, UdpManager,
};
use sozu_sim::{SEED_BASE_ENV, align_seed_base, campaign_seeds};

// --------------------------------------------------------------------------
// Source pool: a small, bounded set of client tuples so flow keys collide and
// get reused realistically (8 IPs × 4 ports = 32 distinct 4-tuples).
// --------------------------------------------------------------------------

const POOL_IPS: u8 = 8;
const POOL_PORTS: u16 = 4;
const POOL_PORT_BASE: u16 = 9000;

/// The listener address every client datagram is sent to: the PPv2
/// destination, distinct from every pooled source and backend.
const LISTENER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 53);

/// Pick one of the 32 pooled client source addresses.
fn pooled_source(ctx: &SimContext) -> SocketAddr {
    let ip = ctx.random().random_range(0..POOL_IPS);
    let port = POOL_PORT_BASE + ctx.random().random_range(0..POOL_PORTS);
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, ip)), port)
}

/// One backend of the pool, by index.
fn pooled_backend(n: u8) -> (String, SocketAddr) {
    (
        format!("b{n}"),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 5300 + n as u16),
    )
}

/// The backend set the manager selects from.
///
/// Selection is the core's now, so the harness supplies the set rather than
/// answering a request for one. [`Action::ChangeBackendSet`] mutates it
/// mid-run, which is the interleaving the retired `Output::SelectBackend` used to inject
/// — a backend arriving late, or differing from what a flow expected —
/// expressed in the inverted architecture.
///
/// `select` is a pure function of the affinity `key` and the current set, so
/// a replayed seed picks the same backends: the determinism the inversion
/// exists to buy.
struct SimBackends {
    backends: Vec<(String, SocketAddr)>,
}

impl SimBackends {
    fn full() -> Self {
        Self {
            backends: (0..4u8).map(pooled_backend).collect(),
        }
    }
}

impl BackendSource for SimBackends {
    fn select(
        &mut self,
        _cluster: &str,
        key: Option<u64>,
        _now: Instant,
    ) -> Option<(String, SocketAddr)> {
        if self.backends.is_empty() {
            return None;
        }
        let i = key.unwrap_or(0) as usize % self.backends.len();
        Some(self.backends[i].clone())
    }
}

// --------------------------------------------------------------------------
// Shadow model. Tracks just enough to assert active-flow accounting, the cap
// high-water bound and what a full table does to a new flow, without
// duplicating the core's internals.
// --------------------------------------------------------------------------

/// What the model knows of one live flow, learned from the core's outputs
/// alone: who its client is (the source of the datagram that preceded its
/// `OpenUpstream`), whether a reply was returned to that client
/// (`SendToClient`), and whether the client then sent again (`SendToBackend`
/// after it). The last is the core's "conversation", derived a second way.
struct ShadowFlow {
    client: SocketAddr,
    replied: bool,
    conversation: bool,
}

struct Model {
    created_seen: u64,
    evicted_seen: u64,
    established: Vec<FlowId>,
    cap_high_water: usize,
    shed_seen: u64,
    peak_flows: usize,
    /// The live flows as the outputs describe them. A `BTreeMap` so nothing
    /// the model does depends on a hash order.
    shadow: BTreeMap<FlowId, ShadowFlow>,
    /// New flows admitted in the slot of a flow displaced from a full table.
    displaced_seen: u64,
    /// New flows shed at the cap (the per-source sheds are not in here).
    shed_at_cap_seen: u64,
    /// Of those, the ones shed from a non-empty table holding exactly the
    /// cap, where the only reason left is that every flow was a conversation.
    shed_all_conversations_seen: u64,
    /// Set from a `FlowDisplaced` to the `CloseFlow` of the flow it names.
    displacing: bool,
    /// Set from that `CloseFlow` to the `FlowCreated` of the newcomer.
    admission_owed: bool,
}

impl Model {
    fn new(initial_cap: usize) -> Self {
        Model {
            created_seen: 0,
            evicted_seen: 0,
            established: Vec::new(),
            cap_high_water: initial_cap,
            shed_seen: 0,
            peak_flows: 0,
            shadow: BTreeMap::new(),
            displaced_seen: 0,
            shed_at_cap_seen: 0,
            shed_all_conversations_seen: 0,
            displacing: false,
            admission_owed: false,
        }
    }

    /// The live flow of `client`, if the outputs have described one.
    fn flow_of(&mut self, client: SocketAddr) -> Option<&mut ShadowFlow> {
        self.shadow.values_mut().find(|flow| flow.client == client)
    }

    /// Fully drain the manager's output queue, folding each `Output` into the
    /// shadow model.
    ///
    /// Records every flow whose upstream the manager asked to open. That used
    /// to be a two-step — the core asked which backend, the harness answered
    /// — and is one step now: a flow reaching `OpenUpstream` is already
    /// established, so there is nothing to reply to and nothing to park.
    ///
    /// `client` is the source of the client datagram this drain follows, and
    /// `None` after any other input. The outputs carry no flow id for a
    /// forwarded datagram, so that source is how the model knows which flow a
    /// `SendToBackend` belongs to, and whose flow an `OpenUpstream` opens.
    ///
    /// The full-table rules are asserted here, output by output, because they
    /// are about order: a displaced flow is closed before the newcomer is
    /// admitted, and nothing else happens in between.
    fn drain(&mut self, mgr: &mut UdpManager, client: Option<SocketAddr>, ctx_label: &str) {
        let seed = current_sim_seed();
        while let Some(out) = mgr.poll_output() {
            match out {
                Output::Metric(MetricEvent::FlowCreated) => {
                    self.created_seen += 1;
                    self.admission_owed = false;
                }
                Output::Metric(MetricEvent::FlowEvicted) => self.evicted_seen += 1,
                Output::Metric(MetricEvent::FlowShedSourceLimit) => self.shed_seen += 1,
                Output::Metric(MetricEvent::FlowShed) => {
                    self.shed_seen += 1;
                    self.shed_at_cap_seen += 1;
                    assert!(
                        client.is_some(),
                        "seed={seed:#x} [{ctx_label}]: a flow was shed with no client datagram in",
                    );
                    assert!(
                        self.shadow.len() >= mgr.max_flows(),
                        "seed={seed:#x} [{ctx_label}]: a new flow was shed under the cap \
                         ({} flows, max_flows {})",
                        self.shadow.len(),
                        mgr.max_flows(),
                    );
                    // (e) at exactly the cap, a new flow is shed only when
                    // every flow is a conversation. Over the cap (a shrunk
                    // `SetMaxFlows`) one freed slot would not make room.
                    if self.shadow.len() == mgr.max_flows() {
                        // A cap of zero sheds from an empty table: nothing
                        // to learn from that one.
                        if !self.shadow.is_empty() {
                            self.shed_all_conversations_seen += 1;
                        }
                        let spare = self.shadow.iter().find(|(_, flow)| !flow.conversation);
                        assert!(
                            spare.is_none(),
                            "seed={seed:#x} [{ctx_label}]: a new flow was shed from a full table \
                             while FlowId {:?} was not a conversation",
                            spare.map(|(id, _)| id),
                        );
                    }
                }
                Output::Metric(MetricEvent::FlowDisplaced) => {
                    self.displaced_seen += 1;
                    assert!(
                        client.is_some(),
                        "seed={seed:#x} [{ctx_label}]: a flow was displaced with no client \
                         datagram in",
                    );
                    assert!(
                        !self.displacing && !self.admission_owed,
                        "seed={seed:#x} [{ctx_label}]: a second displacement before the first \
                         was closed and its newcomer admitted",
                    );
                    // (f) a flow is displaced from a table at exactly its cap.
                    assert_eq!(
                        self.shadow.len(),
                        mgr.max_flows(),
                        "seed={seed:#x} [{ctx_label}]: a flow was displaced from a table that \
                         did not hold exactly the cap",
                    );
                    self.displacing = true;
                }
                Output::CloseFlow(flow) => {
                    let closed = self.shadow.remove(&flow);
                    assert!(
                        closed.is_some(),
                        "seed={seed:#x} [{ctx_label}]: CloseFlow for FlowId {flow}, which the \
                         model never saw opened",
                    );
                    if self.displacing {
                        // (g) a conversation is never displaced.
                        assert!(
                            closed.is_some_and(|closed| !closed.conversation),
                            "seed={seed:#x} [{ctx_label}]: FlowId {flow} was a conversation and \
                             was displaced",
                        );
                        self.displacing = false;
                        self.admission_owed = true;
                    }
                }
                Output::OpenUpstream { flow, .. } => {
                    self.established.push(flow);
                    if self.established.len() > 256 {
                        self.established.remove(0);
                    }
                    let Some(client) = client else {
                        panic!(
                            "seed={seed:#x} [{ctx_label}]: FlowId {flow} was opened with no \
                             client datagram in"
                        )
                    };
                    assert!(
                        self.flow_of(client).is_none(),
                        "seed={seed:#x} [{ctx_label}]: a second flow was opened for {client}",
                    );
                    let previous = self.shadow.insert(
                        flow,
                        ShadowFlow {
                            client,
                            replied: false,
                            conversation: false,
                        },
                    );
                    assert!(
                        previous.is_none(),
                        "seed={seed:#x} [{ctx_label}]: FlowId {flow} was opened while the flow \
                         that held it was not closed",
                    );
                }
                Output::SendToClient(transmit) => {
                    let Some(flow) = self.flow_of(transmit.dst) else {
                        panic!(
                            "seed={seed:#x} [{ctx_label}]: a reply was returned to {}, which \
                             has no flow",
                            transmit.dst
                        )
                    };
                    flow.replied = true;
                }
                Output::SendToBackend(_) => {
                    let flow = client.and_then(|client| self.flow_of(client));
                    let Some(flow) = flow else {
                        panic!(
                            "seed={seed:#x} [{ctx_label}]: a datagram was forwarded for \
                             {client:?}, which has no flow"
                        )
                    };
                    if flow.replied {
                        flow.conversation = true;
                    }
                }
                _ => {}
            }
        }
        // (h) a displacement is whole within one input: the flow it named was
        // closed and the newcomer admitted before the queue ran dry.
        assert!(
            !self.displacing && !self.admission_owed,
            "seed={seed:#x} [{ctx_label}]: a displacement was left half done \
             (victim closed: {}, newcomer admitted: {})",
            !self.displacing,
            !self.admission_owed,
        );
    }

    /// Harness-level invariants, checked after every fully-drained step. The
    /// core's own `debug_assert` invariants fire for free during each
    /// `handle_*` call; these add the cross-step model checks.
    fn check(&mut self, mgr: &mut UdpManager, step: usize, ctx_label: &str) {
        let seed = current_sim_seed();
        self.peak_flows = self.peak_flows.max(mgr.flow_count());

        // (a) cap high-water bound.
        assert!(
            mgr.flow_count() <= self.cap_high_water,
            "seed={seed:#x} step={step} [{ctx_label}]: flow_count {} exceeds cap high-water {}",
            mgr.flow_count(),
            self.cap_high_water,
        );

        // (b) the queue is fully drained before this check runs.
        assert!(
            mgr.poll_output().is_none(),
            "seed={seed:#x} step={step} [{ctx_label}]: output queue not drained to None",
        );

        // (c) active-flow accounting balances with no underflow / leak.
        assert!(
            self.created_seen >= self.evicted_seen,
            "seed={seed:#x} step={step} [{ctx_label}]: evicted {} > created {} (gauge underflow)",
            self.evicted_seen,
            self.created_seen,
        );
        let active = self.created_seen - self.evicted_seen;
        assert_eq!(
            active as usize,
            mgr.flow_count(),
            "seed={seed:#x} step={step} [{ctx_label}]: model balance created-evicted={active} \
             != flow_count {}",
            mgr.flow_count(),
        );

        // (d) timer coherence at the harness level.
        assert_eq!(
            mgr.poll_timeout().is_some(),
            mgr.flow_count() > 0,
            "seed={seed:#x} step={step} [{ctx_label}]: timer-coherence armed={:?} but flow_count={}",
            mgr.poll_timeout(),
            mgr.flow_count(),
        );

        // (i) the flows the outputs described are the flows the core holds,
        // and the core's conversation latch agrees with the one the model
        // derived from the outputs: a reply returned, then the client again.
        assert_eq!(
            self.shadow.len(),
            mgr.flow_count(),
            "seed={seed:#x} step={step} [{ctx_label}]: the outputs describe {} live flows, \
             the core holds {}",
            self.shadow.len(),
            mgr.flow_count(),
        );
        for (id, shadow) in &self.shadow {
            let Some(flow) = mgr.flow(*id) else {
                panic!(
                    "seed={seed:#x} step={step} [{ctx_label}]: FlowId {id} is live in the \
                     model and absent from the core"
                )
            };
            assert_eq!(
                flow.client, shadow.client,
                "seed={seed:#x} step={step} [{ctx_label}]: FlowId {id} belongs to another client",
            );
            assert_eq!(
                flow.is_conversation(),
                shadow.conversation,
                "seed={seed:#x} step={step} [{ctx_label}]: FlowId {id} conversation latch \
                 disagrees with the outputs (replied: {})",
                shadow.replied,
            );
        }
    }
}

// --------------------------------------------------------------------------
// Workload grammar.
// --------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    ClientDatagram,
    BackendDatagram,
    ChangeBackendSet,
    ReconfigCluster,
    SetMaxFlows,
    SetMaxRx,
    Drain,
    AdvanceClock,
    AbortFlow,
    CloseAll,
}

/// The weighted action grammar (weights sum to 100), in the EXACT dispatch
/// order of the pre-swarm `0..100` `match`: a cumulative walk over this table
/// with every feature enabled maps each roll to one action, deterministically.
///
/// **What still holds:** the weights sum to 100, the dispatch order is this
/// table's order, and a replayed seed produces a byte-identical trace to
/// itself — the property [`udp_simulation_is_deterministic`] asserts.
///
/// **What no longer holds:** identity with runs of the same seed from before
/// selection moved into the core. That claim used to be written here and is
/// now false. Index 1 was `BackendResolved`, replaced by
/// [`Action::ChangeBackendSet`] at the same weight so the distribution over
/// *kinds* of interleaving does not shrink — but the actions differ, and more
/// decisively, the retired `Output::SelectBackend` took a `random_bool(0.6)`
/// draw per select out of the RNG stream. Preserving seed identity was
/// therefore never achievable by re-weighting the table alone. A differing
/// result for a given seed across that boundary is expected and is not a
/// regression.
///
/// Swarm classification (see `doc/testing.md`): index 0 (`ClientDatagram`) is
/// MANDATORY — it is the sole flow creator, and without it every shadow-model
/// invariant is vacuously green. `Drain`, `CloseAll`, `AbortFlow`, and
/// `SetMaxFlows` are SUPPRESSORS — each evicts flows, resets the manager, or
/// sheds future admissions, repairing or preventing the very full-table state
/// a capacity bug needs. The rest are OPTIONAL grammar features.
const ACTION_TABLE: [(Action, u32); 10] = [
    (Action::ClientDatagram, 34),
    (Action::ChangeBackendSet, 16),
    (Action::BackendDatagram, 14),
    (Action::AdvanceClock, 14),
    (Action::ReconfigCluster, 6),
    (Action::SetMaxFlows, 5),
    (Action::AbortFlow, 4),
    (Action::SetMaxRx, 3),
    (Action::Drain, 2),
    (Action::CloseAll, 2),
];

/// Per-seed swarm configuration: which grammar features this seed may draw.
/// `enabled[i]` mirrors `ACTION_TABLE[i]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SwarmConfig {
    enabled: [bool; 10],
}

/// `SOZU_SIM_SWARM=0` disables per-seed swarm draws (every seed then runs the
/// historical all-features configuration with zero extra RNG consumption);
/// unset or any other value leaves swarm on.
fn swarm_enabled() -> bool {
    !matches!(std::env::var("SOZU_SIM_SWARM"), Ok(v) if v.trim() == "0")
}

fn inclusive_seed(seed: u64) -> bool {
    seed.is_multiple_of(4)
}

impl SwarmConfig {
    /// The inclusive all-features configuration (`C_D` in the paper).
    fn full() -> Self {
        SwarmConfig {
            enabled: [true; 10],
        }
    }

    /// Draw this seed's configuration from the seeded RNG. Seeds divisible by
    /// four keep the inclusive configuration; the rest coin-toss each
    /// OPTIONAL/SUPPRESSOR feature at 50%, always retain the MANDATORY
    /// `ClientDatagram`, and repair all-off/all-on draws to proper subsets.
    fn draw(ctx: &SimContext, seed: u64) -> Self {
        if inclusive_seed(seed) {
            return SwarmConfig::full();
        }
        let mut enabled = [false; 10];
        enabled[0] = true; // ClientDatagram is MANDATORY.
        for slot in enabled.iter_mut().skip(1) {
            *slot = ctx.random().random_bool(0.5);
        }
        if !enabled.iter().skip(1).any(|e| *e) {
            enabled[1] = true;
        } else if enabled.iter().all(|e| *e) {
            enabled[9] = false;
        }
        let cfg = SwarmConfig { enabled };
        debug_assert!(cfg.enabled[0], "the MANDATORY feature must stay enabled");
        debug_assert!(
            cfg.total_weight() > ACTION_TABLE[0].1,
            "a drawn subset keeps at least one optional feature"
        );
        debug_assert!(
            !cfg.enabled.iter().all(|e| *e),
            "a non-reserved seed must use a proper subset"
        );
        cfg
    }

    fn is_enabled(&self, action: Action) -> bool {
        ACTION_TABLE
            .iter()
            .zip(&self.enabled)
            .find(|((a, _), _)| *a == action)
            .is_some_and(|(_, e)| *e)
    }

    /// Renormalized total weight over the enabled features.
    fn total_weight(&self) -> u32 {
        ACTION_TABLE
            .iter()
            .zip(&self.enabled)
            .filter(|(_, e)| **e)
            .map(|((_, w), _)| *w)
            .sum()
    }

    /// The canonical one-line configuration record, printed before the
    /// workload runs. Byte-identical across replays of the same seed — a
    /// failing seed whose configuration is not printed is not reproducible.
    fn log_line(&self, seed: u64, swarm: bool) -> String {
        let mode = if !swarm {
            "off"
        } else if self.enabled.iter().all(|e| *e) {
            "full"
        } else {
            "subset"
        };
        let features: Vec<String> = ACTION_TABLE
            .iter()
            .zip(&self.enabled)
            .filter(|(_, e)| **e)
            .map(|((a, w), _)| format!("{a:?}:{w}"))
            .collect();
        format!(
            "swarm-config sim=udp seed={seed:#x} mode={mode} features=[{}] total_weight={}",
            features.join(","),
            self.total_weight(),
        )
    }
}

/// Draw a weighted-random action among the configuration's enabled features:
/// exactly ONE `random_range` draw over the renormalized total, then a
/// cumulative walk in `ACTION_TABLE` order. With every feature enabled this
/// consumes the same single draw and maps rolls to actions exactly as the
/// historical `0..100` `match` did.
fn pick_action(ctx: &SimContext, cfg: &SwarmConfig) -> Action {
    let roll = ctx.random().random_range(0..cfg.total_weight());
    let mut remaining = roll;
    for ((action, weight), enabled) in ACTION_TABLE.iter().zip(&cfg.enabled) {
        if !enabled {
            continue;
        }
        if remaining < *weight {
            return *action;
        }
        remaining -= weight;
    }
    unreachable!("roll {roll} below the renormalized total always lands on an enabled action")
}

/// A randomized cluster config (non-empty cluster name unless `allow_empty`).
fn random_cluster(ctx: &SimContext, allow_empty: bool) -> ClusterConfig {
    let cluster = if allow_empty && ctx.random().random_bool(0.1) {
        String::new()
    } else {
        format!("cluster-{}", ctx.random().random_range(0..3u8))
    };
    ClusterConfig {
        cluster: cluster.into(),
        affinity_with_port: ctx.random().random_bool(0.5),
        responses: if ctx.random().random_bool(0.6) {
            0
        } else {
            ctx.random().random_range(1..4u32)
        },
        requests: if ctx.random().random_bool(0.6) {
            0
        } else {
            ctx.random().random_range(1..6u32)
        },
        front_timeout: Duration::from_millis(ctx.random().random_range(500..5000)),
        back_timeout: Duration::from_millis(ctx.random().random_range(500..5000)),
        send_proxy_protocol: ctx.random().random_bool(0.3),
        proxy_protocol_every_datagram: ctx.random().random_bool(0.5),
        // 0 = unlimited; otherwise a small per-source cap so the per-source
        // shed and the flow-count bookkeeping are exercised.
        max_flows_per_ip: if ctx.random().random_bool(0.6) {
            0
        } else {
            ctx.random().random_range(1..4u64)
        },
        max_flows_per_subnet: if ctx.random().random_bool(0.6) {
            0
        } else {
            ctx.random().random_range(1..6u64)
        },
        subnet_ipv4_prefix: ctx.random().random_range(24..33u32),
        subnet_ipv6_prefix: 128,
    }
}

/// A random payload sized relative to `max_rx`: empty / tiny / typical /
/// oversized (`> max_rx`, exercising the Truncated drop path).
fn random_payload(ctx: &SimContext, max_rx: usize) -> Vec<u8> {
    let over = max_rx.saturating_add(1).max(2);
    let len = match ctx.random().random_range(0..16u32) {
        0 => 0,
        1..3 => ctx.random().random_range(1..16),
        // moonpool's `random_range` takes an exclusive `Range`, so `..=hi`
        // becomes `..hi + 1`.
        3..13 => ctx.random().random_range(1..max_rx.max(1) + 1).min(512),
        _ => ctx.random().random_range(over..over + 2049),
    };
    let byte: u8 = ctx.random().random();
    vec![byte; len]
}

// --------------------------------------------------------------------------
// The workload: one moonpool iteration == one deterministic seed run.
// --------------------------------------------------------------------------

/// What one seed's run added up to. Two runs of the same seed must produce
/// the same one (the determinism guard), and the full-table guard reads how
/// often each side of the cap was reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fingerprint {
    created: u64,
    evicted: u64,
    /// Every shed: per-source limits and the cap.
    shed: u64,
    /// New flows admitted in the slot of a flow displaced from a full table.
    displaced: u64,
    /// New flows shed from a non-empty table at exactly its cap: every flow
    /// was a conversation.
    shed_all_conversations: u64,
}

/// Optional sink for the per-seed [`Fingerprint`], pushed when a seed ends.
type FingerprintSink = Arc<Mutex<Vec<Fingerprint>>>;
/// Optional sink for the swarm-config stability guard: the configuration
/// drawn for each seed is pushed here so two runs can be compared.
type ConfigSink = Arc<Mutex<Vec<SwarmConfig>>>;

struct UdpSimWorkload {
    steps: usize,
    verbose: bool,
    sink: Option<FingerprintSink>,
    /// `true` draws a per-seed [`SwarmConfig`]; `false` pins the historical
    /// all-features configuration with zero extra RNG consumption.
    swarm: bool,
    config_sink: Option<ConfigSink>,
}

#[async_trait]
impl Workload for UdpSimWorkload {
    fn name(&self) -> &'static str {
        "udp_simulation"
    }

    async fn run(&mut self, ctx: &SimContext) -> SimulationResult<()> {
        let seed = current_sim_seed();
        // Virtual clock base: captured once; the simulated Duration is added to
        // it so the core sees monotonically advancing `Instant`s.
        let base = Instant::now();
        let now = |ctx: &SimContext| base + ctx.time().now();

        // Swarm configuration: drawn from the seeded RNG BEFORE the first
        // operation (a pure function of the seed), and printed before the
        // workload runs so a failing seed's configuration is always in the
        // captured output. With swarm off, no RNG draw happens at all — the
        // run is byte-identical to the historical all-features grammar.
        let swarm_cfg = if self.swarm {
            SwarmConfig::draw(ctx, seed)
        } else {
            SwarmConfig::full()
        };
        eprintln!("{}", swarm_cfg.log_line(seed, self.swarm));
        if let Some(sink) = &self.config_sink {
            sink.lock().unwrap().push(swarm_cfg);
        }

        let initial_cap = ctx.random().random_range(1..32usize);
        let initial_max_rx = 1500usize;
        let cluster = random_cluster(ctx, false);
        let hash_seed: u64 = ctx.random().random();
        let mut mgr = UdpManager::new(cluster, initial_cap, initial_max_rx, hash_seed);
        let mut model = Model::new(initial_cap);
        // The backend set the manager selects from. `Action::ChangeBackendSet`
        // is what mutates it during the run.
        let mut backends = SimBackends::full();
        let mut max_rx = initial_max_rx;

        model.drain(&mut mgr, None, "init");
        model.check(&mut mgr, 0, "init");

        for step in 1..=self.steps {
            let action = pick_action(ctx, &swarm_cfg);
            if self.verbose && step % 500 == 0 {
                eprintln!(
                    "seed={seed:#x} step={step} action={action:?} flows={} created={} evicted={}",
                    mgr.flow_count(),
                    model.created_seen,
                    model.evicted_seen,
                );
            }

            // The source of this step's client datagram, for `Model::drain`.
            let mut client = None;
            match action {
                Action::ClientDatagram => {
                    // One datagram in four comes from a client that already
                    // holds a flow. Out of 32 pooled sources a uniform draw
                    // seldom returns to a flow the backend answered, so a
                    // table full of conversations, the one state where a new
                    // flow is still shed at the cap, was almost never built.
                    let src = if !model.shadow.is_empty() && ctx.random().random_bool(0.25) {
                        let i = ctx.random().random_range(0..model.shadow.len());
                        model
                            .shadow
                            .values()
                            .nth(i)
                            .map(|flow| flow.client)
                            .expect("the index was drawn below the number of live flows")
                    } else {
                        pooled_source(ctx)
                    };
                    let payload = random_payload(ctx, max_rx);
                    mgr.handle_input(
                        ManagerInput::ClientDatagram {
                            src,
                            dst: LISTENER,
                            payload: &payload,
                            backends: &mut backends,
                        },
                        now(ctx),
                    );
                    client = Some(src);
                }
                Action::ChangeBackendSet => {
                    // Mutate the set the manager selects from, between one
                    // admission and the next. This is the interleaving the
                    // retired `BackendResolved` used to inject, in the shape
                    // the inverted architecture has for it. Drawing zero is
                    // deliberate: an empty set is the cluster-has-nothing case
                    // that makes the next admission fail outright.
                    let n = ctx.random().random_range(0..5u8);
                    backends.backends = (0..n).map(pooled_backend).collect();
                }
                Action::BackendDatagram => {
                    let flow = if !model.established.is_empty() && ctx.random().random_bool(0.7) {
                        let i = ctx.random().random_range(0..model.established.len());
                        model.established[i]
                    } else {
                        ctx.random().random_range(0..64usize)
                    };
                    let payload = random_payload(ctx, max_rx);
                    mgr.handle_input(
                        ManagerInput::BackendDatagram {
                            flow,
                            payload: &payload,
                        },
                        now(ctx),
                    );
                }
                Action::ReconfigCluster => {
                    let cfg = random_cluster(ctx, true);
                    mgr.handle_input(ManagerInput::Config(ConfigEvent::SetCluster(cfg)), now(ctx));
                }
                Action::SetMaxFlows => {
                    let n = if ctx.random().random_bool(0.5) {
                        ctx.random().random_range(0..mgr.flow_count() + 1)
                    } else {
                        ctx.random().random_range(1..64)
                    };
                    model.cap_high_water = model.cap_high_water.max(n);
                    mgr.handle_input(ManagerInput::Config(ConfigEvent::SetMaxFlows(n)), now(ctx));
                }
                Action::SetMaxRx => {
                    max_rx = ctx.random().random_range(16..4096);
                    mgr.handle_input(
                        ManagerInput::Config(ConfigEvent::SetMaxRxDatagramSize(max_rx)),
                        now(ctx),
                    );
                }
                Action::Drain => {
                    // Drain is a one-way latch: drain, shed, reap, verify
                    // drain-to-zero, then stand up a fresh listener.
                    mgr.handle_input(ManagerInput::Config(ConfigEvent::Drain), now(ctx));
                    {
                        let src = pooled_source(ctx);
                        let payload = random_payload(ctx, max_rx);
                        mgr.handle_input(
                            ManagerInput::ClientDatagram {
                                src,
                                dst: LISTENER,
                                payload: &payload,
                                backends: &mut backends,
                            },
                            now(ctx),
                        );
                        // A draining listener still forwards on a flow it
                        // already tracks, so this datagram has a source the
                        // model must hear about before the reap below.
                        model.drain(&mut mgr, Some(src), "drain-episode");
                    }
                    // Push the virtual clock past every idle deadline.
                    let _ = ctx.time().sleep(Duration::from_secs(30)).await;
                    mgr.handle_timeout(now(ctx));
                    model.drain(&mut mgr, None, "drain-episode");
                    mgr.close_all(now(ctx));
                    model.drain(&mut mgr, None, "drain-episode");
                    assert_eq!(
                        mgr.flow_count(),
                        0,
                        "seed={seed:#x} step={step} [drain-episode]: drain+reap did not reach zero",
                    );
                    assert_eq!(
                        model.created_seen, model.evicted_seen,
                        "seed={seed:#x} step={step} [drain-episode]: created {} != evicted {} after drain",
                        model.created_seen, model.evicted_seen,
                    );
                    let cfg = random_cluster(ctx, false);
                    let cap = ctx.random().random_range(1..32usize);
                    max_rx = 1500;
                    mgr = UdpManager::new(cfg, cap, max_rx, hash_seed);
                    model.cap_high_water = model.cap_high_water.max(cap);
                    model.established.clear();
                    assert!(
                        model.shadow.is_empty(),
                        "seed={seed:#x} step={step} [drain-episode]: {} flows outlived the \
                         manager that held them",
                        model.shadow.len(),
                    );
                }
                Action::AdvanceClock => {
                    let delta_ms = if ctx.random().random_bool(0.12) {
                        ctx.random().random_range(5_000..15_000)
                    } else {
                        ctx.random().random_range(1..300)
                    };
                    let _ = ctx.time().sleep(Duration::from_millis(delta_ms)).await;
                    mgr.handle_timeout(now(ctx));
                }
                Action::AbortFlow => {
                    let flow = ctx.random().random_range(0..64usize);
                    mgr.abort_flow(flow, now(ctx), CloseReason::Aborted);
                }
                Action::CloseAll => {
                    mgr.close_all(now(ctx));
                    model.established.clear();
                }
            }

            // Drain outputs and fold them into the model. There is no
            // resolution round-trip to honour any more: a flow that reaches
            // `OpenUpstream` is already established, and `drain` records it.
            model.drain(&mut mgr, client, "step");

            // Buggify: low-probability extra adversarial events, using
            // moonpool's fault-injection primitive. Each arm is gated by its
            // sibling grammar feature so a swarm subset omits the fault along
            // with the feature; a disabled arm is skipped (never redrawn),
            // keeping the draw sequence a pure function of (seed, config).
            if buggify_with_prob!(0.02) {
                let arm = ctx.random().random_range(0..4u8);
                let arm_feature = match arm {
                    0 => Action::ChangeBackendSet,
                    1 => Action::ReconfigCluster,
                    2 => Action::SetMaxFlows,
                    _ => Action::AdvanceClock,
                };
                if swarm_cfg.is_enabled(arm_feature) {
                    match arm {
                        0 => {
                            // Adversarial backend-set churn: empty the set,
                            // then refill it, so an admission can land on
                            // either side of the change.
                            backends.backends.clear();
                            let n = ctx.random().random_range(0..5u8);
                            backends.backends = (0..n).map(pooled_backend).collect();
                        }
                        1 => {
                            for _ in 0..ctx.random().random_range(2..6u8) {
                                let cfg = random_cluster(ctx, true);
                                mgr.handle_input(
                                    ManagerInput::Config(ConfigEvent::SetCluster(cfg)),
                                    now(ctx),
                                );
                            }
                        }
                        2 => {
                            let n = ctx.random().random_range(0..2usize);
                            model.cap_high_water = model.cap_high_water.max(n);
                            mgr.handle_input(
                                ManagerInput::Config(ConfigEvent::SetMaxFlows(n)),
                                now(ctx),
                            );
                        }
                        _ => {
                            // Giant jump relative to the 5s max idle timeout (so it
                            // mass-reaps), but bounded so the run stays within
                            // moonpool's simulated-time budget over a deep sweep.
                            let _ = ctx
                                .time()
                                .sleep(Duration::from_secs(ctx.random().random_range(10..60)))
                                .await;
                            mgr.handle_timeout(now(ctx));
                        }
                    }
                }
            }

            model.drain(&mut mgr, None, "buggify");
            model.check(&mut mgr, step, "step");
        }

        // FINAL invariant: a clock jump well past every idle deadline (the max
        // idle timeout is 5s) + close_all must drain to zero.
        let _ = ctx.time().sleep(Duration::from_secs(60)).await;
        mgr.handle_timeout(now(ctx));
        model.drain(&mut mgr, None, "final");
        mgr.close_all(now(ctx));
        model.drain(&mut mgr, None, "final");

        assert_eq!(
            mgr.flow_count(),
            0,
            "seed={seed:#x}: FINAL close_all left {} live flows",
            mgr.flow_count(),
        );
        assert!(
            mgr.poll_timeout().is_none(),
            "seed={seed:#x}: FINAL close_all left an armed timer {:?}",
            mgr.poll_timeout(),
        );
        assert_eq!(
            model.created_seen, model.evicted_seen,
            "seed={seed:#x}: FINAL created {} != evicted {} (flow/slab leak)",
            model.created_seen, model.evicted_seen,
        );

        if self.verbose {
            eprintln!(
                "seed={seed:#x} DONE steps={} created={} evicted={} shed={} shed_at_cap={} \
                 shed_all_conversations={} displaced={} peak_flows={}",
                self.steps,
                model.created_seen,
                model.evicted_seen,
                model.shed_seen,
                model.shed_at_cap_seen,
                model.shed_all_conversations_seen,
                model.displaced_seen,
                model.peak_flows,
            );
        }
        if let Some(sink) = &self.sink {
            sink.lock().unwrap().push(Fingerprint {
                created: model.created_seen,
                evicted: model.evicted_seen,
                shed: model.shed_seen,
                displaced: model.displaced_seen,
                shed_all_conversations: model.shed_all_conversations_seen,
            });
        }

        Ok(())
    }
}

// --------------------------------------------------------------------------
// Env-knob parsing (decimal or 0x-hex) + run-time budget.
// --------------------------------------------------------------------------

fn parse_u64(s: &str) -> Option<u64> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        t.parse::<u64>().ok()
    }
}

fn env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok().and_then(|s| parse_u64(&s))
}

fn env_usize(key: &str) -> Option<usize> {
    env_u64(key).map(|v| v as usize)
}

/// First seed of a sweep: `SOZU_SIM_SEED_BASE`, rounded down to a multiple
/// of four by [`align_seed_base`]; `0` when unset.
fn seed_base() -> u64 {
    env_u64(SEED_BASE_ENV).map_or(0, align_seed_base)
}

/// moonpool aborts a seed whose simulated time exceeds its run-time budget
/// (default 1 hour). This workload advances logical time by up to ~90s per step
/// (a drain or big clock jump plus a buggify giant jump), so a deep sweep
/// legitimately spans many hours of *simulated* time. Budget generously and
/// proportionally to the step count so a long-but-healthy run is never mistaken
/// for a stall. This is logical time only — moonpool runs it in milliseconds.
fn run_budget(steps: usize) -> Duration {
    Duration::from_secs((steps as u64).saturating_mul(150).saturating_add(3_600))
}

/// Panic with the full per-iteration error detail when any run failed.
fn assert_no_failures(report: &SimulationReport) {
    if report.failed_runs != 0 {
        let errs: Vec<String> = report
            .individual_metrics
            .iter()
            .filter_map(|r| r.as_ref().err().map(|e| format!("{e:?}")))
            .collect();
        panic!(
            "failed_runs={} seeds_failing={:?}\nassertion_violations={:?}\ncoverage_violations={:?}\nerrors:\n{}",
            report.failed_runs,
            report.seeds_failing,
            report.assertion_violations,
            report.coverage_violations,
            errs.join("\n---\n"),
        );
    }
}

// --------------------------------------------------------------------------
// Tests.
// --------------------------------------------------------------------------

/// Deterministic seed sweep (FoundationDB nightly seed-sweep / VOPR analog).
/// On a hard invariant violation the panic carries the failing seed + step;
/// moonpool also lists it in `report.seeds_failing`.
#[test]
fn udp_simulation_seed_sweep() {
    let steps = env_usize("SOZU_UDP_SIM_STEPS").unwrap_or(3_000);
    let swarm = swarm_enabled();

    // Single-seed replay mode.
    if let Some(seed) = env_u64("SOZU_UDP_SIM_SEED") {
        eprintln!("== UDP sim single-seed replay: seed={seed:#x} steps={steps} swarm={swarm} ==");
        let report = SimulationBuilder::new()
            .workload(UdpSimWorkload {
                steps,
                verbose: true,
                sink: None,
                swarm,
                config_sink: None,
            })
            .set_debug_seeds(vec![seed])
            // Without an explicit iteration count, `SimulationBuilder`
            // defaults to `UntilCoverageStable` (up to 1000 iterations) and
            // would keep drawing FRESH random seeds after this one — fixing
            // it to 1 is what actually makes this "replay that ONE seed",
            // matching the documented `SOZU_UDP_SIM_SEED` contract (the
            // TCP preread sim's replay path carries the same fix).
            .set_iterations(1)
            .run_time_budget(run_budget(steps))
            .run()
            .expect("moonpool refused the simulation configuration");
        assert_no_failures(&report);
        return;
    }

    let seeds = env_usize("SOZU_UDP_SIM_SEEDS").unwrap_or(256);
    let base = seed_base();
    eprintln!("== UDP sim sweep: {seeds} seeds from {base:#x} ==");
    let report = SimulationBuilder::new()
        .workload(UdpSimWorkload {
            steps,
            verbose: false,
            sink: None,
            swarm,
            config_sink: None,
        })
        .set_debug_seeds(campaign_seeds(base, seeds))
        .set_iterations(seeds)
        .run_time_budget(run_budget(steps))
        .run()
        .expect("moonpool refused the simulation configuration");
    assert_no_failures(&report);
}

/// Fast smoke test pinning one representative seed. Swarm is off so the
/// pinned trajectory stays byte-identical to the pre-swarm harness (no
/// config draw touches the RNG stream) and the smoke test keeps exercising
/// the full grammar.
#[test]
fn udp_simulation_replays_known_seed() {
    let steps = 4_000;
    let report = SimulationBuilder::new()
        .workload(UdpSimWorkload {
            steps,
            verbose: false,
            sink: None,
            swarm: false,
            config_sink: None,
        })
        .set_debug_seeds(vec![0x5E_ED_C0_DE])
        // Pin the run to exactly this seed (see the replay-path comment).
        .set_iterations(1)
        .run_time_budget(run_budget(steps))
        .run()
        .expect("moonpool refused the simulation configuration");
    assert_no_failures(&report);
}

/// Determinism guard: the same seed yields an identical observable trace.
/// If this diverges, the core gained a hidden nondeterministic dependency
/// (wall clock, rand, hash-map iteration leaking into outputs).
#[test]
fn udp_simulation_is_deterministic() {
    fn fingerprint(seed: u64) -> Fingerprint {
        let steps = 1_500;
        let sink: FingerprintSink = Arc::new(Mutex::new(Vec::new()));
        let report = SimulationBuilder::new()
            .workload(UdpSimWorkload {
                steps,
                verbose: false,
                sink: Some(sink.clone()),
                // Swarm stays ON here: the guard then also covers the config
                // draw itself (a nondeterministic draw would fork the trace).
                swarm: true,
                config_sink: None,
            })
            .set_debug_seeds(vec![seed])
            // Pin the run to exactly this seed (see the replay-path comment).
            .set_iterations(1)
            .run_time_budget(run_budget(steps))
            .run()
            .expect("moonpool refused the simulation configuration");
        assert_no_failures(&report);
        let v = sink.lock().unwrap();
        *v.first().expect("workload recorded a fingerprint")
    }

    let a = fingerprint(0x00AB_CDEF);
    let b = fingerprint(0x00AB_CDEF);
    assert_eq!(
        a, b,
        "same seed must yield an identical trace (determinism)"
    );
    assert_eq!(
        a.created, a.evicted,
        "final close_all must evict everything created (no leak)"
    );
}

/// The sweep reaches both things a full table does to a new flow, so the
/// invariants `Model::drain` holds on each are not vacuously green: a flow
/// that is not a conversation gives its slot, and a table of conversations
/// sheds the newcomer.
///
/// Before the displacement rule, the first never happened: a full table shed
/// every new flow, and this guard reads zero displaced flows.
///
/// To SEE THIS RED: in `UdpManager::on_client_datagram`
/// (`crates/lib/src/protocol/udp/manager.rs`), make the cap branch shed without
/// looking for a flow to displace. Invariant (e) of `Model::drain` then
/// fails first ("a new flow was shed from a full table while FlowId .. was
/// not a conversation").
#[test]
fn udp_simulation_reaches_both_sides_of_a_full_table() {
    let steps = 1_500;
    let seeds = 32;
    let sink: FingerprintSink = Arc::new(Mutex::new(Vec::new()));
    let report = SimulationBuilder::new()
        .workload(UdpSimWorkload {
            steps,
            verbose: false,
            sink: Some(sink.clone()),
            swarm: true,
            config_sink: None,
        })
        .set_debug_seeds(campaign_seeds(0, seeds))
        .set_iterations(seeds)
        .run_time_budget(run_budget(steps))
        .run()
        .expect("moonpool refused the simulation configuration");
    assert_no_failures(&report);

    let runs = sink.lock().unwrap();
    assert_eq!(runs.len(), seeds, "every seed records its fingerprint");
    let displaced: u64 = runs.iter().map(|run| run.displaced).sum();
    let shed_all_conversations: u64 = runs.iter().map(|run| run.shed_all_conversations).sum();
    let seeds_displacing = runs.iter().filter(|run| run.displaced > 0).count();
    let seeds_shedding = runs
        .iter()
        .filter(|run| run.shed_all_conversations > 0)
        .count();
    eprintln!(
        "full-table coverage over {seeds} seeds: displaced={displaced} in {seeds_displacing} \
         seeds, shed_all_conversations={shed_all_conversations} in {seeds_shedding} seeds"
    );
    assert!(
        displaced > 0,
        "no seed displaced a flow: the full-table rule was never exercised"
    );
    assert!(
        shed_all_conversations > 0,
        "no seed shed a new flow from a table of conversations: the rule's other side \
         was never exercised"
    );
}

/// Swarm-config stability: the configuration drawn for a seed is a pure
/// function of that seed. Two fresh runs of the same seed must record the
/// identical [`SwarmConfig`] (and therefore print a byte-identical
/// `swarm-config` line — the replay contract).
#[test]
fn udp_swarm_config_is_stable_across_draws() {
    fn draw(seed: u64) -> SwarmConfig {
        let steps = 8;
        let sink: ConfigSink = Arc::new(Mutex::new(Vec::new()));
        let report = SimulationBuilder::new()
            .workload(UdpSimWorkload {
                steps,
                verbose: false,
                sink: None,
                swarm: true,
                config_sink: Some(sink.clone()),
            })
            .set_debug_seeds(vec![seed])
            .set_iterations(1)
            .run_time_budget(run_budget(steps))
            .run()
            .expect("moonpool refused the simulation configuration");
        assert_no_failures(&report);
        let v = sink.lock().unwrap();
        *v.first().expect("workload recorded a swarm config")
    }

    // Several seeds so both the reserved full configuration and subsets are hit.
    for seed in [0x0Au64, 0x0B, 0x0C, 0x5EED_5EED, 0xDEAD_BEEF] {
        let a = draw(seed);
        let b = draw(seed);
        assert_eq!(
            a, b,
            "seed={seed:#x}: swarm config must be identical across two draws"
        );
        assert!(
            a.is_enabled(Action::ClientDatagram),
            "seed={seed:#x}: the MANDATORY ClientDatagram feature must always be enabled"
        );
        assert_eq!(
            a.enabled.iter().all(|e| *e),
            inclusive_seed(seed),
            "seed={seed:#x}: only reserved seeds may use the full grammar"
        );
        assert_eq!(a.log_line(seed, true), b.log_line(seed, true));
    }
}

#[test]
fn udp_campaign_reserves_one_inclusive_seed_per_four() {
    // Wherever `SOZU_SIM_SEED_BASE` points, the aligned campaign keeps the
    // reservation `inclusive_seed` and `align_seed_base` agree on.
    for base in [0, 1, 7, 0xDEAD_BEEF, u64::MAX - 256].map(align_seed_base) {
        assert!(inclusive_seed(base), "base={base:#x}");
        for count in [1usize, 3, 4, 5, 256] {
            let seeds = campaign_seeds(base, count);
            let inclusive = seeds.iter().filter(|seed| inclusive_seed(**seed)).count();
            assert_eq!(inclusive, count.div_ceil(4), "base={base:#x} count={count}");
            assert_eq!(seeds.len() - inclusive, count - count.div_ceil(4));
        }
    }
}

#[test]
fn env_parse_accepts_hex_and_decimal() {
    assert_eq!(parse_u64("42"), Some(42));
    assert_eq!(parse_u64(" 256 "), Some(256));
    assert_eq!(parse_u64("0xdeadbeef"), Some(0xdead_beef));
    assert_eq!(parse_u64("0XFF"), Some(0xFF));
    assert_eq!(parse_u64("notanumber"), None);
}
