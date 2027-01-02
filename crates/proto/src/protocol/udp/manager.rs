//! The sans-io [`UdpManager`]: admission, flow table, LB request, timers.
//!
//! `UdpManager` owns the flow table (`HashMap<FlowKey, FlowId>` over a
//! `slab::Slab<UdpFlow>`), admission ("allocate nothing for unknown / over-cap
//! / invalid datagrams"), the flow-table cap, the displacement of a flow that
//! is not yet a conversation when the table is full, shedding, the per-source flow
//! limits (`max_flows_per_ip` / `max_flows_per_subnet`), pluggable flow-key
//! extraction ([`FlowKeyExtractor`]), backend selection for new flows (from
//! the [`BackendSource`] view the embedder supplies), and the
//! timer scheduling: a **single armed manager-wide deadline**, with each
//! expiry **revalidating every flow's idle deadline** so a stale expiry can
//! never close a refreshed flow. The flows are also kept ordered by that
//! deadline (`UdpManager::deadlines`), so the next deadline and the flows an
//! expiry finds due are read without a pass over the table.
//!
//! Pure: every entry point that depends on time takes `now: Instant`; the hash
//! seed is injected at construction. The shell drives the manager with
//! [`ManagerInput`] and drains [`Output`] via [`UdpManager::poll_output`].

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    hash::{Hash, Hasher},
    net::{IpAddr, SocketAddr},
    time::Instant,
};

use slab::Slab;
use sozu_command::state::ClusterId;

use crate::protocol::udp::{
    BackendSource, ClusterConfig, ConfigEvent, DropReason, FlowId, FlowKey, ManagerInput,
    MetricEvent, Output, Transmit,
    flow::{CloseReason, FlowPhase, UdpFlow},
    proxy_protocol::prepend_dgram_header,
};
use crate::server::subnet_key;

/// Live flow count per cluster, then per source key (an IP or a masked
/// subnet). Nested so a lookup borrows the cluster id instead of cloning it,
/// as `SessionManager` does for the TCP/HTTP connection counters.
type SourceCounts = HashMap<ClusterId, HashMap<IpAddr, usize>>;

/// The subnet key of `ip` under the prefixes captured in `cfg`.
fn subnet_of(cfg: &ClusterConfig, ip: IpAddr) -> IpAddr {
    subnet_key(&ip, cfg.subnet_ipv4_prefix, cfg.subnet_ipv6_prefix)
}

/// The live flow count recorded for `(cluster, key)`; `0` when absent.
fn source_count(counts: &SourceCounts, cluster: &str, key: &IpAddr) -> usize {
    counts
        .get(cluster)
        .and_then(|by_key| by_key.get(key))
        .copied()
        .unwrap_or(0)
}

/// Count one more flow for `(cluster, key)`.
fn source_incr(counts: &mut SourceCounts, cluster: &ClusterId, key: IpAddr) {
    *counts
        .entry(cluster.clone())
        .or_default()
        .entry(key)
        .or_insert(0) += 1;
}

/// Count one flow less for `(cluster, key)`, removing entries that reach zero
/// so the maps never outgrow the live flow set.
fn source_decr(counts: &mut SourceCounts, cluster: &str, key: &IpAddr) {
    let Some(by_key) = counts.get_mut(cluster) else {
        debug_assert!(false, "a closing flow's cluster must have a source count");
        return;
    };
    match by_key.get_mut(key) {
        Some(count) if *count > 1 => *count -= 1,
        Some(_) => {
            by_key.remove(key);
        }
        None => debug_assert!(false, "a closing flow's source must have a count"),
    }
    if by_key.is_empty() {
        counts.remove(cluster);
    }
}

/// Every live flow keyed by its idle deadline, earliest first; the flow id
/// breaks ties, so two flows that share a deadline are two entries.
type DeadlineIndex = BTreeSet<(Instant, FlowId)>;

/// Move `flow`'s entry of the deadline index from `before` to `after`, the
/// flow's idle deadline on either side of a refresh. A refresh that leaves the
/// deadline where it was (two datagrams in one clock reading) touches nothing.
///
/// A free function over the one field, like [`source_incr`], so a caller may
/// hold the flow it borrowed from the slab across the call.
fn move_deadline(deadlines: &mut DeadlineIndex, flow: FlowId, before: Instant, after: Instant) {
    if before == after {
        debug_assert!(
            deadlines.contains(&(before, flow)),
            "FlowId {flow} has no deadline entry at its unchanged deadline"
        );
        return;
    }
    let removed = deadlines.remove(&(before, flow));
    let inserted = deadlines.insert((after, flow));
    // Pair: the old entry was there, and the new one was not.
    debug_assert!(
        removed,
        "FlowId {flow} had no deadline entry at the deadline it is refreshed from"
    );
    debug_assert!(
        inserted,
        "FlowId {flow} already had a deadline entry at the deadline it is refreshed to"
    );
}

/// Extracts a [`FlowKey`] from an admitted client datagram. The default
/// [`SourceTupleExtractor`] keys on the real client source address (source IP
/// and port, whatever the cluster's affinity key). The trait is the
/// only seam for alternative keying (e.g. a QUIC-CID extractor, a non-goal);
/// the 4-tuple impl is the only one in scope.
pub trait FlowKeyExtractor {
    /// Compute the flow key for a datagram from `src`. Returns `None` to reject
    /// the datagram (the manager then emits `Drop(Invalid)` and allocates
    /// nothing). `cfg` is the listener's active cluster config.
    fn flow_key(&self, src: SocketAddr, payload: &[u8], cfg: &ClusterConfig) -> Option<FlowKey>;
}

/// The in-scope flow-key extractor: keys on the real client source address,
/// IP and port. The cluster's `affinity_with_port` knob is not read here: it
/// shapes the backend-selection hash only ([`UdpManager`]'s `affinity_hash`).
#[derive(Clone, Copy, Debug, Default)]
pub struct SourceTupleExtractor;

impl FlowKeyExtractor for SourceTupleExtractor {
    fn flow_key(&self, src: SocketAddr, payload: &[u8], _cfg: &ClusterConfig) -> Option<FlowKey> {
        // "Silence is a virtue": an empty datagram is not a valid flow trigger.
        if payload.is_empty() {
            return None;
        }
        Some(FlowKey::from_src(src))
    }
}

/// The pure UDP flow manager. Generic over the flow-key extractor so the seam
/// stays type-checked; the shell instantiates it with [`SourceTupleExtractor`].
pub struct UdpManager<E: FlowKeyExtractor = SourceTupleExtractor> {
    /// `FlowKey -> FlowId` lookup for tracked-flow reuse (two-tier selection).
    table: HashMap<FlowKey, FlowId>,
    /// Slab of admitted flows; the slot index is the [`FlowId`].
    flows: Slab<UdpFlow>,
    /// The flows of `flows` ordered by idle deadline: exactly one entry per
    /// flow, `(flow.idle_deadline, id)` (`check_invariants` (6)). It is what
    /// [`reschedule`](Self::reschedule) reads the next deadline from and what
    /// [`handle_timeout`](Self::handle_timeout) reads the due flows from, so
    /// neither walks the slab: a datagram costs the same whatever the table
    /// holds. [`displaceable_flow`](Self::displaceable_flow) searches it too.
    /// Kept in step at the three places a deadline is born, moves or dies:
    /// admission, a forwarded datagram in either direction
    /// ([`move_deadline`]), and [`remove_flow`](Self::remove_flow).
    deadlines: DeadlineIndex,
    /// Flow-table cap. At the cap, a new flow takes the slot of a flow that
    /// is not yet a conversation (`displaceable_flow`), or is shed when
    /// there is none (drop + metric).
    max_flows: usize,
    /// Live flows that are not yet a conversation
    /// ([`UdpFlow::is_conversation`]): the ones a full table may displace.
    /// Kept so that a table of conversations sheds a newcomer without a pass
    /// over the slab, as a full table always did; a newcomer's source address
    /// can be forged, so what refusing it costs must not grow with the table.
    displaceable: usize,
    /// Live flows per `(cluster, source IP)`, for the cluster's
    /// `max_flows_per_ip`. Every admitted flow is counted, whatever the
    /// limit, so a limit raised from `0` at runtime applies to the flows
    /// already open. Keyed on the cluster each flow captured at admission.
    flows_per_ip: SourceCounts,
    /// Live flows per `(cluster, source subnet)`, for `max_flows_per_subnet`.
    /// The subnet key uses the prefixes the flow captured at admission, so a
    /// close always decrements the key its admission incremented.
    flows_per_subnet: SourceCounts,
    /// Maximum accepted rx datagram size; larger datagrams are dropped as
    /// truncated.
    max_rx_datagram_size: usize,
    /// Active cluster routing + per-cluster knobs for *new* flows.
    cluster: ClusterConfig,
    /// Per-worker hash seed, injected once at construction; persisted across
    /// reconfig for stable affinity.
    hash_seed: u64,
    /// Pluggable flow-key extractor.
    extractor: E,
    /// Draining: admit no new flows; let existing ones reach teardown.
    draining: bool,

    /// FIFO of outputs the shell drains via [`poll_output`].
    outputs: VecDeque<Output>,
    /// Why each flow named by an `Output::CloseFlow` of `outputs` is closed,
    /// in the same order. [`poll_output`](Self::poll_output) takes one with
    /// each `CloseFlow`, so an embedder that never asks for the reasons does
    /// not make this grow.
    close_reasons: VecDeque<CloseReason>,
    /// The reason of the last `Output::CloseFlow` handed out.
    last_close_reason: Option<CloseReason>,
    /// The single armed manager-wide deadline currently reflected to the shell
    /// via the last `ArmTimer`. `None` means no timer is armed — which
    /// [`handle_timeout`](Self::handle_timeout) sets on entry, because the
    /// expiry that called it consumed the shell's wheel entry.
    armed_deadline: Option<Instant>,

    /// High-water mark of every `max_flows` cap ever set (construction +
    /// `SetMaxFlows`). The live cap can be shrunk below `flows.len()` by a
    /// `SetMaxFlows`, so `flows.len() <= max_flows` is NOT an invariant; but a
    /// flow can only ever have been admitted under *some* cap that was in force
    /// at admission, so `flows.len() <= max_flows_high_water` always holds.
    /// Debug-only — only read by [`check_invariants`](Self::check_invariants).
    #[cfg(debug_assertions)]
    max_flows_high_water: usize,
}

impl UdpManager<SourceTupleExtractor> {
    /// Construct a manager with the default client source-address extractor.
    pub fn new(
        cluster: ClusterConfig,
        max_flows: usize,
        max_rx_datagram_size: usize,
        hash_seed: u64,
    ) -> Self {
        Self::with_extractor(
            cluster,
            max_flows,
            max_rx_datagram_size,
            hash_seed,
            SourceTupleExtractor,
        )
    }
}

impl<E: FlowKeyExtractor> UdpManager<E> {
    /// Construct a manager with a custom flow-key extractor.
    pub fn with_extractor(
        cluster: ClusterConfig,
        max_flows: usize,
        max_rx_datagram_size: usize,
        hash_seed: u64,
        extractor: E,
    ) -> Self {
        UdpManager {
            table: HashMap::new(),
            flows: Slab::new(),
            deadlines: DeadlineIndex::new(),
            max_flows,
            displaceable: 0,
            flows_per_ip: HashMap::new(),
            flows_per_subnet: HashMap::new(),
            max_rx_datagram_size,
            cluster,
            hash_seed,
            extractor,
            draining: false,
            outputs: VecDeque::new(),
            close_reasons: VecDeque::new(),
            last_close_reason: None,
            armed_deadline: None,
            #[cfg(debug_assertions)]
            max_flows_high_water: max_flows,
        }
    }

    // ---- introspection (used by log macros / tests / the shell) ------------

    /// Number of currently admitted flows. Mirrors `udp.active_flows`.
    pub fn flow_count(&self) -> usize {
        self.flows.len()
    }

    /// The configured flow-table cap.
    pub fn max_flows(&self) -> usize {
        self.max_flows
    }

    /// The cluster routing + per-cluster knobs new flows are admitted under.
    pub fn cluster_config(&self) -> &ClusterConfig {
        &self.cluster
    }

    /// Whether the listener is draining.
    pub fn is_draining(&self) -> bool {
        self.draining
    }

    /// Borrow a live flow by id, for the shell to read the client and the
    /// backend it was given.
    pub fn flow(&self, flow: FlowId) -> Option<&UdpFlow> {
        self.flows.get(flow)
    }

    // ---- input -------------------------------------------------------------

    /// Feed one input into the manager. Pure: `now` is injected.
    pub fn handle_input(&mut self, input: ManagerInput<'_>, now: Instant) {
        match input {
            ManagerInput::ClientDatagram {
                src,
                dst,
                payload,
                backends,
            } => self.on_client_datagram(src, dst, payload, backends, now),
            ManagerInput::BackendDatagram { flow, payload } => {
                self.on_backend_datagram(flow, payload, now)
            }
            ManagerInput::Config(event) => self.on_config(event, now),
        }
        // Post-condition: the public method ran to completion under the caller's
        // lock, so every structural invariant must hold again.
        self.debug_assert_invariants();
    }

    /// Tear down a single flow on demand, emitting the same outputs a normal
    /// idle close produces — `Output::Metric(MetricEvent::FlowEvicted)` then
    /// `Output::CloseFlow(flow)` — so the shell draining `poll_output()`
    /// decrements `udp.active_flows` and frees the upstream socket exactly once.
    ///
    /// The shell calls this when it cannot establish a flow it just admitted:
    /// the upstream `connect()` failed (EMFILE / connection refused) or no
    /// backend resolved. Without it the flow would sit `AwaitingBackend` /
    /// `Established` pinning a `max_flows` slot for the full idle timeout.
    ///
    /// Idempotent: a missing flow or one already `Closing` is a no-op — no
    /// double-evict, no gauge underflow. Works in either `AwaitingBackend` or
    /// `Established`. `now` is accepted for signature symmetry with the other
    /// time-driven entry points (the teardown itself is time-independent).
    pub fn abort_flow(&mut self, flow: FlowId, _now: Instant, reason: CloseReason) {
        self.close_flow(flow, reason);
        self.debug_assert_invariants();
    }

    /// Tear down EVERY live flow, emitting — for each — the same outputs a
    /// normal idle close produces (`Output::Metric(MetricEvent::FlowEvicted)`
    /// then `Output::CloseFlow(flow)`), so the shell draining `poll_output()`
    /// decrements `udp.active_flows` and frees each upstream socket exactly once
    /// per flow.
    ///
    /// The shell calls this on listener remove / deactivate / soft-stop before
    /// dropping the manager, so the active-flows gauge does not leak. Draining
    /// the flow table + slab to zero; a flow already `Closing` is skipped
    /// (idempotent, no double-evict, no underflow). After this returns,
    /// `flow_count() == 0` and no timer is armed.
    pub fn close_all(&mut self, now: Instant) {
        // Snapshot the live ids first: `close_flow` mutates the slab, so we must
        // not iterate it while closing. `Closing` slots are already gone from
        // the slab (`close_flow` removes them), so every id here is live.
        let live: Vec<FlowId> = self.flows.iter().map(|(id, _)| id).collect();
        for flow_id in live {
            self.abort_flow(flow_id, now, CloseReason::Drain);
        }
        // Post: the table and slab are drained to zero and no timer is armed.
        #[cfg(debug_assertions)]
        {
            debug_assert_eq!(self.flow_count(), 0, "close_all must drain every flow");
            debug_assert!(
                self.table.is_empty(),
                "close_all must clear every table entry"
            );
            debug_assert!(
                self.armed_deadline.is_none(),
                "close_all must leave no armed timer"
            );
        }
        self.debug_assert_invariants();
    }

    fn on_client_datagram(
        &mut self,
        src: SocketAddr,
        dst: SocketAddr,
        payload: &[u8],
        backends: &mut dyn BackendSource,
        now: Instant,
    ) {
        // Over-size check first — never allocate for a truncated datagram.
        if payload.len() > self.max_rx_datagram_size {
            self.drop_datagram(DropReason::Truncated);
            return;
        }
        // Extract the flow key; rejection allocates nothing.
        let key = match self.extractor.flow_key(src, payload, &self.cluster) {
            Some(key) => key,
            None => {
                self.drop_datagram(DropReason::Invalid);
                return;
            }
        };

        // Tracked flow → reuse its backend (two-tier selection).
        if let Some(&flow_id) = self.table.get(&key) {
            self.forward_on_existing_flow(flow_id, dst, payload, now);
            return;
        }

        // No cluster → no backend for a new flow. Asked behind the lookup: the
        // flows of a frontend that is removed keep the backend and the contract
        // they were admitted with, both ways, until they end.
        if self.cluster.cluster.is_empty() {
            self.drop_datagram(DropReason::NoBackend);
            return;
        }

        // New flow. Draining or at cap → shed, allocate nothing.
        // Drop / shed paths ("silence is a virtue"): a reject must allocate
        // nothing, so `flows.len()` is unchanged across it. Snapshot the count
        // to pair-assert that on every early return below. Not debug-gated: the
        // `debug_assert_eq!`s that read it compile in release too (execution only
        // is gated); the read is dead there and the optimizer drops the binding.
        let flows_before_admit = self.flows.len();
        if self.draining {
            self.drop_datagram(DropReason::Shed);
            debug_assert_eq!(
                self.flows.len(),
                flows_before_admit,
                "drain shed must allocate no flow"
            );
            return;
        }
        if self.source_at_limit(src.ip()) {
            self.outputs
                .push_back(Output::Metric(MetricEvent::FlowShedSourceLimit));
            self.drop_datagram(DropReason::Shed);
            debug_assert_eq!(
                self.flows.len(),
                flows_before_admit,
                "per-source shed must allocate no flow"
            );
            return;
        }
        // At the cap, a flow that is not yet a conversation gives its slot to
        // the newcomer: one datagram per source address, which is all a
        // forged source can cheaply send, no longer holds a slot against new
        // clients for a whole idle timeout. When every flow is a conversation
        // the newcomer is shed, as it always was. The flow is only chosen
        // here: it keeps its slot until a backend is selected below, so a
        // cluster with nothing to serve the newcomer displaces nobody.
        let displaced = if self.flows.len() >= self.max_flows {
            let Some(victim) = self.displaceable_flow() else {
                self.outputs
                    .push_back(Output::Metric(MetricEvent::FlowShed));
                self.drop_datagram(DropReason::Shed);
                debug_assert_eq!(
                    self.flows.len(),
                    flows_before_admit,
                    "cap shed must allocate no flow"
                );
                return;
            };
            Some(victim)
        } else {
            None
        };

        // Admit. Pre-conditions (positive + negative space): we are on the admit
        // path, so there is room under the live cap or a flow chosen to make
        // it, AND the key is NOT already tracked (a tracked key would have
        // been served above without a new slot — a double-insert would orphan
        // the previous flow and leak a slab slot).
        debug_assert!(
            self.flows.len() < self.max_flows || displaced.is_some(),
            "admit path entered at the cap with no flow to displace"
        );
        debug_assert!(
            displaced.is_none() || self.flows.len() == self.max_flows,
            "a flow is displaced only when the table holds exactly the cap"
        );
        debug_assert!(
            !self.table.contains_key(&key),
            "admit path entered for a key already in the table (would orphan a flow)"
        );

        // Select the backend HERE, in the core, from the view the embedder
        // handed in with this datagram (#1340, Question 6). The affinity hash
        // is computed from a provisional flow so HRW / Maglev keep a client
        // pinned; it reads only `client` and `config`, neither of which the
        // backend can change.
        let key_hash = self.affinity_hash(&UdpFlow::new(
            src,
            self.cluster.clone(),
            String::new(),
            src,
            now,
        ));
        let Some((backend_id, backend_addr)) =
            backends.select(&self.cluster.cluster, Some(key_hash), now)
        else {
            // The cluster has nothing that can serve. Drop without allocating
            // a slab slot: there is no flow to park and nothing to abort.
            self.drop_datagram(DropReason::NoBackend);
            debug_assert_eq!(
                self.flows.len(),
                flows_before_admit,
                "a failed selection must allocate no flow"
            );
            return;
        };

        // The newcomer can be served: free its slot now. `remove_flow` queues
        // the displaced flow's `FlowEvicted` and `CloseFlow` BEFORE the
        // newcomer's `FlowCreated` and `OpenUpstream`. The order is load-
        // bearing: the slab hands the freed index to the newcomer, so the
        // shell must tear down the old flow of that id before it opens the
        // new one. The timer is not recomputed here: the admission below ends
        // in `forward_admission_datagram`, which reschedules over the table
        // the embedder will see.
        if let Some(victim) = displaced {
            debug_assert!(
                self.flows
                    .get(victim)
                    .is_some_and(|flow| !flow.is_conversation()),
                "the displaced flow must be live and not a conversation"
            );
            self.outputs
                .push_back(Output::Metric(MetricEvent::FlowDisplaced));
            let removed = self.remove_flow(victim, CloseReason::Displaced);
            debug_assert!(removed, "the flow chosen for displacement was not removed");
            debug_assert_eq!(
                self.flows.len() + 1,
                flows_before_admit,
                "a displacement must free exactly one slot"
            );
            debug_assert!(
                self.flows.len() < self.max_flows,
                "a displacement must leave room under the cap"
            );
        }
        // What the table holds before the newcomer's slot is taken.
        let flows_before_insert = self.flows.len();

        // Admit: one slab slot. The flow is `Established` from birth — its
        // backend was chosen a line ago — so there is no window in which it
        // exists without one, and no datagram to buffer against that window.
        let flow = UdpFlow::new(src, self.cluster.clone(), backend_id, backend_addr, now);
        let born_deadline = flow.idle_deadline;
        let flow_id = self.flows.insert(flow);
        self.table.insert(key, flow_id);
        // A flow is born with no reply behind it: not a conversation.
        self.displaceable += 1;
        let indexed = self.deadlines.insert((born_deadline, flow_id));
        debug_assert!(
            indexed,
            "FlowId {flow_id} was admitted while a deadline entry of that id was left behind"
        );
        let subnet = subnet_of(&self.cluster, src.ip());
        source_incr(&mut self.flows_per_ip, &self.cluster.cluster, src.ip());
        source_incr(&mut self.flows_per_subnet, &self.cluster.cluster, subnet);

        // Post (admission): exactly one slot was added and the key now maps to
        // it. Pairs the pre-conditions above (grew by exactly 1, not 0 or 2).
        debug_assert_eq!(
            self.flows.len(),
            flows_before_insert + 1,
            "admission must add exactly one flow"
        );
        debug_assert!(
            self.flows.len() <= self.max_flows,
            "admission must not take the table past the cap"
        );
        debug_assert_eq!(
            self.table.get(&key),
            Some(&flow_id),
            "admission must map the key to the new flow"
        );

        self.outputs
            .push_back(Output::Metric(MetricEvent::FlowCreated));
        // Ask the shell to open the connected upstream socket and register
        // `upstream_token -> flow` for NAT return demux. This is the returned
        // request the embedder fulfils — the shape `Output::SelectBackend` used
        // to have, except the decision it carries is now the core's.
        self.outputs.push_back(Output::OpenUpstream {
            flow: flow_id,
            backend: backend_addr,
        });

        // Forward the admission datagram immediately. It used to be buffered
        // until the shell resolved a backend; there is no such window now, so
        // it is a forward like any other and is counted as one.
        self.forward_admission_datagram(flow_id, dst, payload, backend_addr, now);
    }

    /// Send the datagram that caused a flow's admission, counting it as the
    /// forward it now is.
    ///
    /// Before selection moved into the core this datagram sat in a one-slot
    /// newest-wins buffer until `BackendResolved` arrived, and a second
    /// datagram in that window replaced it. The window is gone, so the buffer
    /// is too: every datagram of an opening burst is forwarded.
    fn forward_admission_datagram(
        &mut self,
        flow_id: FlowId,
        dst: SocketAddr,
        payload: &[u8],
        backend: SocketAddr,
        now: Instant,
    ) {
        let Some(flow) = self.flows.get_mut(flow_id) else {
            debug_assert!(false, "the flow was inserted one statement ago");
            return;
        };
        let mut out = payload.to_vec();
        // Today this refresh arms the deadline the admission armed a moment
        // ago (`UdpFlow::new` and `UdpFlow::on_client_datagram` both count
        // `front_timeout` from the same `now`), so the index has nothing to
        // move. The call stays so the index follows whichever of the two
        // changes first.
        let deadline_before = flow.idle_deadline;
        flow.on_client_datagram(now);
        move_deadline(
            &mut self.deadlines,
            flow_id,
            deadline_before,
            flow.idle_deadline,
        );
        if flow.take_proxy_protocol() {
            prepend_dgram_header(&mut out, flow.client, dst);
        }
        let teardown = flow.teardown_reason();
        self.outputs
            .push_back(Output::Metric(MetricEvent::DatagramIn(payload.len())));
        self.outputs.push_back(Output::SendToBackend(Transmit {
            dst: backend,
            segment_size: None,
            payload: out,
        }));
        if let Some(reason) = teardown {
            self.close_flow(flow_id, reason);
            return;
        }
        // `on_client_datagram` already refreshed the deadline + generation.
        self.reschedule();
    }

    fn forward_on_existing_flow(
        &mut self,
        flow_id: FlowId,
        dst: SocketAddr,
        payload: &[u8],
        now: Instant,
    ) {
        let Some(flow) = self.flows.get_mut(flow_id) else {
            // Table/slab desync should be impossible, but never panic on it.
            self.drop_datagram(DropReason::UnknownFlow);
            return;
        };

        match flow.phase {
            FlowPhase::Established => {
                let was_conversation = flow.is_conversation();
                let deadline_before = flow.idle_deadline;
                flow.on_client_datagram(now);
                move_deadline(
                    &mut self.deadlines,
                    flow_id,
                    deadline_before,
                    flow.idle_deadline,
                );
                // The one place a flow becomes a conversation, so the one
                // place it leaves the count of flows a full table may take.
                if !was_conversation && flow.is_conversation() {
                    debug_assert!(
                        self.displaceable > 0,
                        "a flow became a conversation while none was counted as not one"
                    );
                    self.displaceable = self.displaceable.saturating_sub(1);
                }
                let backend = flow
                    .backend_addr
                    .expect("Established flow always has a backend address");
                let mut out = payload.to_vec();
                if flow.take_proxy_protocol() {
                    prepend_dgram_header(&mut out, flow.client, dst);
                }
                let teardown = flow.teardown_reason();
                self.outputs
                    .push_back(Output::Metric(MetricEvent::DatagramIn(payload.len())));
                self.outputs.push_back(Output::SendToBackend(Transmit {
                    dst: backend,
                    segment_size: None,
                    payload: out,
                }));
                if let Some(reason) = teardown {
                    self.close_flow(flow_id, reason);
                } else {
                    self.reschedule();
                }
            }
            FlowPhase::Closing => {
                // Racing datagram against a teardown already decided: drop it.
                self.drop_datagram(DropReason::Shed);
            }
        }
    }

    fn on_backend_datagram(&mut self, flow_id: FlowId, payload: &[u8], now: Instant) {
        if payload.len() > self.max_rx_datagram_size {
            self.drop_datagram(DropReason::Truncated);
            return;
        }
        let Some(flow) = self.flows.get_mut(flow_id) else {
            self.drop_datagram(DropReason::UnknownFlow);
            return;
        };
        if flow.phase != FlowPhase::Established {
            self.drop_datagram(DropReason::UnknownFlow);
            return;
        }
        let deadline_before = flow.idle_deadline;
        flow.on_backend_datagram(now);
        move_deadline(
            &mut self.deadlines,
            flow_id,
            deadline_before,
            flow.idle_deadline,
        );
        let client = flow.client;
        let teardown = flow.teardown_reason();
        self.outputs
            .push_back(Output::Metric(MetricEvent::DatagramOut(payload.len())));
        self.outputs.push_back(Output::SendToClient(Transmit {
            dst: client,
            segment_size: None,
            payload: payload.to_vec(),
        }));
        if let Some(reason) = teardown {
            self.close_flow(flow_id, reason);
        } else {
            self.reschedule();
        }
    }

    fn on_config(&mut self, event: ConfigEvent, _now: Instant) {
        match event {
            ConfigEvent::SetCluster(cfg) => self.cluster = cfg,
            ConfigEvent::SetMaxFlows(n) => {
                self.max_flows = n;
                // Track the high-water mark: a `SetMaxFlows` may shrink the live
                // cap below `flows.len()` (documented), so the only durable cap
                // bound is the largest cap ever in force.
                #[cfg(debug_assertions)]
                {
                    self.max_flows_high_water = self.max_flows_high_water.max(n);
                }
            }
            ConfigEvent::SetMaxRxDatagramSize(n) => self.max_rx_datagram_size = n,
            ConfigEvent::Drain => self.draining = true,
        }
    }

    // ---- timers ------------------------------------------------------------

    /// Fire all flows whose idle deadline has elapsed at `now`. Deadline
    /// revalidation: a flow is selected, and re-checked before its close, by
    /// `idle_deadline <= now` alone. A flow that saw traffic since the expiry
    /// was armed has a later `idle_deadline`, so the stale expiry leaves it
    /// open; `UdpFlow::timer_gen` is not consulted.
    ///
    /// Called ONLY from a wheel expiry: the shell's single timer entry has just
    /// been delivered and consumed. `now` is therefore the wheel's tick date,
    /// not the deadline — `crate::timer` rounds a delay to the nearest tick, so
    /// with a 100 ms tick the entry arrives up to 50 ms EARLY on the tick grid
    /// (up to 99 ms off it; see `duration_to_tick`) and no flow need be due at
    /// all. Either way the shell now holds nothing, so
    /// `armed_deadline` is cleared on entry and `reschedule`
    /// re-emits `ArmTimer` even when the minimum deadline has not moved.
    /// Without that, an early expiry is a LOST WAKEUP: nothing is closed,
    /// nothing is re-armed, and the flow is never reaped until some other
    /// flow's deadline happens to change the minimum. This is the
    /// consume-then-reschedule rule, and its cost is one extra wheel wakeup per
    /// early-fired expiry.
    pub fn handle_timeout(&mut self, now: Instant) {
        // The wheel entry that brought us here is gone. Record that BEFORE any
        // `reschedule` — including the ones `close_flow` runs below — so a
        // recomputed deadline equal to the old one is still emitted as a fresh
        // `ArmTimer` instead of being memoized away.
        self.armed_deadline = None;

        // Collect due flow ids first to avoid borrowing the index while
        // mutating. The index is ordered by deadline, so the due flows are its
        // head and the walk stops at the first flow that is not due. They are
        // then closed in flow-id order, the order a pass over the slab gave:
        // the outputs of an expiry are the same as before the index existed,
        // the intermediate `ArmTimer`s of `close_flow` included.
        let mut due: Vec<(FlowId, Instant)> = self
            .deadlines
            .iter()
            .take_while(|(deadline, _)| *deadline <= now)
            .map(|&(deadline, id)| (id, deadline))
            .collect();
        due.sort_unstable();
        for (flow_id, indexed) in due {
            // Re-check under current state (a flow may have been closed by an
            // earlier iteration's teardown, though here ids are disjoint).
            if let Some(flow) = self.flows.get(flow_id)
                && flow.idle_deadline <= now
                && flow.phase != FlowPhase::Closing
            {
                self.close_flow(flow_id, CloseReason::Idle);
            } else {
                // The index named a flow that is gone or is not due: it has
                // left the slab behind, which `check_invariants` (6) forbids.
                // Never panic on it in release, and never keep the entry: it
                // would be the head of the index for ever, and `reschedule`
                // would arm a deadline already past on every expiry.
                debug_assert!(
                    false,
                    "deadline entry ({indexed:?}, FlowId {flow_id}) names no flow due at {now:?}"
                );
                self.deadlines.remove(&(indexed, flow_id));
            }
        }
        self.reschedule();

        // Strict-advance guard: after firing every flow due at `now`, the next
        // armed deadline (if any) MUST be strictly greater than `now`. A
        // deadline `<= now` would make the shell immediately re-fire and spin —
        // the canonical sans-io busy-loop bug. Deadline revalidation above plus
        // consume-then-reschedule are what uphold it.
        #[cfg(debug_assertions)]
        if let Some(next) = self.armed_deadline {
            debug_assert!(
                next > now,
                "UdpManager::poll_timeout must strictly advance past a firing: \
                 armed {next:?} <= fired_at {now:?} (busy-loop)"
            );
        }

        // Post: every flow due at `now` was reaped — no live flow may retain a
        // deadline `<= now`. Pair with the strict-advance guard above: that one
        // proves the next *armed* deadline advanced, this one proves no *flow*
        // was left behind due (a leak the armed-deadline check alone misses,
        // since min() over an empty set is None regardless of stragglers).
        #[cfg(debug_assertions)]
        for (id, flow) in self.flows.iter() {
            debug_assert!(
                flow.idle_deadline > now,
                "FlowId {id} still due after handle_timeout: deadline {:?} <= now {now:?}",
                flow.idle_deadline,
            );
        }
        self.debug_assert_invariants();
    }

    /// The next manager-wide deadline, or `None` if no flow is armed. After a
    /// [`Self::handle_timeout`] at deadline `d`, the value returned here is guaranteed
    /// `> d` (or `None`) — the strict-advance invariant `handle_timeout` asserts
    /// in debug builds, which is what stops the shell busy-looping.
    pub fn poll_timeout(&self) -> Option<Instant> {
        self.armed_deadline
    }

    /// Drain the next queued output, or `None` when the queue is empty.
    pub fn poll_output(&mut self) -> Option<Output> {
        let output = self.outputs.pop_front();
        if matches!(output, Some(Output::CloseFlow(_))) {
            self.last_close_reason = self.close_reasons.pop_front();
            debug_assert!(
                self.last_close_reason.is_some(),
                "a CloseFlow is queued with its reason"
            );
        }
        output
    }

    /// Why the flow of the last `Output::CloseFlow` that
    /// [`poll_output`](Self::poll_output) returned was closed. `None` before
    /// the first one.
    pub fn last_close_reason(&self) -> Option<CloseReason> {
        self.last_close_reason
    }

    // ---- internals ---------------------------------------------------------

    /// Recompute the earliest flow deadline and emit `ArmTimer` only when it
    /// differs from `armed_deadline`, so the shell re-arms its wheel exactly
    /// once per real change.
    ///
    /// The memoization is against what the SHELL currently holds, not against
    /// the previous minimum: [`handle_timeout`](Self::handle_timeout) clears
    /// `armed_deadline` on entry because the expiry consumed that wheel entry,
    /// so an unchanged minimum is re-emitted there rather than swallowed. A
    /// memoization against the minimum alone would be a lost wakeup on every
    /// expiry the wheel delivered early.
    ///
    /// The earliest deadline is the head of the deadline index, so this reads
    /// one entry however many flows the table holds. It runs after every
    /// forwarded datagram and every close: a pass over the slab here made
    /// each of them cost as much as the table was large.
    fn reschedule(&mut self) {
        let next = self.deadlines.first().map(|&(deadline, _)| deadline);
        if next != self.armed_deadline {
            self.armed_deadline = next;
            if let Some(deadline) = next {
                self.outputs.push_back(Output::ArmTimer(deadline));
            }
        }
    }

    /// Tear down a flow: remove it from the table + slab, emit `CloseFlow` and
    /// the eviction metric. Idempotent — a missing flow is a no-op (never an
    /// underflow). Re-arms the manager timer.
    fn close_flow(&mut self, flow_id: FlowId, reason: CloseReason) {
        if self.remove_flow(flow_id, reason) {
            self.reschedule();
        }
    }

    /// [`close_flow`](Self::close_flow) without the timer: remove the flow
    /// from the table + slab, emit the eviction metric and `CloseFlow`, and
    /// say whether a flow was removed. The caller owes one
    /// [`reschedule`](Self::reschedule) before it returns to the embedder.
    ///
    /// The split exists for the displacement in
    /// [`on_client_datagram`](Self::on_client_datagram): the admission that
    /// follows it reschedules once, over the table as the embedder will see
    /// it. Rescheduling here too could arm the shell's timer for a table that
    /// exists for three statements.
    fn remove_flow(&mut self, flow_id: FlowId, reason: CloseReason) -> bool {
        let Some(flow) = self.flows.get_mut(flow_id) else {
            return false;
        };
        if flow.phase == FlowPhase::Closing {
            return false;
        }
        flow.set_phase(FlowPhase::Closing);
        let key = FlowKey::from_src(flow.client);
        // Remove the table entry only if it still points at this flow; a
        // recreated flow under the same key must not be unmapped.
        if self.table.get(&key) == Some(&flow_id) {
            self.table.remove(&key);
        }
        let ip = flow.client.ip();
        let subnet = subnet_of(&flow.config, ip);
        let cluster = flow.config.cluster.clone();
        if !flow.is_conversation() {
            debug_assert!(
                self.displaceable > 0,
                "a flow that is not a conversation closes while none is counted"
            );
            self.displaceable = self.displaceable.saturating_sub(1);
        }
        let unindexed = self.deadlines.remove(&(flow.idle_deadline, flow_id));
        debug_assert!(
            unindexed,
            "closing FlowId {flow_id} had no deadline entry at its idle deadline"
        );
        source_decr(&mut self.flows_per_ip, &cluster, &ip);
        source_decr(&mut self.flows_per_subnet, &cluster, &subnet);
        self.flows.remove(flow_id);
        self.outputs
            .push_back(Output::Metric(MetricEvent::FlowEvicted));
        self.outputs.push_back(Output::CloseFlow(flow_id));
        self.close_reasons.push_back(reason);

        // Post: the slot is gone from the slab AND no table key still maps to it
        // (a stale table key would dangle — caught by check_invariants (1), but
        // assert it here too so the local failure points at remove_flow). Pair:
        // positive = removed from slab; negative = no key still references it.
        #[cfg(debug_assertions)]
        {
            debug_assert!(
                !self.flows.contains(flow_id),
                "remove_flow left FlowId {flow_id} in the slab"
            );
            debug_assert!(
                self.table.values().all(|&id| id != flow_id),
                "remove_flow left a table entry mapping to the removed FlowId {flow_id}"
            );
        }
        true
    }

    /// The flow that gives its slot to a new one when the table is full:
    /// among the flows that are not yet a conversation
    /// ([`UdpFlow::is_conversation`]), the one whose idle deadline is the
    /// nearest, which is the one the timer would have closed first. `None`
    /// when every flow is a conversation: those keep their slot, and the
    /// newcomer is shed.
    ///
    /// `None` too when the table holds MORE flows than the cap, which a
    /// `SetMaxFlows` that shrank it leaves behind: one slot freed would not
    /// bring the table back under the cap, and shrinking the cap sheds new
    /// flows without closing existing ones.
    ///
    /// Ties on the deadline go to the lowest [`FlowId`], so the choice
    /// depends on the table alone and a simulation replays it.
    ///
    /// Cost: nothing when no flow can be displaced (`displaceable` is the
    /// count of those that can), so a table of conversations sheds a newcomer
    /// as cheaply as a full table always did. Otherwise a search of the
    /// deadline index, whose order is the one asked for here, up to the first
    /// flow that is not a conversation: it looks at the conversations that
    /// time out before that flow, and at no other flow of the table.
    fn displaceable_flow(&self) -> Option<FlowId> {
        if self.flows.len() != self.max_flows || self.displaceable == 0 {
            return None;
        }
        let victim = self.deadlines.iter().map(|&(_, id)| id).find(|&id| {
            self.flows
                .get(id)
                .is_some_and(|flow| !flow.is_conversation())
        });
        // Pair: a victim is live, established and not a conversation, and no
        // victim means no such flow exists (the index names every flow). The
        // phase needs no filter: `remove_flow` removes a flow in the call that
        // marks it `Closing`, which `check_invariants` (4) holds.
        debug_assert!(
            victim.is_none_or(|id| self.flows.get(id).is_some_and(
                |flow| !flow.is_conversation() && flow.phase == FlowPhase::Established
            )),
            "the flow chosen for displacement must be live, established and not a conversation"
        );
        debug_assert!(
            victim.is_some(),
            "{} flows are counted as not a conversation and the search found none",
            self.displaceable
        );
        victim
    }

    /// Whether a new flow from `ip` would exceed the active cluster's
    /// per-source limits: `max_flows_per_ip` on the address itself, or
    /// `max_flows_per_subnet` on its masked subnet. `0` disables a limit, and
    /// the subnet key is only derived when that limit is set.
    fn source_at_limit(&self, ip: IpAddr) -> bool {
        let cfg = &self.cluster;
        if cfg.max_flows_per_ip > 0
            && source_count(&self.flows_per_ip, &cfg.cluster, &ip) as u64 >= cfg.max_flows_per_ip
        {
            return true;
        }
        cfg.max_flows_per_subnet > 0
            && source_count(&self.flows_per_subnet, &cfg.cluster, &subnet_of(cfg, ip)) as u64
                >= cfg.max_flows_per_subnet
    }

    /// Emit a drop: the by-reason metric event, which is what the shell counts,
    /// then the `Output::Drop` the shell ignores and the tests observe. Always
    /// both, so a consumer counts one of them and never both. Allocates nothing
    /// per the "silence is a virtue" posture.
    fn drop_datagram(&mut self, reason: DropReason) {
        // "Silence is a virtue": a drop allocates no flow and frees none — the
        // slab is untouched across the reject. Snapshot + pair-assert so a future
        // edit that accidentally mutates the slab on a drop path is caught loudly.
        // Not debug-gated: the `debug_assert_eq!` reads it in release too (only
        // execution is gated); dead there, dropped by the optimizer.
        let flows_before_drop = self.flows.len();
        self.outputs
            .push_back(Output::Metric(MetricEvent::DatagramDropped(reason)));
        self.outputs.push_back(Output::Drop(reason));
        debug_assert_eq!(
            self.flows.len(),
            flows_before_drop,
            "a drop must allocate nothing and free nothing (flows.len() unchanged)"
        );
    }

    /// Affinity hash for a flow: `hash(seed, affinity_key)`. The shell feeds
    /// this into HRW (`max hash`) / Maglev (`key % M`) / RR (ignores it).
    fn affinity_hash(&self, flow: &UdpFlow) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash_seed.hash(&mut hasher);
        if flow.config.affinity_with_port {
            flow.client.hash(&mut hasher);
        } else {
            flow.client.ip().hash(&mut hasher);
        }
        hasher.finish()
    }

    /// TigerStyle invariant sweep (TigerBeetle / FoundationDB style). A single
    /// full check of every structural invariant the manager must preserve,
    /// asserted at the END of every public mutating method via
    /// [`debug_assert_invariants`](Self::debug_assert_invariants). Compiled out
    /// entirely in release (`#[cfg(debug_assertions)]`); on in every test / e2e /
    /// fuzz / dev build. It must NEVER change runtime behavior — it only reads.
    ///
    /// The right place for the sweep is a *post-condition*: these public methods
    /// run to completion under the caller's lock, so the table/slab/timer state
    /// is fully reconciled by the time the method returns.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        use std::collections::HashSet;

        // (3) flow_count() is exactly the slab population.
        debug_assert_eq!(
            self.flow_count(),
            self.flows.len(),
            "flow_count() must equal flows.len()"
        );

        // (1) Table -> slab consistency + (2) table injectivity: every FlowId in
        // the table points at a live slab slot, and no two keys share a FlowId.
        let mut seen_ids: HashSet<FlowId> = HashSet::with_capacity(self.table.len());
        for (key, &id) in self.table.iter() {
            debug_assert!(
                self.flows.contains(id),
                "table key {key:?} maps to FlowId {id} absent from the slab (dangling key)"
            );
            debug_assert!(
                seen_ids.insert(id),
                "table injectivity violated: FlowId {id} is the target of two distinct FlowKeys"
            );
        }
        // Pair (negative space): a live flow that is reachable from the table is
        // mapped exactly once — there is never a live flow with two table keys.
        debug_assert!(
            seen_ids.len() <= self.flows.len(),
            "more distinct table targets than live flows"
        );

        // Per-flow invariants over the slab.
        let mut min_live_deadline: Option<Instant> = None;
        let mut live_count = 0usize;
        for (id, flow) in self.flows.iter() {
            // (4) No slab flow is Closing. close_flow sets Closing then removes
            // the slot in the same call, so a Closing flow must never persist.
            // Pair: positive space — every live flow is Awaiting or Established.
            debug_assert_ne!(
                flow.phase,
                FlowPhase::Closing,
                "FlowId {id} persists in the slab while Closing (close_flow must remove it)"
            );
            debug_assert_eq!(
                flow.phase,
                FlowPhase::Established,
                "FlowId {id} has an unexpected live phase"
            );

            // (5) A live flow always carries the backend it was admitted on.
            // The negative half of this pair — a phase that carried no address
            // — went with `AwaitingBackend`: selection now happens before the
            // flow exists, so there is no such state to assert about.
            debug_assert!(
                flow.backend_addr.is_some(),
                "live FlowId {id} has no backend address"
            );

            // (7) Counters within caps OR a teardown is due. A flow whose cap is
            // exhausted must report a teardown reason; an exhausted flow that
            // reports None would be an immortal flow (the cap silently lost).
            if flow.requests_exhausted() || flow.responses_exhausted() {
                debug_assert!(
                    flow.teardown_reason().is_some(),
                    "FlowId {id} exhausted a cap (req {}/{}, resp {}/{}) but reports no teardown",
                    flow.requests_seen,
                    flow.config.requests,
                    flow.responses_seen,
                    flow.config.responses,
                );
            } else {
                // Pair (negative): a flow within both caps must NOT report a
                // cap-driven teardown (idle teardown is handled by the timer,
                // not teardown_reason()).
                debug_assert!(
                    flow.teardown_reason().is_none(),
                    "FlowId {id} reports a teardown while within both caps"
                );
            }

            live_count += 1;
            min_live_deadline = Some(match min_live_deadline {
                Some(d) => d.min(flow.idle_deadline),
                None => flow.idle_deadline,
            });
        }

        // (8) Per-source counters are exact: recounting the slab gives both
        // maps back, key for key, with no zero entry left behind.
        let mut per_ip = SourceCounts::new();
        let mut per_subnet = SourceCounts::new();
        for (_, flow) in self.flows.iter() {
            let ip = flow.client.ip();
            source_incr(&mut per_ip, &flow.config.cluster, ip);
            source_incr(
                &mut per_subnet,
                &flow.config.cluster,
                subnet_of(&flow.config, ip),
            );
        }
        debug_assert_eq!(
            self.flows_per_ip, per_ip,
            "per-IP flow counts must match the live flows"
        );
        debug_assert_eq!(
            self.flows_per_subnet, per_subnet,
            "per-subnet flow counts must match the live flows"
        );

        // (9) The count of flows a full table may displace is exact: it is
        // the number of live flows that are not a conversation. Too high and
        // a table of conversations is scanned for nothing; too low and a full
        // table sheds a newcomer it had a slot for.
        let not_conversations = self
            .flows
            .iter()
            .filter(|(_, flow)| !flow.is_conversation())
            .count();
        debug_assert_eq!(
            self.displaceable, not_conversations,
            "the count of flows that are not a conversation must match the live flows"
        );
        debug_assert!(
            self.displaceable <= self.flows.len(),
            "more flows counted as not a conversation ({}) than live flows ({})",
            self.displaceable,
            self.flows.len(),
        );

        // The high-water cap bounds the live population at all times (the live
        // cap itself can be shrunk below flows.len() by SetMaxFlows, so we assert
        // against the largest cap ever in force, not max_flows).
        debug_assert!(
            self.flows.len() <= self.max_flows_high_water,
            "live flows {} exceed the high-water cap {}",
            self.flows.len(),
            self.max_flows_high_water,
        );

        // (6) Timer coherence: armed_deadline is Some IFF at least one (non-
        // Closing) live flow exists, and when Some it equals the minimum
        // idle_deadline over live flows. Closing flows are never in the slab
        // (invariant 4), so "live" == "slab" here.
        debug_assert_eq!(
            self.armed_deadline.is_some(),
            live_count > 0,
            "timer coherence: armed_deadline.is_some() ({}) must match having live flows ({})",
            self.armed_deadline.is_some(),
            live_count > 0,
        );
        if let Some(armed) = self.armed_deadline {
            debug_assert_eq!(
                Some(armed),
                min_live_deadline,
                "timer coherence: armed deadline {armed:?} must equal the minimum live idle deadline {min_live_deadline:?}"
            );
        }

        // (6, the index) The deadline index is the slab seen by deadline: one
        // entry per live flow, at that flow's idle deadline, and nothing else.
        // `reschedule` and `handle_timeout` read the index and never the slab,
        // so the minimum recomputed from the slab just above is an independent
        // check of the deadline they armed. Pair: every flow has its entry,
        // and the two sizes agree, so no entry names anything else.
        for (id, flow) in self.flows.iter() {
            debug_assert!(
                self.deadlines.contains(&(flow.idle_deadline, id)),
                "FlowId {id} has no deadline entry at its idle deadline {:?}",
                flow.idle_deadline,
            );
        }
        debug_assert_eq!(
            self.deadlines.len(),
            self.flows.len(),
            "the deadline index holds an entry that names no live flow"
        );

        // (10) Each flow announced as closed is announced with its reason.
        debug_assert_eq!(
            self.close_reasons.len(),
            self.outputs
                .iter()
                .filter(|output| matches!(output, Output::CloseFlow(_)))
                .count(),
            "each queued CloseFlow has one queued reason"
        );
    }

    /// Run the full [`check_invariants`](Self::check_invariants) sweep, but only
    /// in debug builds. A thin wrapper so call sites read as one line and so the
    /// whole sweep — and any read it performs — is dead-stripped in release.
    #[inline]
    fn debug_assert_invariants(&self) {
        #[cfg(debug_assertions)]
        self.check_invariants();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr},
        time::Duration,
    };

    use super::*;

    /// The backend set these tests select from.
    ///
    /// Selection moved into the core (#1340, Question 6), so a test that
    /// admits a flow has to supply one. Round-robin over whatever it holds;
    /// `none()` is the cluster-has-nothing case that makes admission fail,
    /// which is a live path because
    /// `BackendMap::backend_from_cluster_id_with_key` has three
    /// `NoBackendForCluster` returns.
    struct TestBackends {
        backends: Vec<(String, SocketAddr)>,
        next: usize,
    }

    impl TestBackends {
        /// One backend, which is what every test that is not about selection
        /// wants.
        fn one() -> Self {
            Self {
                backends: vec![("b1".to_owned(), backend_addr(1))],
                next: 0,
            }
        }

        /// A cluster with nothing that can serve.
        fn none() -> Self {
            Self {
                backends: Vec::new(),
                next: 0,
            }
        }
    }

    impl BackendSource for TestBackends {
        fn select(
            &mut self,
            _cluster: &str,
            _key: Option<u64>,
            _now: Instant,
        ) -> Option<(String, SocketAddr)> {
            if self.backends.is_empty() {
                return None;
            }
            let picked = self.backends[self.next % self.backends.len()].clone();
            self.next += 1;
            Some(picked)
        }
    }

    fn backend_addr(n: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, n)), 5353)
    }

    fn cluster(name: &str) -> ClusterConfig {
        ClusterConfig {
            cluster: name.into(),
            front_timeout: Duration::from_secs(30),
            back_timeout: Duration::from_secs(30),
            ..Default::default()
        }
    }

    fn client(n: u8, port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, n)), port)
    }

    /// The listener address every test datagram is sent to: the address the
    /// client contacted, which the PPv2 header must name as its destination.
    /// Distinct from every `client` and every test backend on purpose.
    fn listener() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 53)
    }

    /// Drain all outputs into a Vec for assertions.
    fn drain(mgr: &mut UdpManager) -> Vec<Output> {
        let mut out = Vec::new();
        while let Some(o) = mgr.poll_output() {
            out.push(o);
        }
        out
    }

    /// The flows closed by the queued outputs, each with its reason, in order.
    fn closed(mgr: &mut UdpManager) -> Vec<(FlowId, Option<CloseReason>)> {
        let mut closed = Vec::new();
        while let Some(output) = mgr.poll_output() {
            if let Output::CloseFlow(flow) = output {
                closed.push((flow, mgr.last_close_reason()));
            }
        }
        closed
    }

    /// Each way a flow can end is named when its `CloseFlow` is handed out,
    /// and two flows closed by one input keep their own reasons.
    ///
    /// To SEE THIS RED: in `poll_output`, take the last of `close_reasons`
    /// instead of the first, or give `remove_flow` a constant reason.
    #[test]
    fn each_closed_flow_is_handed_out_with_its_reason() {
        let now = Instant::now();
        let datagram = |mgr: &mut UdpManager, port: u16| {
            mgr.handle_input(
                ManagerInput::ClientDatagram {
                    src: client(1, port),
                    dst: listener(),
                    payload: b"query",
                    backends: &mut TestBackends::one(),
                },
                now,
            );
        };
        let manager = |cfg: ClusterConfig, max_flows| UdpManager::new(cfg, max_flows, 65535, 7);

        let mut mgr = manager(cluster("dns"), 2);
        assert_eq!(mgr.last_close_reason(), None);
        datagram(&mut mgr, 1000);
        mgr.handle_timeout(now + Duration::from_secs(3600));
        assert_eq!(closed(&mut mgr), [(0, Some(CloseReason::Idle))]);

        let mut mgr = manager(
            ClusterConfig {
                responses: 1,
                ..cluster("dns")
            },
            2,
        );
        datagram(&mut mgr, 1000);
        mgr.handle_input(
            ManagerInput::BackendDatagram {
                flow: 0,
                payload: b"reply",
            },
            now,
        );
        assert_eq!(closed(&mut mgr), [(0, Some(CloseReason::ResponsesReached))]);

        let mut mgr = manager(
            ClusterConfig {
                requests: 1,
                ..cluster("dns")
            },
            2,
        );
        datagram(&mut mgr, 1000);
        assert_eq!(closed(&mut mgr), [(0, Some(CloseReason::RequestsReached))]);

        // One full table: two flows displaced, then an abort and a drain. All
        // of it is queued before the first output is polled.
        let mut mgr = manager(cluster("dns"), 2);
        for port in 1000..1004 {
            datagram(&mut mgr, port);
        }
        mgr.abort_flow(1, now, CloseReason::Aborted);
        mgr.close_all(now);
        assert_eq!(
            closed(&mut mgr),
            [
                (0, Some(CloseReason::Displaced)),
                (0, Some(CloseReason::Displaced)),
                (1, Some(CloseReason::Aborted)),
                (0, Some(CloseReason::Drain)),
            ]
        );
    }

    /// An embedder that never asks why a flow closed does not make the
    /// manager keep the reasons.
    #[test]
    fn the_reasons_leave_with_the_outputs_when_nobody_reads_them() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let now = Instant::now();
        for port in 1000..1010 {
            mgr.handle_input(
                ManagerInput::ClientDatagram {
                    src: client(1, port),
                    dst: listener(),
                    payload: b"query",
                    backends: &mut TestBackends::one(),
                },
                now,
            );
        }
        mgr.close_all(now);
        assert_eq!(mgr.close_reasons.len(), 10);
        drain(&mut mgr);
        assert!(mgr.close_reasons.is_empty());
    }

    #[test]
    fn unknown_datagram_allocates_nothing_when_no_cluster() {
        let mut mgr = UdpManager::new(ClusterConfig::default(), 16, 65535, 0xABCD);
        let now = Instant::now();
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src: client(1, 1000),
                dst: listener(),
                payload: b"hi",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        assert_eq!(mgr.flow_count(), 0);
        let outs = drain(&mut mgr);
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::Drop(DropReason::NoBackend)))
        );
        assert!(
            !outs
                .iter()
                .any(|o| matches!(o, Output::OpenUpstream { .. }))
        );
    }

    #[test]
    fn empty_datagram_is_invalid() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 1);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src: client(1, 1000),
                dst: listener(),
                payload: b"",
                backends: &mut TestBackends::one(),
            },
            Instant::now(),
        );
        assert_eq!(mgr.flow_count(), 0);
        let outs = drain(&mut mgr);
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::Drop(DropReason::Invalid)))
        );
    }

    #[test]
    fn truncated_datagram_dropped_before_admission() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 4, 1);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src: client(1, 1000),
                dst: listener(),
                payload: b"toolong",
                backends: &mut TestBackends::one(),
            },
            Instant::now(),
        );
        assert_eq!(mgr.flow_count(), 0);
        let outs = drain(&mut mgr);
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::Drop(DropReason::Truncated)))
        );
    }

    /// A new flow opens an upstream and forwards its admission datagram, in
    /// one call.
    ///
    /// Retargeted from `new_flow_requests_backend_then_forwards_buffered_datagram`.
    /// That name described a two-step: the core asked the shell to choose a
    /// backend, buffered the datagram, and flushed it when the shell replied.
    /// Selection is the core's now, so there is no window and nothing to
    /// buffer — the datagram is forwarded on the way in.
    ///
    /// Its "no SendToBackend yet, backend not resolved" assertion is the one
    /// casualty: there is no *yet*. Its partner — that the datagram does reach
    /// the backend, intact and at the right address — survives and is below.
    #[test]
    fn a_new_flow_opens_an_upstream_and_forwards_its_admission_datagram() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let now = Instant::now();
        let src = client(1, 1000);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"query",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        assert_eq!(mgr.flow_count(), 1);
        let outs = drain(&mut mgr);
        let opened = outs
            .iter()
            .find_map(|o| match o {
                Output::OpenUpstream { flow, backend } => Some((*flow, *backend)),
                _ => None,
            })
            .expect("admission must ask the shell to open an upstream");
        assert_eq!(
            opened.1,
            backend_addr(1),
            "the upstream must be opened to the backend the core selected"
        );
        let sent = outs
            .iter()
            .find_map(|o| match o {
                Output::SendToBackend(t) => Some(t.clone()),
                _ => None,
            })
            .expect("the admission datagram must be forwarded in the same call");
        assert_eq!(sent.dst, backend_addr(1));
        assert_eq!(sent.payload, b"query");
    }

    /// A backend source that records the affinity key of every selection, so a
    /// test can check which client key reached the load balancer.
    struct KeyRecordingBackends {
        keys: Vec<Option<u64>>,
    }

    impl BackendSource for KeyRecordingBackends {
        fn select(
            &mut self,
            _cluster: &str,
            key: Option<u64>,
            _now: Instant,
        ) -> Option<(String, SocketAddr)> {
            self.keys.push(key);
            Some(("b1".to_owned(), backend_addr(1)))
        }
    }

    /// Two client sockets on one source IP are two flows even under the
    /// default `SOURCE_IP` affinity (#1732). The affinity key only feeds
    /// backend selection: both flows present the same key to the load
    /// balancer, so a hash LB pins them to one backend, but each flow keeps its
    /// own upstream socket and each backend reply goes back to the client that
    /// flow belongs to, not to whichever socket of that IP spoke first.
    #[test]
    fn same_ip_clients_get_distinct_flows_and_their_own_replies() {
        let cfg = cluster("udp");
        assert!(!cfg.affinity_with_port, "the default affinity is SOURCE_IP");
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        let mut backends = KeyRecordingBackends { keys: Vec::new() };
        let a = client(1, 50376);
        let b = client(1, 50644);

        let mut flows = Vec::new();
        for src in [a, b] {
            mgr.handle_input(
                ManagerInput::ClientDatagram {
                    src,
                    dst: listener(),
                    payload: b"hi",
                    backends: &mut backends,
                },
                now,
            );
            let opened = drain(&mut mgr)
                .into_iter()
                .find_map(|o| match o {
                    Output::OpenUpstream { flow, .. } => Some(flow),
                    _ => None,
                })
                .expect("each client socket must open its own upstream");
            flows.push(opened);
        }
        assert_eq!(mgr.flow_count(), 2, "one flow per client source address");
        assert_ne!(flows[0], flows[1]);
        assert_eq!(backends.keys.len(), 2);
        assert_eq!(
            backends.keys[0], backends.keys[1],
            "SOURCE_IP affinity must present one key for every port of an IP"
        );

        for (flow, src) in [(flows[1], b), (flows[0], a)] {
            mgr.handle_input(
                ManagerInput::BackendDatagram {
                    flow,
                    payload: b"reply",
                },
                now,
            );
            let dst = drain(&mut mgr)
                .into_iter()
                .find_map(|o| match o {
                    Output::SendToClient(t) => Some(t.dst),
                    _ => None,
                })
                .expect("a backend reply must be returned");
            assert_eq!(dst, src, "the reply must go to the flow's own client");
        }
    }

    #[test]
    fn tracked_flow_reuses_backend() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let now = Instant::now();
        let src = client(1, 1000);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q1",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        let _select_flow = drain(&mut mgr)
            .into_iter()
            .find_map(|o| match o {
                Output::OpenUpstream { flow, .. } => Some(flow),
                _ => None,
            })
            .unwrap();
        drain(&mut mgr);

        // Second datagram from same source: no new selection, direct send.
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q2",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        assert_eq!(mgr.flow_count(), 1);
        let outs = drain(&mut mgr);
        assert!(
            !outs
                .iter()
                .any(|o| matches!(o, Output::OpenUpstream { .. }))
        );
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::SendToBackend(t) if t.payload == b"q2"))
        );
    }

    #[test]
    fn responses_one_closes_flow_after_single_reply() {
        let mut cfg = cluster("dns");
        cfg.responses = 1;
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        let src = client(1, 1000);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        let flow = drain(&mut mgr)
            .into_iter()
            .find_map(|o| match o {
                Output::OpenUpstream { flow, .. } => Some(flow),
                _ => None,
            })
            .unwrap();
        drain(&mut mgr);

        // Single backend reply closes the flow.
        mgr.handle_input(
            ManagerInput::BackendDatagram {
                flow,
                payload: b"answer",
            },
            now,
        );
        let outs = drain(&mut mgr);
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::SendToClient(t) if t.payload == b"answer"))
        );
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::CloseFlow(f) if *f == flow))
        );
        assert_eq!(mgr.flow_count(), 0);
    }

    #[test]
    fn requests_cap_closes_flow() {
        let mut cfg = cluster("syslog");
        cfg.requests = 2;
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        let src = client(1, 1000);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"1",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        let _flow = drain(&mut mgr)
            .into_iter()
            .find_map(|o| match o {
                Output::OpenUpstream { flow, .. } => Some(flow),
                _ => None,
            })
            .unwrap();
        drain(&mut mgr);
        // requests_seen is now 1 (the admission datagram). Second hits the cap.
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"2",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        let outs = drain(&mut mgr);
        assert!(outs.iter().any(|o| matches!(o, Output::CloseFlow(_))));
        assert_eq!(mgr.flow_count(), 0);
    }

    /// The flow `outs` admitted: the one whose upstream it asks to open.
    fn admitted(outs: &[Output]) -> Option<FlowId> {
        outs.iter().find_map(|o| match o {
            Output::OpenUpstream { flow, .. } => Some(*flow),
            _ => None,
        })
    }

    /// Return one backend reply on `flow`.
    fn reply_on(mgr: &mut UdpManager, flow: FlowId, now: Instant) -> Vec<Output> {
        mgr.handle_input(
            ManagerInput::BackendDatagram {
                flow,
                payload: b"r",
            },
            now,
        );
        drain(mgr)
    }

    /// Admit a flow from `src` and take it through request, reply, request:
    /// a conversation, which a full table never displaces.
    fn converse_from(mgr: &mut UdpManager, src: SocketAddr, now: Instant) -> FlowId {
        let flow = admitted(&send_from(mgr, src, now)).expect("the flow must be admitted");
        reply_on(mgr, flow, now);
        send_from(mgr, src, now);
        assert!(
            mgr.flow(flow).is_some_and(UdpFlow::is_conversation),
            "request, reply, request makes a conversation"
        );
        flow
    }

    fn has(outs: &[Output], wanted: &Output) -> bool {
        outs.iter().any(|o| o == wanted)
    }

    fn position(outs: &[Output], wanted: &Output) -> Option<usize> {
        outs.iter().position(|o| o == wanted)
    }

    /// A full table in which every flow is a conversation sheds the new
    /// flow and touches none of the existing ones: the posture `max_flows`
    /// always had, kept for the flows that are worth protecting.
    ///
    /// To SEE THIS RED: make `UdpFlow::is_conversation` return `false`. The
    /// conversation is displaced and the newcomer admitted.
    #[test]
    fn a_full_table_of_conversations_sheds_the_new_flow() {
        let mut mgr = UdpManager::new(cluster("game"), 2, 65535, 7);
        let now = Instant::now();
        let first = converse_from(&mut mgr, client(1, 1000), now);
        let second = converse_from(&mut mgr, client(2, 1000), now);
        assert_eq!(mgr.flow_count(), 2);

        let outs = send_from(&mut mgr, client(3, 1000), now + Duration::from_secs(1));
        assert!(has(&outs, &Output::Metric(MetricEvent::FlowShed)));
        assert!(has(&outs, &Output::Drop(DropReason::Shed)));
        assert!(
            !has(&outs, &Output::Metric(MetricEvent::FlowDisplaced)),
            "a conversation is never displaced: {outs:?}"
        );
        assert!(
            !outs.iter().any(|o| matches!(
                o,
                Output::CloseFlow(_)
                    | Output::OpenUpstream { .. }
                    | Output::Metric(MetricEvent::FlowEvicted | MetricEvent::FlowCreated)
            )),
            "a shed opens and closes nothing: {outs:?}"
        );
        assert_eq!(mgr.flow_count(), 2);
        assert!(mgr.flow(first).is_some() && mgr.flow(second).is_some());
    }

    /// A full table gives the new flow the slot of a flow that is not yet a
    /// conversation: a datagram the backend never answered, or a request and
    /// its answer with nothing after. One datagram per source address, which
    /// is all a forged source can cheaply send, no longer shuts new clients
    /// out for a whole idle timeout. The conversation keeps its slot
    /// throughout.
    ///
    /// The displaced flow is announced BEFORE the new one: the slab hands
    /// the freed index to the newcomer, so the shell must see `CloseFlow` of
    /// that id before `OpenUpstream` of the same id.
    ///
    /// To SEE THIS RED: make `UdpManager::displaceable_flow` return `None`
    /// (every newcomer is shed, as before this change), or queue the
    /// `close_flow` of the displaced flow after the newcomer's `OpenUpstream`.
    #[test]
    fn a_full_table_gives_a_new_flow_the_slot_of_a_flow_that_is_not_a_conversation() {
        let mut mgr = UdpManager::new(cluster("dns"), 3, 65535, 7);
        let t0 = Instant::now();
        let conversation = converse_from(&mut mgr, client(1, 1000), t0);
        // Never answered. Idle deadline: t0 + 30 s.
        let unanswered =
            admitted(&send_from(&mut mgr, client(2, 1000), t0)).expect("admitted under the cap");
        // Answered once, and the client never came back. Its reply pushed
        // its idle deadline to t0 + 31 s.
        let answered =
            admitted(&send_from(&mut mgr, client(3, 1000), t0)).expect("admitted under the cap");
        reply_on(&mut mgr, answered, t0 + Duration::from_secs(1));
        assert_eq!(mgr.flow_count(), 3);
        assert!(!mgr.flow(unanswered).expect("live").is_conversation());
        assert!(!mgr.flow(answered).expect("live").is_conversation());

        // First newcomer: takes the slot of the flow nearest its deadline.
        let outs = send_from(&mut mgr, client(4, 1000), t0 + Duration::from_secs(2));
        let newcomer = admitted(&outs).expect("the newcomer must be admitted");
        let displaced_at = position(&outs, &Output::Metric(MetricEvent::FlowDisplaced))
            .expect("the displacement is counted");
        let evicted_at = position(&outs, &Output::Metric(MetricEvent::FlowEvicted))
            .expect("the displaced flow is evicted");
        let closed_at =
            position(&outs, &Output::CloseFlow(unanswered)).expect("the unanswered flow closes");
        let created_at = position(&outs, &Output::Metric(MetricEvent::FlowCreated))
            .expect("the newcomer is created");
        let opened_at = outs
            .iter()
            .position(|o| matches!(o, Output::OpenUpstream { .. }))
            .expect("the newcomer's upstream opens");
        assert!(
            displaced_at < evicted_at && evicted_at < closed_at,
            "FlowDisplaced, FlowEvicted, CloseFlow, in that order: {outs:?}"
        );
        assert!(
            closed_at < created_at && created_at < opened_at,
            "the displaced flow closes before the newcomer opens: {outs:?}"
        );
        assert!(
            !has(&outs, &Output::Metric(MetricEvent::FlowShed))
                && !outs.iter().any(|o| matches!(o, Output::Drop(_))),
            "the newcomer is served, not shed: {outs:?}"
        );
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::SendToBackend(t) if t.payload == b"q")),
            "the newcomer's datagram is forwarded: {outs:?}"
        );
        assert_eq!(
            outs.iter()
                .filter(|o| matches!(o, Output::CloseFlow(_)))
                .count(),
            1,
            "one newcomer displaces one flow: {outs:?}"
        );
        assert_eq!(mgr.flow_count(), 3, "one out, one in");
        // The slab reuses the freed index: this is why the order above is
        // load-bearing for the shell.
        assert_eq!(newcomer, unanswered);
        assert_eq!(
            mgr.flow(newcomer).map(|flow| flow.client),
            Some(client(4, 1000)),
            "the slot now belongs to the newcomer"
        );

        // Second newcomer: the answered flow (deadline t0 + 31 s) goes before
        // the first newcomer (t0 + 32 s). The conversation is not a candidate.
        let outs = send_from(&mut mgr, client(5, 1000), t0 + Duration::from_secs(3));
        assert!(has(&outs, &Output::CloseFlow(answered)), "{outs:?}");
        assert!(has(&outs, &Output::Metric(MetricEvent::FlowDisplaced)));
        assert_eq!(mgr.flow_count(), 3);
        assert_eq!(
            mgr.flow(conversation).map(|flow| flow.client),
            Some(client(1, 1000)),
            "the conversation kept its slot"
        );

        // The displaced client is not banned: its next datagram is a new
        // flow like any other, which takes the oldest non-conversation slot.
        let outs = send_from(&mut mgr, client(2, 1000), t0 + Duration::from_secs(4));
        assert!(admitted(&outs).is_some(), "{outs:?}");
        assert_eq!(mgr.flow_count(), 3);
        assert_eq!(
            mgr.flow(conversation).map(|flow| flow.client),
            Some(client(1, 1000))
        );
    }

    /// Among the flows that are not a conversation, the one displaced is the
    /// one nearest its idle deadline, the flow the timer would have closed
    /// first: a flow that just carried a datagram, in either direction,
    /// outlives one that has been silent. Equal deadlines go to the lowest
    /// flow id, so the choice depends on the table alone.
    ///
    /// To SEE THIS RED: in `UdpManager::displaceable_flow`, search the index
    /// from its end (`self.deadlines.iter().rev()`).
    #[test]
    fn the_flow_displaced_is_the_one_nearest_its_idle_deadline() {
        let mut mgr = UdpManager::new(cluster("syslog"), 3, 65535, 7);
        let t0 = Instant::now();
        let silent = admitted(&send_from(&mut mgr, client(1, 1000), t0)).expect("admitted");
        let busy = admitted(&send_from(&mut mgr, client(2, 1000), t0)).expect("admitted");
        let streamed = admitted(&send_from(&mut mgr, client(3, 1000), t0)).expect("admitted");
        // `busy` keeps sending and is never answered (a one-way protocol);
        // `streamed` spoke once and the backend keeps answering. Neither is
        // a conversation, both are fresher than `silent`.
        send_from(&mut mgr, client(2, 1000), t0 + Duration::from_secs(5));
        reply_on(&mut mgr, streamed, t0 + Duration::from_secs(6));
        assert!(
            [silent, busy, streamed]
                .iter()
                .all(|&flow| !mgr.flow(flow).expect("live").is_conversation())
        );

        let at = t0 + Duration::from_secs(7);
        let outs = send_from(&mut mgr, client(4, 1000), at);
        assert!(has(&outs, &Output::CloseFlow(silent)), "{outs:?}");
        // Deadlines now: busy t0+35, streamed t0+36, the newcomer t0+37.
        let outs = send_from(&mut mgr, client(5, 1000), at);
        assert!(has(&outs, &Output::CloseFlow(busy)), "{outs:?}");
        let outs = send_from(&mut mgr, client(6, 1000), at);
        assert!(has(&outs, &Output::CloseFlow(streamed)), "{outs:?}");

        // Three flows admitted at the same instant: the same deadline. The
        // lowest id goes first.
        let lowest = (0..3)
            .filter(|&id| mgr.flow(id).is_some())
            .min()
            .expect("three live flows");
        let outs = send_from(&mut mgr, client(7, 1000), at);
        assert!(has(&outs, &Output::CloseFlow(lowest)), "{outs:?}");
    }

    /// A displacement leaves the manager's timer on the next flow to expire,
    /// and arms it once. The displaced flow is the one nearest its deadline,
    /// so it is the one the timer was armed for: a timer left where it was
    /// would name a flow that no longer exists. `UdpManager::remove_flow`
    /// does not recompute the minimum, so the `reschedule` that ends the
    /// admission is the one that must.
    ///
    /// To SEE THIS RED: in `UdpManager::forward_admission_datagram`, drop the
    /// final `self.reschedule()`.
    #[test]
    fn a_displacement_leaves_the_timer_on_the_next_flow_to_expire() {
        let mut mgr = UdpManager::new(cluster("syslog"), 2, 65535, 7);
        let t0 = Instant::now();
        let silent = admitted(&send_from(&mut mgr, client(1, 1000), t0)).expect("admitted");
        let busy = admitted(&send_from(&mut mgr, client(2, 1000), t0)).expect("admitted");
        send_from(&mut mgr, client(2, 1000), t0 + Duration::from_secs(5));
        let silent_deadline = mgr.flow(silent).expect("live").idle_deadline;
        let busy_deadline = mgr.flow(busy).expect("live").idle_deadline;
        assert!(silent_deadline < busy_deadline);
        assert_eq!(
            mgr.poll_timeout(),
            Some(silent_deadline),
            "the timer is armed for the flow nearest its deadline"
        );

        let outs = send_from(&mut mgr, client(3, 1000), t0 + Duration::from_secs(7));
        assert!(has(&outs, &Output::CloseFlow(silent)), "{outs:?}");
        assert_eq!(
            mgr.poll_timeout(),
            Some(busy_deadline),
            "the timer must follow the table, not the flow that left it"
        );
        let armed: Vec<Instant> = outs
            .iter()
            .filter_map(|out| match out {
                Output::ArmTimer(deadline) => Some(*deadline),
                _ => None,
            })
            .collect();
        assert_eq!(
            armed,
            vec![busy_deadline],
            "one ArmTimer, for the flow that expires next: {outs:?}"
        );
    }

    /// A newcomer no backend can serve displaces nobody: the flow chosen at
    /// the cap keeps its slot until a backend is selected. Otherwise a
    /// cluster whose backends are all down would have every stray datagram
    /// close a live flow and admit nothing in exchange.
    ///
    /// To SEE THIS RED: in `UdpManager::on_client_datagram`, close the chosen
    /// flow before `backends.select` instead of after.
    #[test]
    fn a_newcomer_no_backend_can_serve_displaces_nobody() {
        let mut mgr = UdpManager::new(cluster("dns"), 1, 65535, 7);
        let now = Instant::now();
        let resident =
            admitted(&send_from(&mut mgr, client(1, 1000), now)).expect("admitted under the cap");

        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src: client(2, 1000),
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::none(),
            },
            now,
        );
        let outs = drain(&mut mgr);
        assert!(has(&outs, &Output::Drop(DropReason::NoBackend)), "{outs:?}");
        assert!(
            !outs.iter().any(|o| matches!(
                o,
                Output::CloseFlow(_)
                    | Output::Metric(MetricEvent::FlowDisplaced | MetricEvent::FlowEvicted)
            )),
            "nothing is displaced for a newcomer that is not admitted: {outs:?}"
        );
        assert_eq!(mgr.flow_count(), 1);
        assert_eq!(
            mgr.flow(resident).map(|flow| flow.client),
            Some(client(1, 1000))
        );
    }

    /// Shrinking the cap below the number of live flows sheds new flows and
    /// closes none, as `ConfigEvent::SetMaxFlows` documents: no flow is
    /// displaced while the table holds more than the cap, because one slot
    /// freed would not bring it back under. Once the table is back AT the
    /// cap, displacement resumes.
    ///
    /// To SEE THIS RED: in `UdpManager::displaceable_flow`, drop the
    /// `self.flows.len() != self.max_flows` guard. The debug assertion that a
    /// displacement leaves room under the cap fires in the admission path.
    #[test]
    fn no_flow_is_displaced_while_the_table_is_over_a_shrunk_cap() {
        let mut mgr = UdpManager::new(cluster("dns"), 3, 65535, 7);
        let now = Instant::now();
        let flows: Vec<FlowId> = (1..=3)
            .map(|n| admitted(&send_from(&mut mgr, client(n, 1000), now)).expect("admitted"))
            .collect();
        mgr.handle_input(ManagerInput::Config(ConfigEvent::SetMaxFlows(2)), now);
        drain(&mut mgr);

        let outs = send_from(&mut mgr, client(9, 1000), now);
        assert!(
            has(&outs, &Output::Metric(MetricEvent::FlowShed)),
            "{outs:?}"
        );
        assert!(!has(&outs, &Output::Metric(MetricEvent::FlowDisplaced)));
        assert_eq!(mgr.flow_count(), 3, "a shrunk cap closes no existing flow");

        // One flow ends by itself: the table holds exactly the cap again.
        mgr.abort_flow(flows[0], now, CloseReason::Aborted);
        drain(&mut mgr);
        assert_eq!(mgr.flow_count(), 2);
        let outs = send_from(&mut mgr, client(9, 1000), now);
        assert!(
            has(&outs, &Output::Metric(MetricEvent::FlowDisplaced)),
            "{outs:?}"
        );
        assert!(admitted(&outs).is_some());
        assert_eq!(mgr.flow_count(), 2);
    }

    /// The two refusals that come before the cap still refuse at the cap,
    /// and displace nothing: a draining listener admits no flow, and a
    /// source at its `max_flows_per_ip` gets no slot by pushing another
    /// client's flow out.
    ///
    /// To SEE THIS RED: in `UdpManager::on_client_datagram`, move the cap
    /// block above the `source_at_limit` test. The second address's flow is
    /// displaced for a source that is over its own limit.
    #[test]
    fn a_source_at_its_limit_or_a_draining_listener_displaces_nothing() {
        let limited = ClusterConfig {
            max_flows_per_ip: 1,
            ..cluster("dns")
        };
        let mut mgr = UdpManager::new(limited, 2, 65535, 7);
        let now = Instant::now();
        send_from(&mut mgr, client(1, 1000), now);
        let other = admitted(&send_from(&mut mgr, client(2, 1000), now)).expect("admitted");
        assert_eq!(mgr.flow_count(), 2);

        // A second port of the first address: over its per-IP limit.
        let outs = send_from(&mut mgr, client(1, 2000), now);
        assert!(source_shed(&outs), "{outs:?}");
        assert!(!has(&outs, &Output::Metric(MetricEvent::FlowDisplaced)));
        assert!(!has(&outs, &Output::CloseFlow(other)), "{outs:?}");
        assert_eq!(mgr.flow_count(), 2);

        mgr.handle_input(ManagerInput::Config(ConfigEvent::Drain), now);
        drain(&mut mgr);
        let outs = send_from(&mut mgr, client(3, 1000), now);
        assert!(has(&outs, &Output::Drop(DropReason::Shed)), "{outs:?}");
        assert!(
            !outs.iter().any(|o| matches!(
                o,
                Output::CloseFlow(_) | Output::Metric(MetricEvent::FlowDisplaced)
            )),
            "a draining listener displaces nothing: {outs:?}"
        );
        assert_eq!(mgr.flow_count(), 2);
    }

    /// The scenario of the audit: one datagram from each of many source
    /// addresses fills the table, and a client that arrives afterwards is
    /// served at once instead of waiting out the idle timeout. It is served
    /// whether or not the backend answered those datagrams, and a client that
    /// was already in a conversation is untouched by the whole episode.
    ///
    /// To SEE THIS RED: make `UdpManager::displaceable_flow` return `None`.
    #[test]
    fn one_datagram_per_source_no_longer_locks_new_clients_out() {
        const CAP: usize = 64;
        for backend_answers in [false, true] {
            let mut mgr = UdpManager::new(cluster("dns"), CAP, 65535, 7);
            let t0 = Instant::now();
            let resident = converse_from(&mut mgr, client(200, 4000), t0);
            // Twice the cap of single-datagram sources, each answered or not.
            for n in 0..(2 * CAP as u16) {
                let outs = send_from(&mut mgr, client(9, 10_000 + n), t0);
                if backend_answers && let Some(flow) = admitted(&outs) {
                    reply_on(&mut mgr, flow, t0);
                }
            }
            assert_eq!(mgr.flow_count(), CAP, "the table is full");

            // Well inside the 30 s idle timeout of every flow above.
            let later = t0 + Duration::from_secs(1);
            let outs = send_from(&mut mgr, client(201, 5000), later);
            let flow = admitted(&outs);
            assert!(
                flow.is_some(),
                "answers={backend_answers}: a new client is served from a full table: {outs:?}"
            );
            assert!(
                outs.iter()
                    .any(|o| matches!(o, Output::SendToBackend(t) if t.payload == b"q")),
                "answers={backend_answers}: its datagram reaches the backend: {outs:?}"
            );
            let outs = reply_on(&mut mgr, flow.expect("checked above"), later);
            assert!(
                outs.iter()
                    .any(|o| matches!(o, Output::SendToClient(t) if t.dst == client(201, 5000))),
                "answers={backend_answers}: and the answer reaches it: {outs:?}"
            );
            assert_eq!(
                mgr.flow(resident).map(|flow| flow.client),
                Some(client(200, 4000)),
                "answers={backend_answers}: the conversation kept its slot"
            );
            assert_eq!(mgr.flow_count(), CAP);
        }
    }

    /// Feed one client datagram and return the outputs it produced.
    fn send_from(mgr: &mut UdpManager, src: SocketAddr, now: Instant) -> Vec<Output> {
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        drain(mgr)
    }

    /// Whether `outs` is a per-source shed: the source-limit metric and a
    /// `Shed` drop, and no upstream opened.
    fn source_shed(outs: &[Output]) -> bool {
        outs.iter()
            .any(|o| matches!(o, Output::Metric(MetricEvent::FlowShedSourceLimit)))
            && outs
                .iter()
                .any(|o| matches!(o, Output::Drop(DropReason::Shed)))
            && !outs
                .iter()
                .any(|o| matches!(o, Output::OpenUpstream { .. }))
    }

    fn opened(outs: &[Output]) -> bool {
        outs.iter()
            .any(|o| matches!(o, Output::OpenUpstream { .. }))
    }

    #[test]
    fn per_ip_limit_sheds_new_ports_of_one_address_only() {
        let cfg = ClusterConfig {
            max_flows_per_ip: 2,
            ..cluster("dns")
        };
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();

        assert!(opened(&send_from(&mut mgr, client(1, 1000), now)));
        assert!(opened(&send_from(&mut mgr, client(1, 1001), now)));
        let outs = send_from(&mut mgr, client(1, 1002), now);
        assert!(
            source_shed(&outs),
            "a third port of one address must be shed: {outs:?}"
        );
        assert!(
            !outs
                .iter()
                .any(|o| matches!(o, Output::Metric(MetricEvent::FlowShed))),
            "a per-source shed is not a table-full shed"
        );
        assert_eq!(mgr.flow_count(), 2);

        assert!(
            opened(&send_from(&mut mgr, client(2, 1000), now)),
            "another address must still be admitted"
        );
        let outs = send_from(&mut mgr, client(1, 1000), now);
        assert!(
            outs.iter().any(|o| matches!(o, Output::SendToBackend(_))),
            "an existing flow of the capped address keeps forwarding"
        );
        assert_eq!(mgr.flow_count(), 3);
    }

    #[test]
    fn closing_a_flow_frees_its_source_slot() {
        let cfg = ClusterConfig {
            max_flows_per_ip: 1,
            front_timeout: Duration::from_secs(1),
            back_timeout: Duration::from_secs(1),
            ..cluster("dns")
        };
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        assert!(opened(&send_from(&mut mgr, client(1, 1000), now)));
        assert!(source_shed(&send_from(&mut mgr, client(1, 1001), now)));

        let later = now + Duration::from_secs(2);
        mgr.handle_timeout(later);
        assert_eq!(mgr.flow_count(), 0);
        drain(&mut mgr);
        assert!(
            opened(&send_from(&mut mgr, client(1, 1001), later)),
            "the closed flow's slot must be free again"
        );
    }

    #[test]
    fn per_subnet_limit_groups_addresses_by_prefix() {
        let cfg = ClusterConfig {
            max_flows_per_subnet: 2,
            subnet_ipv4_prefix: 24,
            ..cluster("dns")
        };
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        let at = |a, b, c, d| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(a, b, c, d)), 1000);

        assert!(opened(&send_from(&mut mgr, at(192, 0, 2, 1), now)));
        assert!(opened(&send_from(&mut mgr, at(192, 0, 2, 2), now)));
        assert!(
            source_shed(&send_from(&mut mgr, at(192, 0, 2, 3), now)),
            "a third address of one /24 must be shed"
        );
        assert!(
            opened(&send_from(&mut mgr, at(192, 0, 3, 1), now)),
            "an address of another /24 must still be admitted"
        );
    }

    #[test]
    fn a_limit_set_at_runtime_counts_flows_already_open() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let now = Instant::now();
        assert!(opened(&send_from(&mut mgr, client(1, 1000), now)));
        assert!(opened(&send_from(&mut mgr, client(1, 1001), now)));
        mgr.handle_input(
            ManagerInput::Config(ConfigEvent::SetCluster(ClusterConfig {
                max_flows_per_ip: 2,
                ..cluster("dns")
            })),
            now,
        );
        assert!(source_shed(&send_from(&mut mgr, client(1, 1002), now)));
    }

    #[test]
    fn idle_timeout_closes_flow() {
        let mut cfg = cluster("dns");
        cfg.front_timeout = Duration::from_secs(10);
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src: client(1, 1000),
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        drain(&mut mgr);
        let deadline = mgr.poll_timeout().expect("timer armed");
        assert!(deadline >= now + Duration::from_secs(10));
        // Fire after the deadline.
        mgr.handle_timeout(now + Duration::from_secs(11));
        let outs = drain(&mut mgr);
        assert!(outs.iter().any(|o| matches!(o, Output::CloseFlow(_))));
        assert_eq!(mgr.flow_count(), 0);
        assert!(mgr.poll_timeout().is_none());
    }

    /// An expiry that finds NOTHING due must still re-arm.
    ///
    /// The shell's wheel (`crate::timer`) rounds a delay to the nearest tick, so
    /// with a 100 ms tick it delivers an entry up to 50 ms EARLY on the grid
    /// (`test_timeout_fires_up_to_half_a_tick_early`, `crates/proto/src/timer.rs`) and
    /// up to 99 ms off it (see `duration_to_tick`). The
    /// shell then calls `handle_timeout` at a `now` that has not reached any
    /// flow's deadline: no flow is due, nothing closes, the minimum deadline is
    /// unchanged — yet the wheel entry has been CONSUMED. If `reschedule` keeps
    /// memoizing on "the deadline changed" it emits no `ArmTimer`, the shell
    /// never re-arms, and the flow is never reaped. `handle_timeout` is by
    /// contract only ever called from a wheel expiry, so on entry the shell has
    /// no armed timer and `armed_deadline` must say so.
    ///
    /// To SEE THIS RED: remove `self.armed_deadline = None;` from the top of
    /// [`UdpManager::handle_timeout`]. `reschedule` then finds `next ==
    /// self.armed_deadline`, emits nothing, and the ArmTimer assertion fails
    /// with `left: []  right: [Instant { .. }]`.
    #[test]
    fn early_expiry_that_finds_nothing_due_still_rearms() {
        let mut cfg = cluster("dns");
        cfg.front_timeout = Duration::from_secs(10);
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src: client(1, 1000),
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        drain(&mut mgr);
        let deadline = mgr.poll_timeout().expect("timer armed on admission");

        // The wheel fires before the deadline. One second early here rather than
        // the wheel's real earliness — up to 50 ms on the tick grid, up to 99 ms
        // off it (see `duration_to_tick`) — so the test does not encode the
        // tick size.
        let early = deadline - Duration::from_secs(1);
        mgr.handle_timeout(early);
        let outs = drain(&mut mgr);

        assert_eq!(
            mgr.flow_count(),
            1,
            "nothing was due at the early expiry: the flow must survive"
        );
        assert!(
            !outs.iter().any(|o| matches!(
                o,
                Output::CloseFlow(_) | Output::Metric(MetricEvent::FlowEvicted)
            )),
            "nothing was due: no flow may be closed, got {outs:?}"
        );

        let armed: Vec<Instant> = outs
            .iter()
            .filter_map(|o| match o {
                Output::ArmTimer(d) => Some(*d),
                _ => None,
            })
            .collect();
        assert_eq!(
            armed,
            vec![deadline],
            "an expiry that found nothing due must re-arm the consumed wheel \
             entry with the (unchanged) deadline"
        );
        assert_eq!(
            mgr.poll_timeout(),
            Some(deadline),
            "the flow's deadline itself must not move"
        );
    }

    /// The re-arm is not a one-shot: a second early expiry must re-arm again.
    /// The shell holds exactly one wheel entry for the whole listener, so every
    /// consumed entry owes exactly one `ArmTimer` for as long as a flow is live.
    ///
    /// To SEE THIS RED: the same mutation as
    /// `early_expiry_that_finds_nothing_due_still_rearms` — remove
    /// `self.armed_deadline = None;` from the top of
    /// [`UdpManager::handle_timeout`]. Both expiries then emit nothing and this
    /// fails with `left: 0  right: 1` on the first `assert_eq!`.
    #[test]
    fn repeated_early_expiries_each_rearm() {
        let mut cfg = cluster("dns");
        cfg.front_timeout = Duration::from_secs(10);
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src: client(1, 1000),
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        drain(&mut mgr);
        let deadline = mgr.poll_timeout().expect("timer armed on admission");

        let count_arms = |outs: &[Output]| {
            outs.iter()
                .filter(|o| matches!(o, Output::ArmTimer(_)))
                .count()
        };

        mgr.handle_timeout(deadline - Duration::from_secs(2));
        let first = drain(&mut mgr);
        assert_eq!(count_arms(&first), 1, "first early expiry must re-arm");

        mgr.handle_timeout(deadline - Duration::from_secs(1));
        let second = drain(&mut mgr);
        assert_eq!(
            count_arms(&second),
            1,
            "second early expiry must re-arm too"
        );

        // The flow survived both and is still reaped at its real deadline.
        assert_eq!(mgr.flow_count(), 1);
        mgr.handle_timeout(deadline);
        let outs = drain(&mut mgr);
        assert!(outs.iter().any(|o| matches!(o, Output::CloseFlow(_))));
        assert_eq!(mgr.flow_count(), 0);
        assert_eq!(
            count_arms(&outs),
            0,
            "the last flow is gone: nothing left to arm"
        );
        assert!(mgr.poll_timeout().is_none());
    }

    #[test]
    fn idle_race_resolved_by_deadline_revalidation() {
        // A datagram refreshes the deadline; the stale expiry must NOT close.
        let mut cfg = cluster("dns");
        cfg.front_timeout = Duration::from_secs(10);
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        let src = client(1, 1000);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        let flow = drain(&mut mgr)
            .into_iter()
            .find_map(|o| match o {
                Output::OpenUpstream { flow, .. } => Some(flow),
                _ => None,
            })
            .unwrap();
        drain(&mut mgr);
        let gen0 = mgr.flow(flow).unwrap().timer_gen;
        // Datagram at t=5 refreshes deadline to t=15 and bumps generation.
        let t5 = now + Duration::from_secs(5);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q2",
                backends: &mut TestBackends::one(),
            },
            t5,
        );
        drain(&mut mgr);
        let gen1 = mgr.flow(flow).unwrap().timer_gen;
        assert_ne!(gen0, gen1, "touch advances the timer_gen refresh counter");
        assert_eq!(
            mgr.flow(flow).unwrap().idle_deadline,
            t5 + Duration::from_secs(10),
            "touch pushes the idle deadline, which handle_timeout revalidates"
        );
        // Stale expiry at the original t=10 deadline must NOT close (deadline is
        // now t=15).
        mgr.handle_timeout(now + Duration::from_secs(10));
        assert_eq!(mgr.flow_count(), 1, "refreshed flow survives stale expiry");
        // The real deadline at t=15 closes it.
        mgr.handle_timeout(now + Duration::from_secs(16));
        assert_eq!(mgr.flow_count(), 0);
    }

    /// The flows `outs` closes, in the order it closes them.
    fn closed_flows(outs: &[Output]) -> Vec<FlowId> {
        outs.iter()
            .filter_map(|out| match out {
                Output::CloseFlow(flow) => Some(*flow),
                _ => None,
            })
            .collect()
    }

    /// The deadlines `outs` asks the shell to arm, in order.
    fn armed_deadlines(outs: &[Output]) -> Vec<Instant> {
        outs.iter()
            .filter_map(|out| match out {
                Output::ArmTimer(deadline) => Some(*deadline),
                _ => None,
            })
            .collect()
    }

    /// A refresh can move a deadline EARLIER: a reply arms `back_timeout`,
    /// which may be shorter than the `front_timeout` the client's datagram
    /// armed. The timer must follow it down, to a flow that was not the next
    /// to expire a moment before, and the expiry must then close that flow
    /// and no other.
    ///
    /// To SEE THIS RED: in `UdpManager::on_backend_datagram`, drop the
    /// `move_deadline` call. The index keeps the flow at the deadline its
    /// admission armed, the timer stays where it was, and `check_invariants`
    /// (6) names the flow whose entry is missing.
    #[test]
    fn a_reply_that_shortens_a_deadline_moves_the_timer_with_it() {
        let mut cfg = cluster("dns");
        cfg.front_timeout = Duration::from_secs(30);
        cfg.back_timeout = Duration::from_secs(2);
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let first = establish(&mut mgr, client(1, 1000), at(0));
        let second = establish(&mut mgr, client(2, 1000), at(1));
        assert_eq!(mgr.poll_timeout(), Some(at(30)), "armed for the first flow");

        mgr.handle_input(
            ManagerInput::BackendDatagram {
                flow: second,
                payload: b"r",
            },
            at(3),
        );
        let outs = drain(&mut mgr);
        assert_eq!(
            armed_deadlines(&outs),
            vec![at(5)],
            "the reply moved the second flow's deadline from t0+31 to t0+5: {outs:?}"
        );
        assert_eq!(mgr.poll_timeout(), Some(at(5)));

        mgr.handle_timeout(at(5));
        let outs = drain(&mut mgr);
        assert_eq!(closed_flows(&outs), vec![second], "{outs:?}");
        assert!(mgr.flow(first).is_some(), "the first flow is not due");
        assert_eq!(mgr.poll_timeout(), Some(at(30)));
    }

    /// An expiry closes the flows that are due and no other, in flow-id
    /// order, whatever order their deadlines come in. That is the order a
    /// pass over the slab gave before the flows were indexed by deadline, so
    /// the outputs of an expiry did not change with the index: the same
    /// `CloseFlow`s, and between them the same intermediate `ArmTimer`s.
    ///
    /// Here the due flows by deadline are `c`, `d` (the same deadline), then
    /// `b`; by id they are `b`, `c`, `d`.
    ///
    /// To SEE THIS RED: in `UdpManager::handle_timeout`, drop
    /// `due.sort_unstable()` (closes `c`, `d`, `b`), or collect the due flows
    /// with `<` instead of `<=` at a deadline that is exactly `now`.
    #[test]
    fn an_expiry_closes_the_due_flows_and_no_other_in_flow_id_order() {
        let mut mgr = UdpManager::new(cluster("syslog"), 16, 65535, 7);
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let a = establish(&mut mgr, client(1, 1000), at(0));
        let b = establish(&mut mgr, client(2, 1000), at(0));
        let c = establish(&mut mgr, client(3, 1000), at(0));
        let d = establish(&mut mgr, client(4, 1000), at(0));
        assert!(a < b && b < c && c < d, "ids in admission order");
        // `b` speaks again at t0+2 and `a` at t0+5; `c` and `d` never do.
        send_from(&mut mgr, client(2, 1000), at(2));
        send_from(&mut mgr, client(1, 1000), at(5));
        assert_eq!(mgr.poll_timeout(), Some(at(30)));

        // b is due at t0+32 exactly: an expiry AT a deadline closes its flow.
        mgr.handle_timeout(at(32));
        let outs = drain(&mut mgr);
        assert_eq!(closed_flows(&outs), vec![b, c, d], "{outs:?}");
        assert_eq!(mgr.flow_count(), 1);
        assert!(mgr.flow(a).is_some(), "a is due at t0+35, not before");
        // The expiry consumed the shell's timer, so the first close re-arms
        // the minimum that is left (c and d, still due at t0+30); closing c
        // leaves it where it is, and closing d moves it to a.
        assert_eq!(armed_deadlines(&outs), vec![at(30), at(35)], "{outs:?}");
        assert_eq!(mgr.poll_timeout(), Some(at(35)));
    }

    /// Two flows admitted at one instant share a deadline and are two
    /// entries of the deadline index: closing one leaves the other indexed,
    /// armed and reaped at its time.
    ///
    /// To SEE THIS RED: in `UdpManager::close_flow`, remove the head of the
    /// index (`self.deadlines.pop_first()`) instead of the closing flow's own
    /// entry. The flow closed here is not the head, so the survivor loses its
    /// entry and is never reaped.
    #[test]
    fn flows_that_share_a_deadline_are_two_entries_of_the_index() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let survivor = establish(&mut mgr, client(1, 1000), at(0));
        let aborted = establish(&mut mgr, client(2, 1000), at(0));
        assert!(survivor < aborted);
        assert_eq!(
            mgr.flow(survivor).map(|flow| flow.idle_deadline),
            mgr.flow(aborted).map(|flow| flow.idle_deadline),
            "one admission instant, one deadline"
        );

        mgr.abort_flow(aborted, at(1), CloseReason::Aborted);
        let outs = drain(&mut mgr);
        assert_eq!(closed_flows(&outs), vec![aborted]);
        assert_eq!(
            armed_deadlines(&outs),
            Vec::<Instant>::new(),
            "the earliest deadline did not move: nothing to re-arm"
        );
        assert_eq!(mgr.poll_timeout(), Some(at(30)));

        mgr.handle_timeout(at(30));
        let outs = drain(&mut mgr);
        assert_eq!(closed_flows(&outs), vec![survivor], "{outs:?}");
        assert_eq!(mgr.flow_count(), 0);
        assert!(mgr.poll_timeout().is_none());
    }

    #[test]
    fn drain_sheds_new_flows_but_keeps_existing() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let now = Instant::now();
        let src = client(1, 1000);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        drain(&mut mgr);
        mgr.handle_input(ManagerInput::Config(ConfigEvent::Drain), now);
        // New flow shed.
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src: client(2, 1000),
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        assert_eq!(mgr.flow_count(), 1, "existing flow kept, new flow shed");
        let outs = drain(&mut mgr);
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::Drop(DropReason::Shed)))
        );
    }

    #[test]
    fn reconfig_midflow_preserves_existing_flow_contract() {
        let mut cfg = cluster("dns");
        cfg.responses = 0;
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        let src = client(1, 1000);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        let flow = drain(&mut mgr)
            .into_iter()
            .find_map(|o| match o {
                Output::OpenUpstream { flow, .. } => Some(flow),
                _ => None,
            })
            .unwrap();
        drain(&mut mgr);
        // Reconfigure to responses=1; the live flow keeps responses=0 (captured).
        let mut newcfg = cluster("dns");
        newcfg.responses = 1;
        mgr.handle_input(ManagerInput::Config(ConfigEvent::SetCluster(newcfg)), now);
        // A reply does NOT close the existing flow (it captured responses=0).
        mgr.handle_input(
            ManagerInput::BackendDatagram {
                flow,
                payload: b"reply",
            },
            now,
        );
        assert_eq!(mgr.flow_count(), 1);
    }

    /// Taking the cluster away, what `UdpProxy::remove_udp_front`
    /// (`crates/proto/src/udp.rs`) does, stops new flows and leaves the live
    /// ones whole. The client side used to be cut while the replies went on
    /// passing, each one keeping a flow alive that its client could not use.
    ///
    /// To SEE THIS RED: in `UdpManager::on_client_datagram`, ask for the
    /// cluster before the flow lookup.
    #[test]
    fn a_removed_frontend_keeps_both_ways_of_its_live_flows() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let now = Instant::now();
        let src = client(1, 1000);
        let flow = admitted(&send_from(&mut mgr, src, now)).expect("admitted");

        mgr.handle_input(
            ManagerInput::Config(ConfigEvent::SetCluster(ClusterConfig::default())),
            now,
        );
        drain(&mut mgr);

        let outs = send_from(&mut mgr, src, now);
        assert!(
            outs.iter().any(|o| matches!(o, Output::SendToBackend(_))),
            "the client of a live flow still reaches its backend: {outs:?}"
        );
        assert!(
            !outs.iter().any(|o| matches!(o, Output::Drop(_))),
            "{outs:?}"
        );
        mgr.handle_input(
            ManagerInput::BackendDatagram {
                flow,
                payload: b"reply",
            },
            now,
        );
        let outs = drain(&mut mgr);
        assert!(
            outs.iter().any(|o| matches!(o, Output::SendToClient(_))),
            "{outs:?}"
        );

        let outs = send_from(&mut mgr, client(2, 1000), now);
        assert!(has(&outs, &Output::Drop(DropReason::NoBackend)), "{outs:?}");
        assert_eq!(mgr.flow_count(), 1);
    }

    #[test]
    fn reaper_drains_active_flows_to_zero() {
        let mut cfg = cluster("dns");
        cfg.front_timeout = Duration::from_secs(5);
        let mut mgr = UdpManager::new(cfg, 64, 65535, 7);
        let now = Instant::now();
        for n in 1..=10u8 {
            mgr.handle_input(
                ManagerInput::ClientDatagram {
                    src: client(n, 1000),
                    dst: listener(),
                    payload: b"q",
                    backends: &mut TestBackends::one(),
                },
                now,
            );
        }
        assert_eq!(mgr.flow_count(), 10);
        drain(&mut mgr);
        // Reaper after all idle deadlines pass.
        mgr.handle_timeout(now + Duration::from_secs(6));
        assert_eq!(mgr.flow_count(), 0, "reaper drains every flow, no leak");
        let outs = drain(&mut mgr);
        let closes = outs
            .iter()
            .filter(|o| matches!(o, Output::CloseFlow(_)))
            .count();
        assert_eq!(closes, 10);
        assert!(mgr.poll_timeout().is_none(), "no armed timer after drain");
    }

    #[test]
    fn proxy_protocol_first_datagram_only() {
        let mut cfg = cluster("dns");
        cfg.send_proxy_protocol = true;
        cfg.proxy_protocol_every_datagram = false;
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let now = Instant::now();
        let src = client(1, 1000);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q1",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        // One drain: the upstream request and the admission datagram are
        // emitted by the same call now, not across a resolve round-trip.
        let outs = drain(&mut mgr);
        let _flow = outs
            .iter()
            .find_map(|o| match o {
                Output::OpenUpstream { flow, .. } => Some(*flow),
                _ => None,
            })
            .expect("admission must ask the shell to open an upstream");
        // First datagram to the backend carries the PPv2 prefix.
        let first = outs
            .into_iter()
            .find_map(|o| match o {
                Output::SendToBackend(t) => Some(t.payload),
                _ => None,
            })
            .expect("the admission datagram must be forwarded");
        assert!(first.len() > 2, "PPv2 header prepended to first datagram");
        assert_eq!(&first[..4], &[0x0D, 0x0A, 0x0D, 0x0A]);
        assert_eq!(first[12], 0x21);
        assert_eq!(first[13], 0x12);
        assert_eq!(&first[first.len() - 2..], b"q1");

        // Second datagram: NO prefix.
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q2",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        let second = drain(&mut mgr)
            .into_iter()
            .find_map(|o| match o {
                Output::SendToBackend(t) => Some(t.payload),
                _ => None,
            })
            .unwrap();
        assert_eq!(second, b"q2", "no PPv2 prefix on subsequent datagrams");
    }

    /// The PPv2 header's destination is the address the client contacted —
    /// the listener — never the backend the datagram is forwarded to, in both
    /// first-datagram-only and every-datagram modes. Before the fix the header
    /// named the backend (`dst 10.101.0.6` in the 2026-11-17 production capture
    /// against a listener on the LB's public IP), while the TCP serializer in
    /// `SendProxyProtocol::back_writable` (`crates/proto/src/protocol/proxy_protocol/send.rs`)
    /// has always named the listener.
    #[test]
    fn proxy_protocol_destination_is_the_listener_not_the_backend() {
        // PPv2 IPv4 DGRAM layout: 16-byte preamble, then src ip (16..20), dst
        // ip (20..24), src port (24..26), dst port (26..28).
        fn header_dst(payload: &[u8]) -> SocketAddr {
            let ip = Ipv4Addr::new(payload[20], payload[21], payload[22], payload[23]);
            let port = u16::from_be_bytes([payload[26], payload[27]]);
            SocketAddr::new(IpAddr::V4(ip), port)
        }
        fn header_src(payload: &[u8]) -> SocketAddr {
            let ip = Ipv4Addr::new(payload[16], payload[17], payload[18], payload[19]);
            let port = u16::from_be_bytes([payload[24], payload[25]]);
            SocketAddr::new(IpAddr::V4(ip), port)
        }

        for every_datagram in [false, true] {
            let mut cfg = cluster("dns");
            cfg.send_proxy_protocol = true;
            cfg.proxy_protocol_every_datagram = every_datagram;
            let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
            let now = Instant::now();
            // Three pairwise-distinct addresses, IP and port both, so the
            // assertion cannot pass by coincidence.
            let src = client(7, 40000);
            let backend = backend_addr(1);
            assert_ne!(src.ip(), listener().ip());
            assert_ne!(backend.ip(), listener().ip());
            assert_ne!(backend.port(), listener().port());

            let mut headers = Vec::new();
            for payload in [&b"q1"[..], &b"q2"[..]] {
                mgr.handle_input(
                    ManagerInput::ClientDatagram {
                        src,
                        dst: listener(),
                        payload,
                        backends: &mut TestBackends::one(),
                    },
                    now,
                );
                let sent = drain(&mut mgr)
                    .into_iter()
                    .find_map(|o| match o {
                        Output::SendToBackend(t) => Some(t),
                        _ => None,
                    })
                    .expect("every datagram is forwarded");
                // The transmit still goes to the backend; only the header
                // names the listener.
                assert_eq!(sent.dst, backend, "the datagram is sent to the backend");
                if sent.payload.len() == 28 + payload.len() {
                    headers.push(sent.payload);
                } else {
                    assert_eq!(sent.payload, payload, "no header means the bare payload");
                }
            }

            let expected = if every_datagram { 2 } else { 1 };
            assert_eq!(
                headers.len(),
                expected,
                "every_datagram={every_datagram}: header count"
            );
            for header in &headers {
                assert_eq!(&header[12..14], &[0x21, 0x12], "v2 PROXY, AF_INET DGRAM");
                assert_eq!(header_src(header), src, "PPv2 source is the client");
                assert_eq!(
                    header_dst(header),
                    listener(),
                    "every_datagram={every_datagram}: PPv2 destination is the listener"
                );
                assert_ne!(
                    header_dst(header),
                    backend,
                    "every_datagram={every_datagram}: PPv2 destination is never the backend"
                );
            }
        }
    }

    /// Helper: admit a flow from `src`, resolve it to `backend()`, and return
    /// its FlowId. Drains the manager between steps. Leaves the flow
    /// `Established`.
    /// Admit a flow and return its id.
    ///
    /// One call now. It used to be two — admit, then reply to
    /// `Output::SelectBackend` with `ManagerInput::BackendResolved` — because
    /// the shell chose the backend. The core chooses it, so admission
    /// establishes in the same call and the flow id comes from the
    /// `OpenUpstream` the manager asks for.
    fn establish(mgr: &mut UdpManager, src: SocketAddr, now: Instant) -> FlowId {
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"q",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        drain(mgr)
            .into_iter()
            .find_map(|o| match o {
                Output::OpenUpstream { flow, .. } => Some(flow),
                _ => None,
            })
            .expect("admission must ask the shell to open an upstream")
    }

    #[test]
    fn close_all_evicts_every_flow_exactly_once() {
        let mut cfg = cluster("dns");
        cfg.front_timeout = Duration::from_secs(30);
        let mut mgr = UdpManager::new(cfg, 64, 65535, 7);
        let now = Instant::now();
        // N flows: a mix of Established and AwaitingBackend.
        const N: usize = 6;
        let mut flow_ids = Vec::new();
        for n in 1..=4u8 {
            flow_ids.push(establish(&mut mgr, client(n, 1000), now));
        }
        // Two flows left AwaitingBackend (admitted, not resolved).
        for n in 5..=6u8 {
            mgr.handle_input(
                ManagerInput::ClientDatagram {
                    src: client(n, 1000),
                    dst: listener(),
                    payload: b"q",
                    backends: &mut TestBackends::one(),
                },
                now,
            );
            let flow = drain(&mut mgr)
                .into_iter()
                .find_map(|o| match o {
                    Output::OpenUpstream { flow, .. } => Some(flow),
                    _ => None,
                })
                .unwrap();
            flow_ids.push(flow);
        }
        assert_eq!(mgr.flow_count(), N);

        mgr.close_all(now);
        let outs = drain(&mut mgr);
        let evicted = outs
            .iter()
            .filter(|o| matches!(o, Output::Metric(MetricEvent::FlowEvicted)))
            .count();
        let closed = outs
            .iter()
            .filter(|o| matches!(o, Output::CloseFlow(_)))
            .count();
        assert_eq!(evicted, N, "one FlowEvicted per live flow");
        assert_eq!(closed, N, "one CloseFlow per live flow");
        assert_eq!(mgr.flow_count(), 0, "flow table + slab drained to zero");
        assert!(
            mgr.poll_timeout().is_none(),
            "no armed timer after close_all"
        );
    }

    #[test]
    fn close_all_is_idempotent_and_empty_safe() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let now = Instant::now();
        // Empty manager: close_all is a no-op, no outputs.
        mgr.close_all(now);
        assert!(drain(&mut mgr).is_empty());
        assert_eq!(mgr.flow_count(), 0);

        // Now one flow; close it twice. The second pass emits nothing (no
        // double-evict / underflow).
        establish(&mut mgr, client(1, 1000), now);
        assert_eq!(mgr.flow_count(), 1);
        mgr.close_all(now);
        let first = drain(&mut mgr);
        assert_eq!(
            first
                .iter()
                .filter(|o| matches!(o, Output::CloseFlow(_)))
                .count(),
            1
        );
        mgr.close_all(now);
        assert!(drain(&mut mgr).is_empty(), "second close_all emits nothing");
        assert_eq!(mgr.flow_count(), 0);
    }

    #[test]
    fn abort_flow_closes_established_flow() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let now = Instant::now();
        let flow = establish(&mut mgr, client(1, 1000), now);
        assert_eq!(mgr.flow_count(), 1);

        mgr.abort_flow(flow, now, CloseReason::Aborted);
        let outs = drain(&mut mgr);
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::Metric(MetricEvent::FlowEvicted)))
        );
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::CloseFlow(f) if *f == flow))
        );
        assert_eq!(mgr.flow_count(), 0);

        // Idempotent: aborting again emits nothing, no underflow.
        mgr.abort_flow(flow, now, CloseReason::Aborted);
        assert!(drain(&mut mgr).is_empty());
        assert_eq!(mgr.flow_count(), 0);
    }

    /// A flow that cannot get a backend must free its slot immediately.
    ///
    /// Retargeted from `abort_flow_closes_awaiting_backend_flow`. Its subject
    /// was the `AwaitingBackend` phase, which selection-in-core removed — but
    /// the *property* it pinned survives, because selection can still fail:
    /// `BackendMap::backend_from_cluster_id_with_key` has three
    /// `NoBackendForCluster` returns. The failure just happens inside the
    /// admitting call now instead of across two.
    ///
    /// What is asserted is unchanged in substance: nothing is left pinning a
    /// `max_flows` slot, and no timer is armed for a flow that never ran.
    #[test]
    fn a_flow_that_cannot_get_a_backend_frees_its_slot_immediately() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let now = Instant::now();
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src: client(1, 1000),
                dst: listener(),
                payload: b"q",
                // The cluster has nothing that can serve.
                backends: &mut TestBackends::none(),
            },
            now,
        );

        let outs = drain(&mut mgr);
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::Drop(DropReason::NoBackend))),
            "a failed selection must surface as a NoBackend drop: {outs:?}"
        );
        assert!(
            !outs
                .iter()
                .any(|o| matches!(o, Output::OpenUpstream { .. })),
            "no upstream may be opened for a flow that got no backend"
        );
        assert_eq!(
            mgr.flow_count(),
            0,
            "a failed selection must leave no flow pinning a max_flows slot"
        );
        assert!(
            mgr.poll_timeout().is_none(),
            "no timer may be armed for a flow that never ran"
        );

        // The key is reusable: a later datagram from the same source admits a
        // fresh flow rather than colliding with the refused one.
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src: client(1, 1000),
                dst: listener(),
                payload: b"q2",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        assert_eq!(mgr.flow_count(), 1);
    }

    #[test]
    fn abort_flow_unknown_id_is_noop() {
        let mut mgr = UdpManager::new(cluster("dns"), 16, 65535, 7);
        let now = Instant::now();
        mgr.abort_flow(999, now, CloseReason::Aborted);
        assert!(drain(&mut mgr).is_empty());
        assert_eq!(mgr.flow_count(), 0);
    }

    /// Every datagram of an opening burst reaches the backend, and each is
    /// counted exactly once.
    ///
    /// Retargeted from the test that pinned the await-window buffering.
    /// Its subject was the await window: datagrams arriving while the flow was
    /// `AwaitingBackend` went into a one-slot newest-wins buffer, all but the
    /// last were discarded, and only the survivor counted toward `requests`.
    /// Selection happens inside the admitting call now, so there is no window,
    /// no buffer, and nothing discarded — which is the **behaviour change**
    /// this changeset carries into the UDP datapath.
    ///
    /// Two properties, both live: the burst is delivered in full, and
    /// `requests` counts real forwards exactly once each so the cap still
    /// closes the flow on the right datagram.
    // ---- quickcheck property tests (zero sockets, injected Instants) -------
    use quickcheck::{Arbitrary, Gen, quickcheck};
    #[derive(Clone, Debug)]
    enum Step {
        /// Client datagram from source `id % 8`.
        Client(u8),
        /// Advance the injected clock by `secs` seconds and fire the reaper.
        Tick(u8),
    }

    impl Arbitrary for Step {
        fn arbitrary(g: &mut Gen) -> Self {
            if bool::arbitrary(g) {
                Step::Client(u8::arbitrary(g))
            } else {
                Step::Tick(u8::arbitrary(g) % 40)
            }
        }
    }

    /// Property: across any interleaving of datagrams and clock ticks, the flow
    /// count never exceeds `max_flows`, and a final long tick reaps every flow
    /// back to zero — no leak, no gauge underflow (`CloseFlow` count ==
    /// `FlowCreated` count). The busy-loop strict-advance invariant is asserted
    /// inside `handle_timeout` itself (debug builds), so every `Tick` exercises
    /// it for free.
    #[test]
    fn every_datagram_of_an_opening_burst_is_forwarded_and_counted_once() {
        // Part one: an unlimited flow delivers the whole burst. Before this
        // change only `b"3"` would have reached the backend.
        let mut mgr = UdpManager::new(cluster("syslog"), 16, 65535, 7);
        let now = Instant::now();
        let src = client(1, 1000);
        for p in [b"1".as_slice(), b"2", b"3"] {
            mgr.handle_input(
                ManagerInput::ClientDatagram {
                    src,
                    dst: listener(),
                    payload: p,
                    backends: &mut TestBackends::one(),
                },
                now,
            );
        }
        let sent: Vec<Vec<u8>> = drain(&mut mgr)
            .into_iter()
            .filter_map(|o| match o {
                Output::SendToBackend(t) => Some(t.payload),
                _ => None,
            })
            .collect();
        assert_eq!(
            sent,
            vec![b"1".to_vec(), b"2".to_vec(), b"3".to_vec()],
            "every datagram of the opening burst must reach the backend, in order"
        );

        // Part two: `requests` counts each real forward once, so a cap of two
        // closes the flow on the second datagram and not before.
        let mut cfg = cluster("syslog");
        cfg.requests = 2;
        let mut mgr = UdpManager::new(cfg, 16, 65535, 7);
        let src = client(2, 1000);
        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"a",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        let flow = drain(&mut mgr)
            .into_iter()
            .find_map(|o| match o {
                Output::OpenUpstream { flow, .. } => Some(flow),
                _ => None,
            })
            .expect("admission must ask the shell to open an upstream");
        assert_eq!(
            mgr.flow(flow).unwrap().requests_seen,
            1,
            "the admission datagram is a forward and is counted exactly once"
        );
        assert_eq!(mgr.flow_count(), 1, "one forward must not reach requests=2");

        mgr.handle_input(
            ManagerInput::ClientDatagram {
                src,
                dst: listener(),
                payload: b"b",
                backends: &mut TestBackends::one(),
            },
            now,
        );
        let outs = drain(&mut mgr);
        assert!(
            outs.iter()
                .any(|o| matches!(o, Output::SendToBackend(t) if t.payload == b"b")),
            "the second datagram must still be forwarded before the cap closes the flow"
        );
        assert!(
            outs.iter().any(|o| matches!(o, Output::CloseFlow(_))),
            "the second real forward reaches requests=2 and closes the flow"
        );
        assert_eq!(mgr.flow_count(), 0);
    }

    #[test]
    fn prop_flow_invariants() {
        fn prop(steps: Vec<Step>) -> bool {
            const MAX_FLOWS: usize = 4;
            let mut cfg = cluster("dns");
            cfg.front_timeout = Duration::from_secs(10);
            let mut mgr = UdpManager::new(cfg, MAX_FLOWS, 65535, 0x5EED);
            let base = Instant::now();
            let mut now = base;
            let mut created = 0usize;
            let mut closed = 0usize;

            for step in steps {
                match step {
                    Step::Client(id) => {
                        let src = client(id % 8, 9000 + (id % 8) as u16);
                        mgr.handle_input(
                            ManagerInput::ClientDatagram {
                                src,
                                dst: listener(),
                                payload: b"q",
                                backends: &mut TestBackends::one(),
                            },
                            now,
                        );
                    }
                    Step::Tick(secs) => {
                        now += Duration::from_secs(secs as u64);
                        mgr.handle_timeout(now);
                    }
                }
                // Drain outputs, tallying create/close.
                while let Some(out) = mgr.poll_output() {
                    match out {
                        Output::Metric(MetricEvent::FlowCreated) => created += 1,
                        Output::CloseFlow(_) => closed += 1,
                        _ => {}
                    }
                }
                // The cap is never exceeded.
                if mgr.flow_count() > MAX_FLOWS {
                    return false;
                }
            }

            // Final long tick must reap everything: drains to zero, no timer.
            now += Duration::from_secs(60);
            mgr.handle_timeout(now);
            while let Some(out) = mgr.poll_output() {
                if let Output::CloseFlow(_) = out {
                    closed += 1;
                }
            }
            mgr.flow_count() == 0 && mgr.poll_timeout().is_none() && created == closed
        }
        quickcheck(prop as fn(Vec<Step>) -> bool);
    }

    /// Property: on a full table, the search of the deadline index finds the
    /// flow that a pass over the whole slab finds, whatever the flows went
    /// through. A reply can bring a deadline forward here, so a conversation
    /// can be due before a flow that is not one.
    ///
    /// To SEE THIS RED: in `UdpManager::displaceable_flow`, take the first flow
    /// of the index whatever it is, or search from its end.
    #[test]
    fn prop_the_flow_displaced_is_the_one_a_pass_over_the_slab_finds() {
        use std::cell::Cell;

        thread_local! {
            /// The searches that found a flow, and those of them that had to
            /// pass over a conversation.
            static FOUND: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
        }

        fn prop(steps: Vec<(u8, u8)>) -> bool {
            const MAX_FLOWS: usize = 6;
            let cfg = ClusterConfig {
                front_timeout: Duration::from_secs(10),
                back_timeout: Duration::from_secs(4),
                ..cluster("dns")
            };
            let mut mgr = UdpManager::new(cfg, MAX_FLOWS, 65535, 0x5EED);
            let mut now = Instant::now();
            for (step, n) in steps {
                match step % 5 {
                    0 | 1 => mgr.handle_input(
                        ManagerInput::ClientDatagram {
                            src: client(n % 8, 9000),
                            dst: listener(),
                            payload: b"q",
                            backends: &mut TestBackends::one(),
                        },
                        now,
                    ),
                    2 | 3 => mgr.handle_input(
                        ManagerInput::BackendDatagram {
                            flow: usize::from(n) % MAX_FLOWS,
                            payload: b"r",
                        },
                        now,
                    ),
                    _ => {
                        now += Duration::from_secs(u64::from(n % 3));
                        mgr.handle_timeout(now);
                    }
                }
                drain(&mut mgr);

                let scanned = mgr
                    .flows
                    .iter()
                    .filter(|(_, flow)| !flow.is_conversation())
                    .min_by_key(|(id, flow)| (flow.idle_deadline, *id))
                    .map(|(id, _)| id)
                    .filter(|_| mgr.flows.len() == MAX_FLOWS);
                if mgr.displaceable_flow() != scanned {
                    return false;
                }
                if let Some(found) = scanned {
                    let first = mgr.deadlines.first().map(|&(_, id)| id);
                    let (searches, passed_over) = FOUND.get();
                    FOUND.set((
                        searches + 1,
                        passed_over + usize::from(first != Some(found)),
                    ));
                }
            }
            true
        }
        quickcheck(prop as fn(Vec<(u8, u8)>) -> bool);
        let (searches, passed_over) = FOUND.get();
        assert!(
            passed_over > 0,
            "premise: none of the {searches} searches met a conversation first"
        );
    }

    /// Property: an idle-timeout race is always resolved by deadline revalidation —
    /// for any refresh strictly inside the timeout window, a stale expiry at the
    /// original deadline never closes a refreshed flow, and the refreshed
    /// deadline eventually does.
    #[test]
    fn prop_deadline_revalidation_defeats_stale_close() {
        fn prop(refresh_offset: u8) -> bool {
            let timeout = 20u64;
            // Refresh at 1..=timeout-1 seconds (strictly inside the window).
            let offset = 1 + (refresh_offset as u64 % (timeout - 1));
            let mut cfg = cluster("dns");
            cfg.front_timeout = Duration::from_secs(timeout);
            let mut mgr = UdpManager::new(cfg, 8, 65535, 1);
            let now = Instant::now();
            let src = client(1, 1000);
            mgr.handle_input(
                ManagerInput::ClientDatagram {
                    src,
                    dst: listener(),
                    payload: b"q",
                    backends: &mut TestBackends::one(),
                },
                now,
            );
            while mgr.poll_output().is_some() {}

            // Refresh inside the window: pushes the deadline forward.
            let refreshed_at = now + Duration::from_secs(offset);
            mgr.handle_input(
                ManagerInput::ClientDatagram {
                    src,
                    dst: listener(),
                    payload: b"q2",
                    backends: &mut TestBackends::one(),
                },
                refreshed_at,
            );
            while mgr.poll_output().is_some() {}

            // Stale expiry at the ORIGINAL deadline must not close the flow.
            mgr.handle_timeout(now + Duration::from_secs(timeout));
            while mgr.poll_output().is_some() {}
            if mgr.flow_count() != 1 {
                return false;
            }
            // The refreshed deadline eventually closes it.
            mgr.handle_timeout(refreshed_at + Duration::from_secs(timeout + 1));
            while mgr.poll_output().is_some() {}
            mgr.flow_count() == 0
        }
        quickcheck(prop as fn(u8) -> bool);
    }
}
