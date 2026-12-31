//! Undoing the orders that no worker acknowledged.
//!
//! The main process applies an order to its own
//! [`ConfigState`](sozu_command_lib::state::ConfigState) first and fans it out
//! afterwards (`worker_request`, `load_state`, `load_static_config`). When no
//! worker acknowledges the order, the change is reverted with the inverse
//! captured at admission.
//!
//! This module decides and changes no state: the callers dispatch the inverses
//! it returns, in the order it returns them
//! (`crates/bin/src/command/requests.rs`).
//!
//! - [`should_rollback_fanout`] judges an order on the answers of the workers.
//! - [`PerEntryGatherer`] keeps the answers to each entry of a replay or of a
//!   reload apart, so that each entry is judged on its own.
//! - [`RollbackLedger`] says when an inverse may run.
//!
//! # Newest first
//!
//! An inverse is only the exact undo of its order while the order is the
//! newest change to its object: it was captured against the state as it stood
//! when the order arrived, which includes the effect of every order still in
//! flight before it. Two orders on one object that both end unacknowledged and
//! are reverted in the order their deadlines expire, oldest first, undo each
//! other's work. An add and the removal that follows it leave a removal that
//! finds nothing to remove, and then the inverse of the removal puts back an
//! entry that neither client was told exists.
//!
//! The ledger holds one stack per object (see
//! [`sozu_command_lib::state::rollback_key`]), oldest order first. An order
//! that must be reverted is undone as soon as every newer order on its object
//! has a verdict, and the stack is then unwound from the newest end:
//!
//! - a newer order still in flight holds the revert back: its own inverse has
//!   to run first, and may itself be reverted or kept;
//! - a newer order that was kept (at least one worker acknowledged it)
//!   supersedes everything older on that object, so the reverts it holds are
//!   dropped: the workers moved on from the state they would restore;
//! - an object that has no other order in flight is undone at once, as it
//!   always was.
//!
//! An order can have no inverse and change an object that another order may have
//! added: a listener patch, the removal of a listener, the activation of one that
//! listens already. It registers all the same ([`RollbackLedger::watch`]), or the
//! workers that accepted it would keep a listener that the main process forgets.
//! The removal of a cluster takes its frontends along, so the undo of an older
//! removal, or of a replacement, must not put one of them back
//! ([`RollbackLedger::cluster_removed`]).
//!
//! The state that holds an order in flight also goes to workers: to one that
//! starts, and to one that is made to listen again. Nobody sends them the order,
//! so its end says nothing about them. The ledger names them
//! ([`Unwind::carriers`]), and the undo of the order is sent to them.
//!
//! It is also sent to the workers that had not answered the order when its time was over
//! ([`Unwind::silent`]). The order is still on their channel, and the undo comes behind
//! it: a worker that was only slow applies both. One that refuses the order refuses the
//! undo too, in general, and this is no failure.
//!
//! Every order that registers here MUST settle, whether it is reverted or
//! kept, or it holds back the reverts of every older order on its object for
//! the life of the process. A task that is dropped without finishing releases
//! its claims through [`RollbackLedger::settle`] with `revert = false`.
//!
//! An upgrade of the main process hands the ledger over
//! ([`RollbackLedgerSnapshot`]), and each task its claims. A task that comes from
//! a main process that did not do so holds no claim and reverts on its own.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use sozu_command_lib::{
    proto::command::{
        ListenerType, Request, ResponseStatus, SocketAddress, WorkerResponse, request::RequestType,
    },
    state::{Undo, rollback_key, rollback_request},
};

use crate::command::{
    server::{Server, WorkerId},
    sessions::OptionalClient,
    tasks::{DefaultGatherer, Gatherer, parse_scatter_request_id},
};

/// The shared inverse from [`rollback_request`], used by the main-process
/// fan-out rollback safety-net (sozu#1301/sozu#1314).
///
/// When the main process commits a request to its `ConfigState` and fans it
/// out, but **no** worker acknowledges it, `WorkerTask::on_finish` applies
/// this inverse to revert the main process's own state — so its authoritative
/// `ConfigState` (the source of truth replayed into restarted or upgraded
/// workers) never permanently holds an `Add` no worker confirmed.
/// [`should_rollback_fanout`] owns the exact triggers and the one residual
/// divergence they accept.
///
/// Only requests whose inverse is unambiguous WITHOUT capturing the prior value
/// are covered: the non-upsert `Add` verbs — every listener type (inverse
/// `RemoveListener`) and HTTP/HTTPS/TCP/UDP frontends (inverse is the same
/// payload under the `Remove` variant). Upsert verbs (`AddCluster`, `AddBackend`, which
/// replace a prior value in place) and certificates would need the prior value
/// captured to revert correctly, so they are deliberately NOT covered and keep
/// today's best-effort behavior; every other request returns `None`. The removal
/// and the replacement of a frontend need it too: the callers that undo them ask
/// `ConfigState::undo_for`, before the state takes the order.
///
/// `ReplaceCertificate` (sozu-proxy/sozu#1404) is one of those certificate
/// verbs, named explicitly here because it is easy to mistake for an `Add`:
/// its only identity for the certificate it displaces is `old_fingerprint`, a
/// one-way SHA-256 hash, never the displaced certificate's PEM/key bytes. An
/// inverse would have to reconstruct "put the old certificate back", which is
/// not computable from the hash — unlike `RemoveListener`/`Remove*Frontend`,
/// whose covered `Add` requests already carry everything the inverse needs.
/// Recovering that content would mean capturing it out-of-band, before
/// `worker_request` calls `state.dispatch`, and changing this function's
/// request-only signature to accept that snapshot — a materially bigger
/// change than this function's other entries, and out of scope here.
///
/// `ConfigState::replace_certificate` (`crates/command/src/state.rs`) was fixed
/// alongside this comment to add the new certificate before removing the
/// old one, so a rejected dispatch (e.g. malformed PEM) is now a true no-op
/// on `ConfigState`. That no-op property is NOT the one `worker_request`'s
/// `state_hash_before` check already asserted: `ConfigState::hash_state`
/// folds only `self.clusters`, `self.backends`, `self.tcp_fronts`,
/// `self.udp_fronts`, `self.http_fronts` and `self.https_fronts` — never
/// `self.certificates` — so that check could not see a certificate-map
/// corruption before this fix and still cannot see one after it. Nothing in
/// either debug or release builds covered `self.certificates` before this
/// changeset; that is precisely why #1404 could ship and sit there undetected.
/// `ConfigState::check_invariants` (the OTHER debug-only postcondition,
/// run inside `dispatch` itself) gained the missing coverage in the same
/// changeset instead: every `self.certificates[address]` bucket must be
/// non-empty, which in turn required fixing two further dangling-empty-
/// bucket paths this coverage surfaced — `remove_certificate` (did not
/// evict the address key when its last certificate was removed) and
/// `add_certificate` (could leave a bucket behind for a previously-absent
/// address on a rejected add). See `crates/command/src/state.rs`'s
/// `check_invariants` and its certificate regression tests.
/// This closes the internal partial-failure hazard #1404 was filed for. It
/// does NOT touch the separate hazard this function guards against — a
/// successful dispatch that zero workers ever acknowledge — which
/// `ReplaceCertificate` still carries, same as `AddCertificate`/
/// `RemoveCertificate` above.
pub(super) fn compute_rollback(request: &RequestType) -> Option<Request> {
    rollback_request(request)
}

/// sozu#1301 / sozu#1314: does the fan-out outcome justify reverting the
/// main-process `ConfigState` with the precomputed inverse of [`compute_rollback`]?
///
/// Two triggers, both requiring ZERO `Ok` answers — an entry a single worker
/// acknowledged might be good, and is NEVER rolled back:
///
/// - unanimous rejection (`!timed_out`): every worker the request was scattered
///   to answered `Failure`. The original sozu#1301 trigger, unchanged.
/// - timeout with zero acknowledgements (`timed_out`): not one of the answers
///   received before the deadline was an `Ok`, and there may have been no
///   answer at all. A worker that PANICS produces no synthetic `Failure` and
///   no `expected_responses` decrement, so
///   `has_finished` (`ok + errors >= expected`) never fires and the task only
///   ends through the event loop's timeout path; `errors > 0` alone therefore
///   cannot express "the fleet refused this". Skipping the revert here left the
///   main process permanently holding — and `SaveState` re-persisting — an entry
///   no worker ever acknowledged, which is exactly how one unpatched worker
///   panicking during a rolling upgrade commits a malformed frontend for good
///   (sozu#1314). The client is already told `Failure` on this same path, so
///   reverting keeps the authoritative state consistent with the reported
///   outcome. That holds order by order only when the reverts of orders on
///   one object run newest first: [`RollbackLedger`] holds an older revert
///   back until every newer order on its object has ended.
///
/// `expected == 0` (a local-only fan-out) is never a verdict about anything and
/// never reverts; it is unreachable through the timeout path anyway, since
/// `has_finished` is already true at `0 >= 0`.
///
/// A slow-but-healthy worker applies the request AFTER the deadline, and its late
/// answer is dropped. So the inverse goes to every worker that had not answered
/// ([`Unwind::silent`]): it follows the request on their channel, and they end up
/// without the entry, as the main process and the `Failure` that the client got say.
/// Between the two the worker has the entry for a moment.
///
/// The files that a cold start loads have no client: [`Origin`] says what undoes their
/// entries.
pub(super) fn should_rollback_fanout(
    timed_out: bool,
    expected: usize,
    ok: usize,
    errors: usize,
) -> bool {
    expected > 0 && ok == 0 && (errors > 0 || timed_out)
}

/// The claim of one order on the ledger. Unique for the life of the ledger,
/// so two orders with equal inverses (add, remove, add) never share one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RollbackTicket(u64);

/// What the fan-out of an order decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Verdict {
    /// the fan-out is still in flight
    Pending,
    /// at least one worker acknowledged the order, or nothing was owed
    Keep,
    /// no worker acknowledged the order
    Revert,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Owed {
    ticket: RollbackTicket,
    /// `None` when nothing undoes the order. It is there for the older ones on its
    /// object, which wait for its verdict.
    inverse: Option<Undo>,
    verdict: Verdict,
    /// The workers that got the order from the state of the main process.
    carriers: Vec<WorkerId>,
    /// The workers that had not answered the order when its time was over. It is still
    /// on their channel, and they apply it as soon as they go on. Those of a newer order
    /// that is undone are here too: this one is then undone on them after it. Absent from
    /// the ledger of a main process that did not keep them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    silent: Vec<WorkerId>,
}

impl Owed {
    /// The undo of this order is for `workers` too.
    fn is_late_on(&mut self, workers: &[WorkerId]) {
        self.silent.extend(workers);
        self.silent.sort_unstable();
        self.silent.dedup();
    }
}

/// An inverse [`RollbackLedger::settle`] released, to be dispatched to the
/// main process state in the order returned.
#[derive(Debug)]
pub(crate) struct Unwind {
    pub(crate) inverse: Undo,
    /// `true` when the inverse belongs to an older order than the one that
    /// settled, which had to wait for it
    pub(crate) deferred: bool,
    /// The workers that hold the order although none acknowledged it: they got it
    /// from the state of the main process while it was in flight.
    pub(crate) carriers: Vec<WorkerId>,
    /// The workers that had not answered the order when its time was over, and that may
    /// still apply it, or that undo a newer order on the same object.
    pub(crate) silent: Vec<WorkerId>,
}

impl Unwind {
    /// Take out what this undo has for the workers that `waits` names. `None` when it has
    /// nothing for them.
    pub(super) fn split_off(&mut self, waits: impl Fn(WorkerId) -> bool) -> Option<Self> {
        let take = |workers: &mut Vec<WorkerId>| -> Vec<WorkerId> {
            workers.extract_if(.., |worker| waits(*worker)).collect()
        };
        let (carriers, silent) = (take(&mut self.carriers), take(&mut self.silent));
        (!carriers.is_empty() || !silent.is_empty()).then(|| Self {
            inverse: self.inverse.to_owned(),
            deferred: self.deferred,
            carriers,
            silent,
        })
    }

    /// The workers that this undo is for.
    pub(super) fn workers(&self) -> impl Iterator<Item = WorkerId> + '_ {
        self.carriers.iter().chain(&self.silent).copied()
    }

    /// What a log line says about an inverse that waited for a newer order.
    pub(super) fn note(&self) -> &'static str {
        if self.deferred {
            " [released behind a newer order on the same object]"
        } else {
            ""
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct RollbackLedger {
    next_ticket: u64,
    /// per object, oldest order first
    stacks: HashMap<String, Vec<Owed>>,
    /// the object each live ticket is stacked under
    keys: HashMap<RollbackTicket, String>,
}

/// The ledger as an upgrade of the main process hands it over: the stacks, which
/// name every live ticket. Empty when it comes from a main process that kept the
/// ledger for itself.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct RollbackLedgerSnapshot {
    next_ticket: u64,
    stacks: HashMap<String, Vec<Owed>>,
}

impl RollbackLedger {
    pub(crate) fn snapshot(&self) -> RollbackLedgerSnapshot {
        RollbackLedgerSnapshot {
            next_ticket: self.next_ticket,
            stacks: self.stacks.clone(),
        }
    }

    /// The reverse of [`Self::snapshot`]. `None` when a ticket names two orders, or
    /// could name a second one later.
    pub(crate) fn restore(snapshot: RollbackLedgerSnapshot) -> Option<Self> {
        let RollbackLedgerSnapshot {
            next_ticket,
            stacks,
        } = snapshot;
        let mut keys = HashMap::new();
        for (key, stack) in &stacks {
            for owed in stack {
                let is_taken = keys.insert(owed.ticket, key.to_owned()).is_some();
                if is_taken || owed.ticket.0 >= next_ticket {
                    return None;
                }
            }
        }
        Some(Self {
            next_ticket,
            stacks,
            keys,
        })
    }

    /// Register an order the main process state has just accepted, with what
    /// restores the state as it was before the order.
    ///
    /// Call this in the order the orders are applied to the state: the stack
    /// of an object is its history. `None` when the inverse names no object
    /// the ledger stacks; such an order reverts on its own.
    pub(crate) fn owe_undo(&mut self, undo: Undo) -> Option<RollbackTicket> {
        let key = rollback_key(&undo.request)?;
        Some(self.stack(key, Some(undo)))
    }

    /// [`Self::owe_undo`], for an inverse that has no place to give back.
    #[cfg(test)]
    pub(crate) fn owe(&mut self, inverse: Request) -> Option<RollbackTicket> {
        self.owe_undo(inverse.into())
    }

    /// Register an order that the main process state has just accepted and that
    /// nothing undoes, on the listener that it changes, `key`. The older orders on
    /// this listener wait for its verdict, and stand if a worker acknowledges it.
    pub(crate) fn watch(&mut self, key: String) -> RollbackTicket {
        self.stack(key, None)
    }

    fn stack(&mut self, key: String, inverse: Option<Undo>) -> RollbackTicket {
        let ticket = RollbackTicket(self.next_ticket);
        self.next_ticket += 1;
        self.keys.insert(ticket, key.clone());
        self.stacks.entry(key).or_default().push(Owed {
            ticket,
            inverse,
            verdict: Verdict::Pending,
            carriers: Vec::new(),
            silent: Vec::new(),
        });
        debug_assert_eq!(
            self.keys.len(),
            self.stacks.values().map(Vec::len).sum::<usize>(),
            "every live ticket sits in exactly one stack"
        );
        ticket
    }

    /// The cluster `cluster_id` was removed, which nothing undoes: its frontends
    /// went with it, and the undo of an older removal must not bring one back. That
    /// of an older replacement must not either: it only takes the new frontend away.
    pub(crate) fn cluster_removed(&mut self, cluster_id: &str) {
        for owed in self.stacks.values_mut().flatten() {
            if let Some(inverse) = &mut owed.inverse {
                inverse.drop_replaced_frontend_of(cluster_id);
            }
            owed.inverse
                .take_if(|inverse| adds_a_frontend_to(&inverse.request, cluster_id));
        }
    }

    /// The worker `worker_id` starts from the state of the main process, with every
    /// order in it that may still be undone.
    pub(crate) fn worker_started(&mut self, worker_id: WorkerId) {
        self.carry(worker_id, |_| true);
    }

    /// The worker `worker_id` is made to listen on every listener that the state of
    /// the main process holds active, those included whose activation may still be
    /// undone.
    pub(crate) fn worker_listens(&mut self, worker_id: WorkerId) {
        self.carry(worker_id, |inverse| {
            matches!(
                inverse.request_type,
                Some(RequestType::DeactivateListener(_))
            )
        });
    }

    /// The worker `worker_id` now holds the orders that may still be undone and
    /// whose inverse satisfies `is_held`.
    fn carry(&mut self, worker_id: WorkerId, is_held: impl Fn(&Request) -> bool) {
        for owed in self.stacks.values_mut().flatten() {
            let is_held = (owed.inverse.as_ref()).is_some_and(|inverse| is_held(&inverse.request));
            if owed.verdict != Verdict::Keep && is_held && !owed.carriers.contains(&worker_id) {
                owed.carriers.push(worker_id);
            }
        }
    }

    /// Settle the claim an ended order holds, with the verdict of
    /// [`should_rollback_fanout`] as `revert`, and return the inverses that may
    /// be dispatched to the main process state now, newest first. `silent` names the
    /// workers that had not answered the order: its undo is for them too, now or when it
    /// is released.
    ///
    /// An order with no claim (no inverse, or received without one from the main
    /// process that this one replaced) reverts on its own.
    pub(super) fn settle_order(
        &mut self,
        ticket: Option<RollbackTicket>,
        inverse: Option<&Request>,
        revert: bool,
        silent: &[WorkerId],
    ) -> Vec<Unwind> {
        match ticket {
            Some(ticket) => {
                self.left_unanswered(ticket, silent);
                self.settle(ticket, revert)
            }
            None => inverse
                .filter(|_| revert)
                .map(|inverse| {
                    vec![Unwind {
                        inverse: inverse.clone().into(),
                        deferred: false,
                        carriers: Vec::new(),
                        silent: silent.to_vec(),
                    }]
                })
                .unwrap_or_default(),
        }
    }

    /// The order that holds `ticket` ends, and the workers `silent` have not answered it.
    fn left_unanswered(&mut self, ticket: RollbackTicket, silent: &[WorkerId]) {
        let stack = (self.keys.get(&ticket)).and_then(|key| self.stacks.get_mut(key));
        let mut stack = stack.into_iter().flatten();
        if let Some(owed) = stack.find(|owed| owed.ticket == ticket) {
            owed.is_late_on(silent);
        }
    }

    /// Record the verdict of an order's fan-out and return the inverses that
    /// may now run, newest first. `revert` is `should_rollback_fanout`.
    ///
    /// An unknown ticket (already released) releases nothing.
    pub(crate) fn settle(&mut self, ticket: RollbackTicket, revert: bool) -> Vec<Unwind> {
        let Some(key) = self.keys.get(&ticket).cloned() else {
            debug_assert!(false, "a rollback ticket settles exactly once");
            return Vec::new();
        };
        let Some(stack) = self.stacks.get_mut(&key) else {
            debug_assert!(false, "a live rollback ticket always has its stack");
            return Vec::new();
        };
        let Some(settled) = stack.iter_mut().find(|owed| owed.ticket == ticket) else {
            debug_assert!(false, "a live rollback ticket is always in its stack");
            return Vec::new();
        };
        debug_assert_eq!(
            settled.verdict,
            Verdict::Pending,
            "a rollback ticket settles exactly once"
        );
        settled.verdict = if revert {
            Verdict::Revert
        } else {
            Verdict::Keep
        };

        // Walk from the newest order to the oldest. `blocked`: a newer order
        // is still in flight. `superseded`: a newer order was kept. `late`: the
        // workers that are told to undo a newer order. Such a worker may have
        // refused that order because it had refused this one: only the undo of
        // the oldest order leaves it with the object of the main process.
        let mut unwind = Vec::new();
        let mut resolved = vec![false; stack.len()];
        let mut blocked = false;
        let mut superseded = false;
        let mut late = Vec::new();
        for (index, owed) in stack.iter_mut().enumerate().rev() {
            owed.is_late_on(&late);
            match owed.verdict {
                Verdict::Pending => blocked = true,
                Verdict::Keep => superseded = true,
                Verdict::Revert if superseded => resolved[index] = true,
                Verdict::Revert if blocked => {}
                Verdict::Revert => {
                    resolved[index] = true;
                    late.clone_from(&owed.silent);
                    unwind.extend(owed.inverse.clone().map(|inverse| Unwind {
                        inverse,
                        deferred: owed.ticket != ticket,
                        carriers: owed.carriers.clone(),
                        silent: owed.silent.clone(),
                    }));
                }
            }
        }

        // What stays: every order in flight, every revert still waiting for a
        // newer order, and a kept order for as long as an older one is in
        // flight (that one is superseded when it ends).
        let mut older_in_flight = false;
        let mut retained = Vec::with_capacity(stack.len());
        for (index, owed) in stack.drain(..).enumerate() {
            let retain = match owed.verdict {
                Verdict::Pending => {
                    older_in_flight = true;
                    true
                }
                Verdict::Keep => older_in_flight,
                Verdict::Revert => !resolved[index],
            };
            if retain {
                retained.push(owed);
            } else {
                self.keys.remove(&owed.ticket);
            }
        }
        if retained.is_empty() {
            self.stacks.remove(&key);
        } else {
            *stack = retained;
        }
        debug_assert_eq!(
            self.keys.len(),
            self.stacks.values().map(Vec::len).sum::<usize>(),
            "every live ticket sits in exactly one stack"
        );
        // An order that is kept supersedes the older reverts, it never frees
        // one: only a revert can release an inverse.
        debug_assert!(
            revert || unwind.is_empty(),
            "a kept order must not release an inverse"
        );
        unwind
    }

    /// Between two calls, a stack is the history of one object, and each order
    /// on it is still there for a reason.
    #[cfg(debug_assertions)]
    pub(super) fn check_invariants(&self) {
        let in_flight =
            |orders: &[Owed]| orders.iter().any(|owed| owed.verdict == Verdict::Pending);
        let mut tickets = 0;
        for (key, stack) in &self.stacks {
            tickets += stack.len();
            debug_assert!(!stack.is_empty(), "an object nobody changes has no stack");
            debug_assert!(
                stack.is_sorted_by(|older, newer| older.ticket.0 < newer.ticket.0),
                "a stack holds its orders oldest first"
            );
            for (index, owed) in stack.iter().enumerate() {
                debug_assert_eq!(
                    self.keys.get(&owed.ticket),
                    Some(key),
                    "a live ticket names the stack it sits in"
                );
                let (older, newer) = (&stack[..index], &stack[index + 1..]);
                match owed.verdict {
                    Verdict::Pending => {}
                    Verdict::Keep => debug_assert!(
                        in_flight(older),
                        "a kept order stays only to supersede an older one"
                    ),
                    Verdict::Revert => debug_assert!(
                        in_flight(newer) && newer.iter().all(|owed| owed.verdict != Verdict::Keep),
                        "a revert waits for a newer order in flight, and for nothing else"
                    ),
                }
            }
        }
        debug_assert_eq!(
            self.keys.len(),
            tickets,
            "every live ticket sits in exactly one stack"
        );
    }

    /// Whether something undoes the order that holds `ticket`.
    fn has_inverse(&self, ticket: RollbackTicket) -> bool {
        self.keys
            .get(&ticket)
            .and_then(|key| self.stacks.get(key))
            .is_some_and(|stack| {
                stack
                    .iter()
                    .any(|owed| owed.ticket == ticket && owed.inverse.is_some())
            })
    }

    /// The object of the order that holds `ticket`.
    fn object(&self, ticket: RollbackTicket) -> Option<&str> {
        self.keys.get(&ticket).map(String::as_str)
    }

    /// Whether an order on `object` can still be undone: it is in flight, or its undo
    /// waits for a newer one to end.
    pub(super) fn can_be_undone(&self, object: &str) -> bool {
        (self.stacks.get(object).into_iter().flatten())
            .any(|owed| owed.verdict != Verdict::Keep && owed.inverse.is_some())
    }

    /// How many orders still hold a claim.
    pub(crate) fn live_tickets(&self) -> usize {
        self.keys.len()
    }
}

/// Whether `request` adds a frontend that routes to the cluster `cluster_id` alone.
///
/// One that several clusters share comes back whole when its removal is undone
/// (sozu-proxy/sozu#2009): the others still serve it, and the share of the removed one
/// answers 503 until the frontend is replaced.
fn adds_a_frontend_to(request: &Request, cluster_id: &str) -> bool {
    let cluster = match &request.request_type {
        Some(
            RequestType::AddHttpFrontend(front)
            | RequestType::AddHttpFrontendWithSilentClose(front)
            | RequestType::AddHttpFrontendWithAnswer(front)
            | RequestType::AddHttpFrontendWithPriority(front)
            | RequestType::AddHttpFrontendWithExtendedRedirect(front)
            | RequestType::AddHttpFrontendWithHeaderPredicates(front)
            | RequestType::AddHttpsFrontend(front)
            | RequestType::AddHttpsFrontendWithSilentClose(front)
            | RequestType::AddHttpsFrontendWithAnswer(front)
            | RequestType::AddHttpsFrontendWithPriority(front)
            | RequestType::AddHttpsFrontendWithExtendedRedirect(front)
            | RequestType::AddHttpsFrontendWithHeaderPredicates(front),
        ) => front.cluster_id.as_deref(),
        Some(RequestType::AddTcpFrontend(front)) => Some(front.cluster_id.as_str()),
        Some(RequestType::AddUdpFrontend(front)) => Some(front.cluster_id.as_str()),
        _ => None,
    };
    cluster == Some(cluster_id)
}

/// sozu#1313: response accounting for the two BULK apply paths.
///
/// `load_state` and `load_static_config` scatter hundreds of INDEPENDENT
/// entries onto a SINGLE task, so the fleet-wide `ok`/`errors` tally of a
/// [`DefaultGatherer`] says nothing about any particular entry: one entry every
/// worker rejected is invisible behind a hundred entries they accepted. The
/// main process therefore kept — and `SaveState` re-persisted — entries no
/// worker ever acknowledged, and the poisoned file re-injected them on the next
/// replay.
///
/// This gatherer keeps the `DefaultGatherer` behaviour verbatim (it owns one)
/// and adds a per-entry breakdown keyed by the scatter `request_id`, plus the
/// inverse request from [`compute_rollback`] captured while the request is
/// still in hand. [`Self::settle`] then judges each entry on its own: with
/// [`should_rollback_fanout`], as the live fan-out does, but on fewer answers
/// for the files of a cold start (see [`Origin`]).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct PerEntryGatherer {
    /// fleet-wide tally, `has_finished` and the response log
    pub(super) inner: DefaultGatherer,
    /// per scatter `request_id` breakdown
    pub(super) entries: BTreeMap<usize, ScatteredEntry>,
}

/// What one entry of a bulk apply path scattered, and what came back for it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct ScatteredEntry {
    pub(super) expected: usize,
    pub(super) ok: usize,
    pub(super) errors: usize,
    /// those of `errors` that stand for a worker that closed before it answered
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(super) lost: usize,
    /// inverse of the scattered request; `None` when it has no unambiguous one
    /// (see [`compute_rollback`])
    pub(super) rollback: Option<Request>,
    /// the claim of this entry on [`Server::rollbacks`]. Absent from the snapshot
    /// of a main process that did not hand it over: the entry reverts on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ticket: Option<RollbackTicket>,
    /// the workers that have not answered, once the time of the task is over
    #[serde(skip)]
    silent: Vec<WorkerId>,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// Who asked for a bulk apply path, which decides what undoes an entry that no worker
/// accepted, beside the explicit refusal of one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    /// A client, which is told that the entry failed: a worker that died before it
    /// answered, and the end of the time, undo the entry too.
    Client,
    /// The saved state of a cold start: the end of the time undoes it too. A dead worker
    /// refused nothing, and the one that takes its place needs the entry.
    SavedState,
    /// The configuration file of a cold start: nothing else. A worker that is only slow
    /// applies the entry late.
    ConfigurationFile,
}

/// The type and the address of the listener that `inverse` removes, or that serves the
/// frontend that it removes.
fn listener_of(inverse: &Request) -> Option<(ListenerType, SocketAddress)> {
    match inverse.request_type.as_ref()? {
        RequestType::RemoveListener(remove) => {
            Some((ListenerType::try_from(remove.proxy).ok()?, remove.address))
        }
        RequestType::RemoveHttpFrontend(front)
        | RequestType::RemoveHttpFrontendWithHeaderPredicates(front) => {
            Some((ListenerType::Http, front.address))
        }
        RequestType::RemoveHttpsFrontend(front)
        | RequestType::RemoveHttpsFrontendWithHeaderPredicates(front) => {
            Some((ListenerType::Https, front.address))
        }
        RequestType::RemoveTcpFrontend(front) => Some((ListenerType::Tcp, front.address)),
        RequestType::RemoveUdpFrontend(front) => Some((ListenerType::Udp, front.address)),
        _ => None,
    }
}

impl ScatteredEntry {
    /// Whether the answers undo this entry of a task that is over.
    ///
    /// Without an inverse there is nothing to keep, and the entry must not stand for an
    /// acceptance: the older orders on its listener would never be undone.
    fn is_refused(&self, has_inverse: bool, timed_out: bool, origin: Origin) -> bool {
        debug_assert!(
            self.lost <= self.errors && self.errors <= self.expected,
            "a lost worker owed an answer, and counts as an error"
        );
        let (lost, timed_out) = match origin {
            _ if !has_inverse => (0, timed_out),
            Origin::Client => (0, timed_out),
            Origin::SavedState => (self.lost, timed_out),
            Origin::ConfigurationFile => (self.lost, false),
        };
        should_rollback_fanout(
            timed_out,
            self.expected.saturating_sub(lost),
            self.ok,
            self.errors.saturating_sub(lost),
        )
    }

    fn adds_a_listener(&self) -> bool {
        matches!(
            (self.rollback.as_ref()).and_then(|inverse| inverse.request_type.as_ref()),
            Some(RequestType::RemoveListener(_))
        )
    }
}

/// What [`PerEntryGatherer::settle`] decided.
pub(super) struct Settled<'a> {
    /// The inverses to dispatch now, in order, each with the entry whose end released it.
    pub(super) unwind: Vec<(&'a ScatteredEntry, Unwind)>,
    /// The entries that no worker accepted and that are not to be undone, each under its
    /// object on the [`RollbackLedger`], if it has one. That object can still go: the
    /// activation of a listener has no inverse, and the undo of the listener ends it.
    pub(super) unconfirmed: Vec<Option<String>>,
}

impl PerEntryGatherer {
    /// Settle every entry of a task that is over, reverted or kept, and return
    /// the inverses that may be dispatched now, with the entries that stay although no
    /// worker accepted them. An entry whose revert waits behind a newer order
    /// on its object is reverted when that order ends. The newest entry goes
    /// first, so that none of them waits for a later one of the same task.
    ///
    /// Same safety bound as the live fan-out: an entry at least one worker
    /// applied is never reverted, and an entry whose verb has no unambiguous
    /// inverse keeps today's best-effort behaviour. A frontend that no worker accepted
    /// goes with its listener: every worker will refuse it.
    pub(super) fn settle(
        &self,
        ledger: &mut RollbackLedger,
        timed_out: bool,
        origin: Origin,
    ) -> Settled<'_> {
        let refused_listeners = self.refused_listeners(timed_out, origin);
        let (mut unwind, mut unconfirmed) = (Vec::new(), Vec::new());
        for entry in self.entries.values().rev() {
            let has_inverse = match entry.ticket {
                Some(ticket) => ledger.has_inverse(ticket),
                None => entry.rollback.is_some(),
            };
            let lost_its_listener = || {
                (entry.rollback.as_ref())
                    .and_then(listener_of)
                    .is_some_and(|listener| refused_listeners.contains(&listener))
            };
            let is_unconfirmed = entry.expected > 0 && entry.ok == 0;
            let revert = entry.is_refused(has_inverse, timed_out, origin)
                || (is_unconfirmed && lost_its_listener());
            // The removal of its cluster takes the inverse of a frontend away with it.
            if is_unconfirmed && !(revert && (has_inverse || entry.rollback.is_some())) {
                let object = entry.ticket.and_then(|ticket| ledger.object(ticket));
                unconfirmed.push(object.map(ToOwned::to_owned));
            }
            // Every entry settles its claim, reverted or kept: a newer order on
            // the same object may be waiting for it, and this entry's own
            // revert may have to wait for one.
            unwind.extend(
                ledger
                    .settle_order(entry.ticket, entry.rollback.as_ref(), revert, &entry.silent)
                    .into_iter()
                    .map(|unwound| (entry, unwound)),
            );
        }
        Settled {
            unwind,
            unconfirmed,
        }
    }

    /// Whether no worker acknowledged one of the changes of a task that is over, also
    /// when its revert waits behind a newer order.
    pub(super) fn has_refused_change(&self, timed_out: bool, origin: Origin) -> bool {
        self.entries
            .values()
            .any(|entry| entry.rollback.is_some() && entry.is_refused(true, timed_out, origin))
    }

    /// The addresses, per type, where every listener of this task is refused.
    fn refused_listeners(
        &self,
        timed_out: bool,
        origin: Origin,
    ) -> Vec<(ListenerType, SocketAddress)> {
        let (refused, others): (Vec<_>, Vec<_>) = self
            .entries
            .values()
            .filter(|entry| entry.adds_a_listener())
            .partition(|entry| entry.is_refused(true, timed_out, origin));
        let at = |entries: Vec<&ScatteredEntry>| -> Vec<_> {
            entries
                .into_iter()
                .filter_map(|entry| entry.rollback.as_ref().and_then(listener_of))
                .collect()
        };
        let others = at(others);
        let mut refused = at(refused);
        refused.retain(|listener| !others.contains(listener));
        refused
    }
}

impl Gatherer for PerEntryGatherer {
    fn inc_expected_responses(&mut self, count: usize) {
        self.inner.inc_expected_responses(count);
    }

    fn adopt_rollback_ticket(&mut self, request_id: usize, ticket: RollbackTicket) -> bool {
        let entry = self.entries.entry(request_id).or_default();
        // One claim per entry: an entry scattered again keeps the first.
        if entry.ticket.is_some() {
            return false;
        }
        entry.ticket = Some(ticket);
        true
    }

    fn take_rollback_tickets(&mut self) -> Vec<RollbackTicket> {
        self.entries
            .values_mut()
            .filter_map(|entry| entry.ticket.take())
            .collect()
    }

    fn on_worker_lost(&mut self, request_id: usize) {
        self.entries.entry(request_id).or_default().lost += 1;
    }

    fn on_worker_silent(&mut self, request_id: usize, worker_id: WorkerId) {
        let entry = self.entries.entry(request_id).or_default();
        entry.silent.push(worker_id);
    }

    fn has_finished(&self) -> bool {
        self.inner.has_finished()
    }

    fn on_scatter(&mut self, request_id: usize, worker_count: usize, request: &Request) {
        let entry = self.entries.entry(request_id).or_default();
        let expected_before = entry.expected;
        entry.expected += worker_count;
        // The bulk paths allocate a fresh `request_id` per entry, so the first
        // scatter is the one that carries the request. Keeping the first
        // inverse also keeps this idempotent if an entry is ever re-scattered.
        if entry.rollback.is_none() {
            entry.rollback = request.request_type.as_ref().and_then(compute_rollback);
        }
        // INVARIANT: the per-entry budget advances by exactly `worker_count`,
        // in lockstep with the fleet-wide one. A drift either way would make
        // `should_rollback_fanout` read a fan-out that never happened.
        debug_assert_eq!(
            self.entries[&request_id].expected,
            expected_before + worker_count,
            "on_scatter must grow the per-entry budget by exactly worker_count"
        );
        self.inner.inc_expected_responses(worker_count);
    }

    fn on_message(
        &mut self,
        server: &mut Server,
        client: &mut OptionalClient,
        worker_id: WorkerId,
        message: WorkerResponse,
    ) {
        // Attribute BEFORE handing the message to the inner gatherer, which
        // consumes it. The id is the one `scatter_on` built, so its last
        // segment is the entry index.
        match parse_scatter_request_id(&message.id) {
            Some((_, _, request_index)) => {
                let entry = self.entries.entry(request_index).or_default();
                match ResponseStatus::try_from(message.status) {
                    Ok(ResponseStatus::Ok) => entry.ok += 1,
                    Ok(ResponseStatus::Failure) => {
                        entry.errors += 1;
                        // One line per rejection, before the tally decides
                        // the rollback: the worker message is already
                        // redacted on its side, so it is safe to relay.
                        warn!(
                            "worker {} rejected replay entry {}: {}",
                            worker_id, request_index, message.message
                        );
                    }
                    // Processing is not terminal, an undecodable status is
                    // reported by the inner gatherer.
                    Ok(ResponseStatus::Processing) | Err(_) => {}
                }
            }
            // Never reached for a response to a scattered request; an
            // unattributable answer still counts fleet-wide below, it just
            // cannot protect its entry from the rollback.
            None => warn!("could not attribute a worker response to a replay entry"),
        }
        self.inner.on_message(server, client, worker_id, message);
    }
}

#[cfg(test)]
mod predicate_tests {
    //! sozu#1314: the sozu#1301 rollback safety-net must also fire when the
    //! scatter TIMES OUT with zero worker acknowledgements — a worker that
    //! panics answers nothing at all, so `errors` alone never proves the
    //! fleet refused the change.
    //!
    //! `WorkerTask::on_finish` needs a real `&mut Server` and the timeout
    //! itself lives in the event loop, so the guarantee is composed of two
    //! locked properties: `handle_finishing_task_forwards_timed_out_flag`
    //! (crates/bin/src/command/server.rs) pins the propagation of `timed_out` down
    //! to `on_finish`, and the exhaustive cases below pin the decision the
    //! flag feeds. Same pattern as sozu#1301, where only `compute_rollback`
    //! is unit-tested.
    //!
    //! To SEE THESE RED (regression proof): restore the pre-fix body of
    //! [`super::should_rollback_fanout`],
    //! `!timed_out && expected > 0 && ok == 0 && errors > 0` — the two
    //! rolls-back-on-timeout expectations below then fail.
    use super::should_rollback_fanout;

    #[test]
    fn unanimous_rejection_still_rolls_back() {
        // sozu#1301, unchanged: every scattered worker answered Failure.
        assert!(
            should_rollback_fanout(false, 3, 0, 3),
            "a unanimous rejection must still revert the main-process commit"
        );
    }

    #[test]
    fn timeout_with_no_answer_at_all_rolls_back() {
        // The incident shape: a single worker panics on the malformed
        // hostname, produces no synthetic Failure and no expected_responses
        // decrement, and the task ends through the timeout path.
        assert!(
            should_rollback_fanout(true, 1, 0, 0),
            "a scatter that timed out with zero answers must revert the commit"
        );
    }

    #[test]
    fn timeout_with_only_failures_rolls_back() {
        // The rolling-upgrade shape of sozu#1314: the patched workers answer
        // Failure, the unpatched one panics and stays silent until timeout.
        assert!(
            should_rollback_fanout(true, 3, 0, 2),
            "a timeout whose received answers are all failures must revert the commit"
        );
    }

    #[test]
    fn any_acknowledgement_prevents_a_rollback() {
        // `ok == 0` is the safety bound: an entry at least one worker applied
        // is never reverted, timeout or not — reverting it would diverge the
        // main process from the workers that accepted it.
        for (timed_out, expected, ok, errors) in
            [(false, 3, 1, 2), (true, 3, 1, 0), (true, 3, 1, 2)]
        {
            assert!(
                !should_rollback_fanout(timed_out, expected, ok, errors),
                "an entry acknowledged by a worker must never be rolled back \
                 (timed_out={timed_out}, expected={expected}, ok={ok}, errors={errors})"
            );
        }
    }

    #[test]
    fn a_clean_fanout_never_rolls_back() {
        assert!(
            !should_rollback_fanout(false, 3, 0, 0),
            "a fan-out that neither failed nor timed out must not be reverted"
        );
    }

    #[test]
    fn a_local_only_fanout_never_rolls_back() {
        // expected == 0 means nothing was scattered; there is no fleet verdict
        // to act on. Unreachable through the timeout path anyway (has_finished
        // is true at 0 >= 0), but the predicate stays safe on its own.
        for timed_out in [false, true] {
            assert!(
                !should_rollback_fanout(timed_out, 0, 0, 0),
                "a local-only fan-out must not be reverted (timed_out={timed_out})"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use sozu_command_lib::proto::command::{
        PathRule, RequestHttpFrontend, RulePosition, SocketAddress, request::RequestType,
    };

    use super::*;

    pub(super) fn frontend(hostname: &str) -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: Some("cluster_1".to_owned()),
            hostname: hostname.to_owned(),
            path: PathRule::prefix("/".to_owned()),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            position: RulePosition::Tree.into(),
            ..Default::default()
        }
    }

    /// The inverse of an add: the removal of what it added.
    fn undo_add(hostname: &str) -> Request {
        RequestType::remove_http_frontend(frontend(hostname)).into()
    }

    /// The inverse of a removal: the add of what it removed.
    fn undo_remove(hostname: &str) -> Request {
        RequestType::add_http_frontend(frontend(hostname)).into()
    }

    fn released(unwind: &[Unwind]) -> Vec<&Request> {
        unwind
            .iter()
            .map(|unwound| &unwound.inverse.request)
            .collect()
    }

    /// An order alone on its object is undone at once and leaves no claim
    /// behind: the behaviour before the ledger existed.
    ///
    /// TO SEE THIS RED: delete the `unwind.push(Unwind { .. })` statement of
    /// the last `Verdict::Revert` arm of `RollbackLedger::settle`: the
    /// assertion on the released inverse finds `[]`.
    #[test]
    fn an_order_alone_on_its_object_reverts_at_once() {
        let mut ledger = RollbackLedger::default();
        let ticket = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");
        let unwind = ledger.settle(ticket, true);
        assert_eq!(released(&unwind), vec![&undo_add("a.example.com")]);
        assert!(!unwind[0].deferred);
        assert_eq!(ledger.live_tickets(), 0, "a settled order holds no claim");
    }

    /// A kept order releases nothing, and leaves no claim either.
    ///
    /// TO SEE THIS RED: record the verdict as `Verdict::Revert` whatever
    /// `revert` says (`settled.verdict = Verdict::Revert;` in
    /// `RollbackLedger::settle`): the kept order releases its inverse and the
    /// debug assertion `a kept order must not release an inverse` fires.
    #[test]
    fn a_kept_order_releases_nothing() {
        let mut ledger = RollbackLedger::default();
        let ticket = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");
        assert!(ledger.settle(ticket, false).is_empty());
        assert_eq!(ledger.live_tickets(), 0);
    }

    /// Add, then remove, both unacknowledged and ending oldest first: the
    /// older revert waits for the newer one, and the two run newest first.
    ///
    /// TO SEE THIS RED: delete the `Verdict::Revert if blocked => {}` arm of
    /// `RollbackLedger::settle`: the first settle releases the older inverse
    /// at once and `the add cannot be undone while the removal after it is in
    /// flight` fails.
    #[test]
    fn an_older_revert_waits_for_the_newer_order_on_its_object() {
        let mut ledger = RollbackLedger::default();
        let add = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");
        let remove = ledger
            .owe(undo_remove("a.example.com"))
            .expect("a keyed inverse");

        assert!(
            ledger.settle(add, true).is_empty(),
            "the add cannot be undone while the removal after it is in flight"
        );
        let unwind = ledger.settle(remove, true);
        assert_eq!(
            released(&unwind),
            vec![&undo_remove("a.example.com"), &undo_add("a.example.com")],
            "newest first"
        );
        assert_eq!(
            unwind
                .iter()
                .map(|unwound| unwound.deferred)
                .collect::<Vec<_>>(),
            vec![false, true]
        );
        assert_eq!(ledger.live_tickets(), 0);
    }

    /// The mirror direction: remove, then add, ending oldest first.
    ///
    /// TO SEE THIS RED: the same mutation as for the test above, the
    /// `Verdict::Revert if blocked => {}` arm deleted:
    /// `ledger.settle(remove, true).is_empty()` fails.
    #[test]
    fn a_removal_and_the_add_after_it_unwind_newest_first() {
        let mut ledger = RollbackLedger::default();
        let remove = ledger
            .owe(undo_remove("a.example.com"))
            .expect("a keyed inverse");
        let add = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");

        assert!(ledger.settle(remove, true).is_empty());
        let unwind = ledger.settle(add, true);
        assert_eq!(
            released(&unwind),
            vec![&undo_add("a.example.com"), &undo_remove("a.example.com")]
        );
    }

    /// Add, remove, add: the first and the third order carry equal inverses,
    /// and each ticket still settles its own entry.
    ///
    /// TO SEE THIS RED: delete `self.next_ticket += 1;` from
    /// `RollbackLedger::stack`, so that every order gets the same ticket: the
    /// debug assertion `every live ticket sits in exactly one stack` fires
    /// (`left: 1, right: 2`).
    #[test]
    fn orders_with_equal_inverses_settle_independently() {
        let mut ledger = RollbackLedger::default();
        let first = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");
        let second = ledger
            .owe(undo_remove("a.example.com"))
            .expect("a keyed inverse");
        let third = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");
        assert_ne!(first, third);

        assert!(ledger.settle(third, false).is_empty());
        assert!(
            ledger.settle(first, true).is_empty(),
            "the third order was kept, the second is still in flight"
        );
        let unwind = ledger.settle(second, true);
        assert!(
            unwind.is_empty(),
            "a kept newer order supersedes both older reverts: {unwind:?}"
        );
        assert_eq!(ledger.live_tickets(), 0);
    }

    /// The next main process gets the ledger as it is, and refuses one where a ticket
    /// names two orders, or could name a second one later: one of them would then
    /// settle the claim of the other.
    ///
    /// TO SEE THIS RED: return `Some` whatever the tickets are in
    /// [`RollbackLedger::restore`].
    #[test]
    fn a_ledger_whose_tickets_can_name_two_orders_is_refused() {
        let mut ledger = RollbackLedger::default();
        let ticket = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");
        ledger
            .owe(undo_add("b.example.com"))
            .expect("a keyed inverse");
        let snapshot = serde_json::to_value(ledger.snapshot()).expect("the payload");
        let restore = |snapshot: serde_json::Value| {
            RollbackLedger::restore(serde_json::from_value(snapshot).expect("the payload"))
        };

        let mut restored = restore(snapshot.to_owned()).expect("the ledger is sound");
        assert_eq!(restored.live_tickets(), 2);
        let unwind = restored.settle(ticket, true);
        assert_eq!(released(&unwind), vec![&undo_add("a.example.com")]);

        let mut reused = snapshot.to_owned();
        reused["next_ticket"] = 1.into();
        assert!(restore(reused).is_none(), "the next order takes ticket 1");

        let mut shared = snapshot;
        for stack in shared["stacks"]
            .as_object_mut()
            .expect("the stacks")
            .values_mut()
        {
            stack[0]["ticket"] = 0.into();
        }
        assert!(restore(shared).is_none(), "both orders hold ticket 0");
    }

    /// The log tells the inverse that waited for a newer order from the one that
    /// ran when its own order ended.
    ///
    /// TO SEE THIS RED: negate the condition of [`Unwind::note`].
    #[test]
    fn the_log_says_which_inverse_had_to_wait() {
        let note = |deferred| {
            let inverse = undo_add("a.example.com").into();
            Unwind {
                inverse,
                deferred,
                carriers: Vec::new(),
                silent: Vec::new(),
            }
            .note()
        };
        assert_eq!(note(false), "");
        assert_eq!(
            note(true),
            " [released behind a newer order on the same object]"
        );
    }

    /// An undo that some of its workers wait for goes on for the others. Each worker keeps
    /// the place it had: one that never answered the order may refuse to undo it.
    ///
    /// TO SEE THIS RED: in [`Unwind::split_off`], put the carriers with the workers that
    /// said nothing.
    #[test]
    fn an_undo_is_split_between_its_workers() {
        let mut undo = Unwind {
            inverse: undo_add("a.example.com").into(),
            deferred: true,
            carriers: vec![1, 2, 3],
            silent: vec![4, 5],
        };
        let whole = format!("{undo:?}");
        assert!(undo.split_off(|_| false).is_none());
        assert_eq!(format!("{undo:?}"), whole);

        let held = undo.split_off(|worker| [2, 5].contains(&worker));
        let held = held.expect("two workers wait");
        assert_eq!((held.carriers, held.silent), (vec![2], vec![5]));
        assert_eq!(held.inverse, undo.inverse);
        assert!(held.deferred);
        assert_eq!((&undo.carriers, &undo.silent), (&vec![1, 3], &vec![4]));
        assert!(undo.workers().eq([1, 3, 4]));
    }

    /// An order that was kept supersedes what is older on its object.
    ///
    /// TO SEE THIS RED: delete the `Verdict::Revert if superseded =>
    /// resolved[index] = true,` arm of `RollbackLedger::settle`: the older
    /// revert is released underneath the kept order and the debug assertion
    /// `a kept order must not release an inverse` fires.
    #[test]
    fn a_kept_newer_order_drops_the_older_revert() {
        let mut ledger = RollbackLedger::default();
        let add = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");
        let remove = ledger
            .owe(undo_remove("a.example.com"))
            .expect("a keyed inverse");

        assert!(ledger.settle(add, true).is_empty());
        assert!(
            ledger.settle(remove, false).is_empty(),
            "a worker acknowledged the removal: restoring the state before the add would undo it"
        );
        assert_eq!(ledger.live_tickets(), 0);
    }

    /// A kept order stays on the stack while an older order is in flight, so
    /// that order is superseded too when it ends unacknowledged.
    ///
    /// TO SEE THIS RED: replace `Verdict::Keep => older_in_flight,` with
    /// `Verdict::Keep => false,` in the retain loop of
    /// `RollbackLedger::settle`: the kept order leaves the stack at once and
    /// `the kept order marks the stack` fails (`left: 1, right: 2`).
    #[test]
    fn a_kept_order_supersedes_an_older_order_that_ends_later() {
        let mut ledger = RollbackLedger::default();
        let older = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");
        let newer = ledger
            .owe(undo_remove("a.example.com"))
            .expect("a keyed inverse");

        assert!(ledger.settle(newer, false).is_empty());
        assert_eq!(ledger.live_tickets(), 2, "the kept order marks the stack");
        assert!(ledger.settle(older, true).is_empty());
        assert_eq!(ledger.live_tickets(), 0);
    }

    /// A newer revert runs even while an older order is in flight: the older
    /// order's effect is what the state must go back to.
    ///
    /// TO SEE THIS RED: start the walk of `RollbackLedger::settle` with
    /// `let mut blocked = stack.iter().any(|owed| owed.verdict ==
    /// Verdict::Pending);`: the newer revert waits for the older order and
    /// the first assertion finds `[]` where the inverse of the removal is due.
    #[test]
    fn a_newer_revert_does_not_wait_for_an_older_order() {
        let mut ledger = RollbackLedger::default();
        let older = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");
        let newer = ledger
            .owe(undo_remove("a.example.com"))
            .expect("a keyed inverse");

        let unwind = ledger.settle(newer, true);
        assert_eq!(released(&unwind), vec![&undo_remove("a.example.com")]);
        assert_eq!(ledger.live_tickets(), 1);
        let unwind = ledger.settle(older, true);
        assert_eq!(released(&unwind), vec![&undo_add("a.example.com")]);
    }

    /// Orders on different objects never hold each other back.
    ///
    /// TO SEE THIS RED: key every order the same in `RollbackLedger::owe_undo`
    /// (`let key = rollback_key(&undo.request).map(|_| String::new())?;`): the
    /// revert of the first order waits for the second and `an order in flight
    /// on another object does not hold the revert back` fails.
    #[test]
    fn orders_on_different_objects_do_not_wait_for_each_other() {
        let mut ledger = RollbackLedger::default();
        let a = ledger
            .owe(undo_add("a.example.com"))
            .expect("a keyed inverse");
        let _b = ledger
            .owe(undo_add("b.example.com"))
            .expect("a keyed inverse");

        let unwind = ledger.settle(a, true);
        assert_eq!(
            released(&unwind),
            vec![&undo_add("a.example.com")],
            "an order in flight on another object does not hold the revert back"
        );
    }

    /// An inverse that names no object is not stacked: the order reverts on
    /// its own.
    ///
    /// TO SEE THIS RED: replace the `?` of `let key = rollback_key(&undo.request)?;`
    /// in `RollbackLedger::owe_undo` with `.unwrap_or_default()`: the inverse of a
    /// `Logging` request gets a ticket and `ledger.owe(..).is_none()` fails.
    #[test]
    fn an_inverse_without_an_object_is_not_stacked() {
        let mut ledger = RollbackLedger::default();
        assert!(
            ledger
                .owe(RequestType::Logging("info".to_owned()).into())
                .is_none()
        );
        assert_eq!(ledger.live_tickets(), 0);
    }

    /// An entry of a replay is one change to the state, however many times it is
    /// scattered: it keeps the inverse and the claim of the first time, and waits
    /// for the answers of every time. The JSON is what a main process hands over
    /// to the next one during an upgrade.
    ///
    /// TO SEE THIS RED: let a second scatter replace the inverse, the claim or
    /// the expected answers of [`ScatteredEntry`], or rename one of its fields.
    #[test]
    fn an_entry_scattered_twice_is_one_change_to_the_state() {
        let mut ledger = RollbackLedger::default();
        let [first, second] = ["a.example.com", "b.example.com"]
            .map(|hostname| ledger.owe(undo_add(hostname)).expect("a keyed inverse"));
        let mut gatherer = PerEntryGatherer::default();
        gatherer.on_scatter(7, 1, &undo_remove("a.example.com"));
        assert!(gatherer.adopt_rollback_ticket(7, first));
        gatherer.on_scatter(7, 2, &undo_remove("b.example.com"));
        assert!(!gatherer.adopt_rollback_ticket(7, second), "it has a claim");

        assert_eq!(
            serde_json::to_value(&gatherer).expect("a tally that can be handed over"),
            serde_json::json!({
                "inner": { "ok": 0, "errors": 0, "responses": [], "expected_responses": 3 },
                "entries": {
                    "7": {
                        "expected": 3,
                        "ok": 0,
                        "errors": 0,
                        "rollback": undo_add("a.example.com"),
                        "ticket": 0,
                    },
                },
            })
        );
        assert_eq!(gatherer.take_rollback_tickets(), [first]);
    }
}

#[cfg(test)]
pub(super) mod order_tests {
    //! An order no worker acknowledged, from the client that sends it to the
    //! state it leaves: the main process, its command channels and its tasks are
    //! the real ones, on a scripted clock.
    use std::{
        collections::BTreeMap,
        fs::File,
        io::Write,
        net::TcpListener,
        os::fd::AsRawFd,
        path::{Path, PathBuf},
        rc::Rc,
        time::Duration,
    };

    use mio::{Token, net::UnixStream};
    use nix::{sys::wait::WaitStatus, unistd::Pid};
    use serde_json::Value;
    use sozu_command_lib::{
        channel::Channel,
        config::Config,
        logging::{LOGGER, Logger},
        proto::command::{
            ActivateListener, Cluster, DeactivateListener, HeaderMatchKind, HeaderPredicate,
            HttpListenerConfig, ListenerType, MetricDetail, MetricDetailStatus, PathRule,
            RedirectPolicy, RemoveListener, ReplaceHttpFrontend, RequestHttpFrontend,
            RequestTcpFrontend, RequestUdpFrontend, Response, ResponseContent, ResponseStatus,
            RulePosition, RunState, SetMetricDetail, SocketAddress, SoftStop, Status,
            UpdateHttpListenerConfig, WeightedCluster, WorkerMetricDetailStatus, WorkerRequest,
            WorkerResponse, request::RequestType, response_content::ContentType,
        },
        ready::Ready,
        response::HttpFrontend,
        scm_socket::{Listeners, ScmSocket},
        state::ConfigState,
    };
    use sozu_lib::metrics::names;

    use super::{tests::frontend, *};
    use crate::command::{
        requests::{
            begin_stop, load_state, load_static_config, set_metric_detail_request, worker_request,
        },
        server::{CommandHub, HubError, PausedCommandHub, tests::read_gauge},
        sessions::extract_messages,
        system::{
            System,
            tests::{Scripted, WORKER_PID, scripted_hub},
        },
        tasks::TaskSnapshotError,
        upgrade::upgrade_worker,
    };

    /// How long the workers have to answer one order.
    const TIMEOUT: Duration = Duration::from_secs(10);

    /// What a replay adds to [`TIMEOUT`] for each of its entries.
    const PER_ENTRY: Duration = Duration::from_millis(10);

    /// The shortest time after a deadline.
    const TICK: Duration = Duration::from_nanos(1);

    /// A main process with one client, and workers that run and answer nothing
    /// but what a test makes them answer.
    pub(in crate::command) struct Supervised {
        system: Rc<Scripted>,
        pub(in crate::command) hub: CommandHub,
        pub(in crate::command) client: Token,
        peer: Channel<Request, Response>,
        pub(in crate::command) files: tempfile::TempDir,
        /// The other end of each handle on a worker, open as long as it runs.
        processes: Vec<UnixStream>,
    }

    impl Supervised {
        pub(in crate::command) fn with_workers(count: usize) -> Self {
            let (system, mut hub) = scripted_hub(Config {
                worker_timeout: 10,
                command_buffer_size: 4096,
                max_command_buffer_size: 65536,
                ..Config::default()
            });
            for _ in 0..count {
                hub.launch_new_worker(None)
                    .expect("the system launches a worker");
            }
            let (peer, accepted) = UnixStream::pair().expect("a client");
            hub.register_client(accepted);
            let client = hub.only_client_token();
            let mut supervised = Self {
                system,
                hub,
                client,
                peer: Channel::new(peer, 4096, 65536),
                files: tempfile::tempdir().expect("a temporary directory"),
                processes: Vec::new(),
            };
            for worker in 0..count {
                supervised.answer(worker, ResponseStatus::Ok);
            }
            assert!(
                supervised
                    .hub
                    .workers
                    .values()
                    .all(|worker| worker.run_state == RunState::Running),
                "each worker answered its first order"
            );
            supervised
        }

        /// The client sends `order`.
        pub(in crate::command) fn order(&mut self, order: RequestType) {
            let (server, client) = self
                .hub
                .get_client_mut(&self.client)
                .expect("the client is connected");
            worker_request(server, client, order);
        }

        /// The client loads a saved state that holds the objects `entries` add.
        pub(in crate::command) fn replay(&mut self, entries: &[RequestType]) {
            let saved = self.save(entries);
            self.load(&saved);
        }

        /// The file of a saved state that holds the objects `entries` add.
        fn save(&self, entries: &[RequestType]) -> PathBuf {
            let mut saved = ConfigState::new();
            for entry in entries {
                saved
                    .dispatch(&entry.to_owned().into())
                    .expect("the saved state holds the entry");
            }
            let path = self.files.path().join("saved.state");
            let mut file = File::create(&path).expect("the file of the saved state");
            let written = saved
                .write_requests_to_file(&mut file)
                .expect("the state is saved");
            assert_eq!(written, entries.len());
            path
        }

        /// The client loads a file that Sōzu did not save: it holds `entries`, in
        /// their order, and they may remove objects.
        fn replay_as_written(&mut self, entries: &[RequestType]) {
            let mut records = Vec::new();
            for entry in entries {
                let record = WorkerRequest::new("SAVE-0".to_owned(), entry.to_owned().into());
                records.extend(serde_json::to_vec(&record).expect("a record"));
                records.extend(b"\n\0");
            }
            let path = self.files.path().join("written.state");
            std::fs::write(&path, records).expect("the file");
            self.load(&path);
        }

        fn load(&mut self, saved: &Path) {
            let (server, client) = self
                .hub
                .get_client_mut(&self.client)
                .expect("the client is connected");
            load_state(server, Some(client), saved.to_str().expect("a UTF-8 path"));
        }

        /// The client reloads a configuration file whose content is `config`.
        pub(in crate::command) fn reload(&mut self, config: &str) {
            let path = self.files.path().join("sozu.toml");
            std::fs::write(&path, config).expect("the configuration file");
            let (server, client) = self
                .hub
                .get_client_mut(&self.client)
                .expect("the client is connected");
            let path = path.to_str().expect("a UTF-8 path");
            assert!(load_static_config(server, Some(client), Some(path)));
        }

        /// The configuration file of a cold start, whose content is `config`, goes to the
        /// workers.
        fn starts_with(&mut self, config: &str) {
            let path = self.files.path().join("sozu.toml");
            std::fs::write(&path, config).expect("the configuration file");
            self.hub.server.config =
                Config::load_from_path(path.to_str().expect("a UTF-8 path")).expect("it loads");
            load_static_config(&mut self.hub.server, None, None);
        }

        /// The orders that the worker launched in position `worker` received since
        /// the last call.
        pub(in crate::command) fn received(&mut self, worker: usize) -> Vec<WorkerRequest> {
            for session in self.hub.workers.values_mut() {
                session.update_readiness(Ready::WRITABLE);
                session.ready();
            }
            let (channel, _) = &mut self.system.launched.borrow_mut()[worker];
            channel.handle_events(Ready::READABLE);
            extract_messages(channel)
        }

        /// The worker launched in position `worker` gives `status` to every order
        /// it received since the last call.
        pub(in crate::command) fn answer(&mut self, worker: usize, status: ResponseStatus) {
            self.answer_with(worker, status, None);
        }

        /// The same, with `content` in each answer.
        fn answer_with(
            &mut self,
            worker: usize,
            status: ResponseStatus,
            content: Option<ResponseContent>,
        ) {
            let orders = self.received(worker);
            self.answer_all(worker, orders, status, content);
        }

        /// The worker launched in position `worker` gives `status` to `orders`.
        pub(in crate::command) fn answer_to(
            &mut self,
            worker: usize,
            orders: Vec<WorkerRequest>,
            status: ResponseStatus,
        ) {
            self.answer_all(worker, orders, status, None);
        }

        fn answer_all(
            &mut self,
            worker: usize,
            orders: Vec<WorkerRequest>,
            status: ResponseStatus,
            content: Option<ResponseContent>,
        ) {
            let id = u32::try_from(worker).expect("workers are numbered from zero");
            for order in orders {
                let answer = WorkerResponse {
                    id: order.id,
                    status: status.into(),
                    content: content.to_owned(),
                    ..WorkerResponse::default()
                };
                self.hub.handle_worker_response(id, answer);
            }
            self.wait(Duration::ZERO);
        }

        /// The next main process takes over what this one hands it.
        pub(in crate::command) fn upgraded(self) -> Self {
            self.upgraded_with(|_| {})
        }

        /// The same, where `edit` changes what is handed over.
        fn upgraded_with(mut self, edit: impl FnOnce(&mut Value)) -> Self {
            for worker in self.hub.workers.values_mut() {
                let (process, handle) = UnixStream::pair().expect("a handle on the worker");
                worker.exit_handle = Some(handle.into());
                self.processes.push(process);
            }
            let handed_over = self
                .hub
                .generate_upgrade_data(self.client)
                .expect("a snapshot");
            let handles = self
                .hub
                .workers
                .values_mut()
                .filter_map(|worker| worker.exit_handle.take())
                .collect();
            // The descriptors that the snapshot names now belong to the next one.
            std::mem::forget(self.hub);
            let mut handed_over = serde_json::to_value(handed_over).expect("the payload");
            edit(&mut handed_over);
            let handed_over = serde_json::from_value(handed_over).expect("the payload");
            let system = Rc::clone(&self.system) as Rc<dyn System>;
            let hub = CommandHub::prepare_with_system(system, handed_over, None, handles)
                .and_then(PausedCommandHub::activate)
                .expect("the next main process");
            Self { hub, ..self }
        }

        /// The clock moves, and the tasks that are over end.
        pub(in crate::command) fn wait(&mut self, duration: Duration) {
            self.system.advance(duration);
            self.hub.finish_ready_tasks(self.system.now());
        }

        /// Everything the client was told since the last call.
        fn answers(&mut self) -> Vec<Response> {
            let (_, client) = self
                .hub
                .get_client_mut(&self.client)
                .expect("the client is connected");
            client.channel.handle_events(Ready::WRITABLE);
            client.channel.run().expect("the answers leave");
            self.peer.handle_events(Ready::READABLE);
            extract_messages(&mut self.peer)
        }

        /// The last answer the client got, which ends one of its orders.
        pub(in crate::command) fn last_answer(&mut self) -> Response {
            let answer = self.answers().pop().expect("the client was answered");
            assert_ne!(answer.status, ResponseStatus::Processing as i32);
            answer
        }

        fn frontends(&self) -> usize {
            self.hub.state.count_frontends()
        }
    }

    fn add(hostname: &str) -> RequestType {
        RequestType::add_http_frontend(frontend(hostname))
    }

    fn remove(hostname: &str) -> RequestType {
        RequestType::remove_http_frontend(frontend(hostname))
    }

    /// A worker that hangs or that died with the order answers nothing. The
    /// order is undone when its time is over, not before, and its client is told
    /// that it failed.
    ///
    /// TO SEE THIS RED: give `should_rollback_fanout` `false` for `timed_out` in
    /// `WorkerTask::on_finish` (`crates/bin/src/command/requests.rs`). The state
    /// then keeps a frontend that no worker has, the defect of sozu#1314.
    #[test]
    fn a_live_order_nobody_answers_is_undone_when_its_time_is_over() {
        let mut main = Supervised::with_workers(1);
        main.order(add("a.example.com"));
        main.wait(TIMEOUT);
        assert_eq!(main.frontends(), 1, "the worker still has time");

        main.wait(TICK);
        assert_eq!(main.frontends(), 0);
        assert_eq!(read_gauge(names::configuration::FRONTENDS), Some(0));
        assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
        assert_eq!(main.hub.rollbacks.live_tickets(), 0);
    }

    /// The time of a live order is over: its client is told what each worker said, and
    /// how many said nothing. A failure used to read `0: OK`, or nothing at all, since
    /// it was only about the workers that had answered.
    ///
    /// TO SEE THIS RED: count the workers that answered in the message that
    /// `WorkerTask::on_finish` (`crates/bin/src/command/requests.rs`) adds, or drop
    /// it.
    #[test]
    fn a_client_is_told_how_many_workers_did_not_answer_in_time() {
        let mut main = Supervised::with_workers(4);
        main.order(add("a.example.com"));
        main.answer(0, ResponseStatus::Ok);
        main.answer(1, ResponseStatus::Failure);
        main.wait(TIMEOUT + TICK);

        let answer = main.last_answer();
        assert_eq!(answer.status, ResponseStatus::Failure as i32);
        assert_eq!(
            answer.message,
            "0: OK, 1: , 2 of 4 workers did not answer in time"
        );
    }

    /// Each worker holds its own lease on the detail of the metrics, and may refuse one
    /// that the others take. The client is told so, and which ones hold it: it still
    /// has to renew the lease there. The answer used to be a success.
    ///
    /// TO SEE THIS RED: call `finish_ok_with_content` whatever the workers answered in
    /// `SetMetricDetailTask::on_finish` (`crates/bin/src/command/requests.rs`), or
    /// `finish_failure`, which forgets the content.
    #[test]
    fn a_lease_that_a_worker_does_not_take_is_a_failure_that_names_the_holders() {
        let taken = WorkerMetricDetailStatus {
            configured: MetricDetail::DetailCluster.into(),
            effective: MetricDetail::DetailBackend.into(),
            previous_effective: MetricDetail::DetailCluster.into(),
            active_lease_count: 1,
        };
        let outcome_of = |verdicts: &[Option<ResponseStatus>]| {
            let mut main = Supervised::with_workers(verdicts.len());
            let (server, client) = main
                .hub
                .get_client_mut(&main.client)
                .expect("the client is connected");
            let lease = SetMetricDetail {
                client_id: "top:1:cafe".to_owned(),
                detail: Some(MetricDetail::DetailBackend.into()),
                ..SetMetricDetail::default()
            };
            set_metric_detail_request(server, client, lease);
            for (worker, verdict) in verdicts.iter().enumerate() {
                let content = ContentType::WorkerMetricDetailStatus(taken).into();
                match verdict {
                    Some(ResponseStatus::Ok) => {
                        main.answer_with(worker, ResponseStatus::Ok, Some(content));
                    }
                    Some(status) => main.answer(worker, *status),
                    None => main.wait(TIMEOUT + TICK),
                }
            }
            let answer = main.last_answer();
            let content = answer.content.to_owned();
            let Some(ContentType::MetricDetailStatus(MetricDetailStatus { workers, .. })) =
                content.and_then(|content| content.content_type)
            else {
                panic!("{answer:?} does not say who holds the lease");
            };
            assert!(workers.values().all(|holder| *holder == taken));
            let holders: Vec<_> = workers.into_keys().collect();
            (answer.status(), answer.message, holders.join(" "))
        };
        let (ok, failure) = (ResponseStatus::Ok, ResponseStatus::Failure);

        let (status, _, holders) = outcome_of(&[Some(ok), Some(ok)]);
        assert_eq!((status, holders.as_str()), (ok, "0 1"));

        let (status, message, holders) = outcome_of(&[Some(ok), Some(failure), None]);
        assert_eq!((status, holders.as_str()), (failure, "0"));
        assert_eq!(message, "0: OK, 1: , 1 of 3 workers did not answer in time");
    }

    /// A worker hangs. It answers neither the hard stop nor an order that a client sends
    /// after it, and the main process ends when the time of the stop is over, before that
    /// of the order. The client is told so before its connection closes, and told once:
    /// the time of the order can end while the main process waits for its clients to
    /// read. An order that comes meanwhile ends in the same way.
    ///
    /// TO SEE THIS RED: delete the call of `CommandHub::end_orders_in_flight` in
    /// `CommandHub::finish_ready_tasks` (`crates/bin/src/command/server.rs`). The last
    /// thing the client hears is then that its order is in progress. Or leave the orders
    /// in the table there: the first one is answered twice.
    #[test]
    fn an_order_in_flight_is_answered_when_the_main_process_stops() {
        let mut main = Supervised::with_workers(1);
        begin_stop(&mut main.hub.server, None, true);
        main.wait(TIMEOUT / 2);
        for (hostname, time_left) in [
            ("a.example.com", TIMEOUT / 2 + TICK),
            ("b.example.com", TICK),
        ] {
            main.order(add(hostname));
            main.wait(time_left);
            let answer = main.last_answer();
            assert_eq!(answer.status, ResponseStatus::Failure as i32);
            assert_eq!(
                answer.message,
                "The main process stops before every worker answered"
            );
            main.wait(TIMEOUT);
            assert_eq!(main.answers(), [], "it was answered");
        }
        assert!(!main.hub.run(), "the main process stops for good");
    }

    /// The verdict on a live order: undone as soon as every worker refused it,
    /// kept as soon as one worker accepted it. Its client is told that it failed
    /// in both cases, and nothing waits for the order any more.
    ///
    /// TO SEE THIS RED: exchange `ok` and `errors` in the call of
    /// `should_rollback_fanout` in `WorkerTask::on_finish`
    /// (`crates/bin/src/command/requests.rs`). The refused order is kept, the
    /// defect of sozu#1301.
    #[test]
    fn a_live_order_is_undone_if_every_worker_refused_it_and_kept_if_one_accepted_it() {
        for (first, kept) in [(ResponseStatus::Failure, 0), (ResponseStatus::Ok, 1)] {
            let mut main = Supervised::with_workers(2);
            main.order(add("a.example.com"));
            main.answer(0, first);
            assert_eq!(main.frontends(), 1, "a worker has not answered");

            main.answer(1, ResponseStatus::Failure);
            assert_eq!(main.frontends(), kept, "the first answer was {first:?}");
            assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
            assert_eq!(main.hub.rollbacks.live_tickets(), 0);
        }
    }

    /// A frontend with a priority that no worker took is undone like any other: a
    /// worker that predates the priority answers nothing to its verb. The client is
    /// told that the order failed, whether every worker refused it or none answered,
    /// and whether the client or a saved state gave it. One worker that took it keeps it
    /// (sozu-proxy/sozu#1963). A client that gives the priority on a verb that older
    /// workers decode changes nothing: the workers get it on the verb of its own.
    ///
    /// TO SEE THIS RED: take one of the two priority verbs out of its arm of
    /// `rollback_request` (`crates/command/src/state.rs`). The frontend stays in the
    /// state, and every worker started later routes with it. Or drop the
    /// `into_canonical` call in `Server::scatter_on_matching`
    /// (`crates/bin/src/command/server.rs`): the workers get the historical verb.
    #[test]
    fn an_add_with_a_priority_that_no_worker_took_is_undone() {
        let front = RequestHttpFrontend {
            priority: Some(10),
            ..frontend("a.example.com")
        };
        let http = RequestType::add_http_frontend(front.to_owned());
        assert!(matches!(http, RequestType::AddHttpFrontendWithPriority(_)));
        let https = RequestType::add_https_frontend(front.to_owned());
        assert!(matches!(
            https,
            RequestType::AddHttpsFrontendWithPriority(_)
        ));

        let (ok, failure) = (Some(ResponseStatus::Ok), Some(ResponseStatus::Failure));
        for (sent, add) in [
            (http.to_owned(), http.to_owned()),
            (RequestType::AddHttpFrontend(front.to_owned()), http),
            (https.to_owned(), https.to_owned()),
            (RequestType::AddHttpsFrontend(front), https),
        ] {
            for replayed in [false, true] {
                for (answers, kept) in [
                    ([failure, failure], 0),
                    ([None, None], 0),
                    ([failure, None], 0),
                    ([ok, failure], 1),
                    ([ok, None], 1),
                ] {
                    let mut main = Supervised::with_workers(2);
                    if replayed {
                        main.replay(std::slice::from_ref(&sent));
                    } else {
                        main.order(sent.to_owned());
                    }
                    assert_eq!(main.frontends(), 1, "the order is in flight");
                    for (worker, answer) in answers.into_iter().enumerate() {
                        let orders = main.received(worker);
                        assert_eq!(
                            orders
                                .iter()
                                .map(|order| order.content.request_type.to_owned())
                                .collect::<Vec<_>>(),
                            [Some(add.to_owned())],
                            "a worker gets the frontend on its own verb"
                        );
                        if let Some(status) = answer {
                            main.answer_to(worker, orders, status);
                        }
                    }
                    main.wait(TIMEOUT + PER_ENTRY + TICK);
                    let context = format!("{sent:?}, replayed: {replayed}, {answers:?}");
                    assert_eq!(main.frontends(), kept, "{context}");
                    assert_eq!(
                        main.last_answer().status,
                        ResponseStatus::Failure as i32,
                        "{context}"
                    );
                    assert_eq!(main.hub.rollbacks.live_tickets(), 0, "{context}");
                }
            }
        }
    }

    /// An order that was accepted settles its claim like any other, or it would
    /// hold back every older order on its object.
    ///
    /// TO SEE THIS RED: settle the claims of the reverted orders only, in
    /// `WorkerTask::on_finish` (`crates/bin/src/command/requests.rs`) or in
    /// [`PerEntryGatherer::settle`].
    #[test]
    fn an_accepted_order_settles_its_claim() {
        for replayed in [false, true] {
            let mut main = Supervised::with_workers(1);
            if replayed {
                main.replay(&[add("a.example.com"), add("b.example.com")]);
            } else {
                main.order(add("a.example.com"));
            }
            let sent = main.frontends();
            assert_eq!(main.hub.rollbacks.live_tickets(), sent);

            main.answer(0, ResponseStatus::Ok);
            assert_eq!(main.last_answer().status, ResponseStatus::Ok as i32);
            assert_eq!(main.frontends(), sent);
            assert_eq!(main.hub.rollbacks.live_tickets(), 0);
        }
    }

    /// An order that the state refuses changed nothing, so nothing is owed for
    /// it: no task would ever settle its claim.
    ///
    /// TO SEE THIS RED: register the claim before the state accepts the order,
    /// in `worker_request` or in `apply_saved_entry`
    /// (`crates/bin/src/command/requests.rs`).
    #[test]
    fn an_order_the_state_refuses_makes_no_claim() {
        for (replayed, status) in [(false, ResponseStatus::Failure), (true, ResponseStatus::Ok)] {
            let mut main = Supervised::with_workers(1);
            main.order(add("a.example.com"));
            main.answer(0, ResponseStatus::Ok);
            if replayed {
                main.replay(&[add("a.example.com")]);
            } else {
                main.order(add("a.example.com"));
            }
            main.wait(Duration::ZERO);
            assert_eq!(main.last_answer().status, status as i32);
            assert_eq!(main.frontends(), 1);
            assert_eq!(main.hub.rollbacks.live_tickets(), 0);
        }
    }

    /// Three unanswered orders on one frontend: a replay adds it, a client
    /// removes it, another replay adds it back. The last one to end undoes all
    /// three, newest first, and counts only its own entry: the count of the first
    /// replay is closed.
    ///
    /// TO SEE THIS RED: count every inverse that is dispatched in
    /// `revert_unacknowledged` (`crates/bin/src/command/requests.rs`), and not
    /// only those that are not `deferred`. The second replay then claims three
    /// reverts.
    #[test]
    fn a_replay_counts_only_the_entries_it_undid() {
        const SECOND: Duration = Duration::from_secs(1);

        let mut main = Supervised::with_workers(1);
        main.replay(&[add("a.example.com")]);
        main.wait(SECOND);
        main.order(remove("a.example.com"));
        main.wait(SECOND);
        main.replay(&[add("a.example.com")]);

        main.wait(TIMEOUT - SECOND);
        let first = main.last_answer();
        assert_eq!(first.status, ResponseStatus::Failure as i32);
        assert!(first.message.ends_with("reverted entries: 0"), "{first:?}");
        main.wait(TICK);
        assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
        assert_eq!(main.frontends(), 1, "the second replay is in flight");
        assert_eq!(main.hub.rollbacks.live_tickets(), 3);

        main.wait(SECOND + PER_ENTRY);
        let last = main.last_answer();
        assert_eq!(last.status, ResponseStatus::Failure as i32);
        assert!(last.message.ends_with("reverted entries: 1"), "{last:?}");
        assert_eq!(main.frontends(), 0);
        assert_eq!(read_gauge(names::configuration::FRONTENDS), Some(0));
        assert_eq!(main.hub.rollbacks.live_tickets(), 0);
    }

    /// A saved state adds objects, but a file that something else wrote may remove one.
    /// A removal that no worker accepted is undone as a live one is, and the frontend
    /// is back as it was: the workers never stopped serving it.
    ///
    /// TO SEE THIS RED: take the inverse from [`compute_rollback`] in
    /// `apply_saved_entry` (`crates/bin/src/command/requests.rs`).
    #[test]
    fn a_removal_that_a_file_holds_is_undone_like_a_live_one() {
        let mut main = Supervised::with_workers(1);
        main.order(RequestType::add_http_frontend(RequestHttpFrontend {
            tags: [("owner".to_owned(), "team".to_owned())].into(),
            ..frontend("a.example.com")
        }));
        main.answer(0, ResponseStatus::Ok);
        let before = main.hub.state.http_fronts.to_owned();

        main.replay_as_written(&[remove("a.example.com")]);
        assert_eq!(main.frontends(), 0);
        main.wait(TIMEOUT + PER_ENTRY + TICK);
        assert_eq!(main.hub.state.http_fronts, before);
        assert_eq!(read_gauge(names::configuration::FRONTENDS), Some(1));
        let answer = main.last_answer();
        assert_eq!(answer.status, ResponseStatus::Failure as i32);
        assert!(
            answer.message.ends_with("reverted entries: 1"),
            "{answer:?}"
        );
        assert_eq!(main.hub.rollbacks.live_tickets(), 0);
    }

    /// A client removes a frontend and adds it back, and no worker answers. A file then
    /// removes it, and a worker accepts that: the undo of the older orders leaves it
    /// out of the state.
    ///
    /// TO SEE THIS RED: the same mutation as for the test above. The undo of the first
    /// removal puts the frontend back while the workers drop it.
    #[test]
    fn a_removal_that_a_file_holds_outlives_the_undo_of_older_orders() {
        let mut main = Supervised::with_workers(1);
        main.order(add("a.example.com"));
        main.answer(0, ResponseStatus::Ok);
        main.order(remove("a.example.com"));
        main.order(add("a.example.com"));
        assert_eq!(asked(&mut main, 0).len(), 2, "they are never answered");
        main.wait(TIMEOUT / 2);
        main.replay_as_written(&[remove("a.example.com")]);

        main.wait(TIMEOUT / 2 + TICK);
        assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
        assert_eq!(main.frontends(), 0, "the removal is in flight");
        main.answer(0, ResponseStatus::Ok);
        assert_eq!(main.last_answer().status, ResponseStatus::Ok as i32);
        assert_eq!(main.frontends(), 0);
        assert_eq!(main.hub.rollbacks.live_tickets(), 0);
    }

    /// A worker starts with a frontend whose add nobody has answered, and refuses the
    /// removal that a file holds. Nothing of the two orders stays: that worker is told
    /// to drop the frontend, once the removal is undone.
    ///
    /// TO SEE THIS RED: the same mutation again. The add finds nothing to undo in the
    /// state, and the worker keeps a frontend that the main process does not know.
    #[test]
    fn an_add_is_undone_on_its_worker_after_a_file_removed_it_in_vain() {
        let mut main = Supervised::with_workers(1);
        main.order(add("a.example.com"));
        assert_eq!(asked(&mut main, 0).len(), 1, "it is never answered");
        main.hub
            .launch_new_worker(None)
            .expect("the system launches a worker");
        main.answer(1, ResponseStatus::Ok);
        main.replay_as_written(&[remove("a.example.com")]);
        main.answer(1, ResponseStatus::Failure);

        main.wait(TIMEOUT + PER_ENTRY + TICK);
        assert_eq!(main.frontends(), 0);
        assert_eq!(main.hub.rollbacks.live_tickets(), 0);
        assert_eq!(asked(&mut main, 1), [remove("a.example.com").into()]);
    }

    /// No worker can open a listener, because its port is taken for example. An
    /// activation that a client sends is undone. One that a file holds is not: the
    /// workers that start later find the listener active, and try again.
    ///
    /// TO SEE THIS RED: do not leave `ActivateListener` out of the orders that
    /// `apply_saved_entry` (`crates/bin/src/command/requests.rs`) takes an inverse for.
    #[test]
    fn a_listener_that_a_file_opens_in_vain_stays_active_for_the_next_workers() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let listener = RequestType::AddHttpListener(HttpListenerConfig {
            address,
            ..HttpListenerConfig::default()
        });
        let activation = RequestType::ActivateListener(ActivateListener {
            address,
            proxy: ListenerType::Http.into(),
            from_scm: false,
            interface: None,
        });
        for replayed in [false, true] {
            let mut main = Supervised::with_workers(1);
            main.order(listener.to_owned());
            main.answer(0, ResponseStatus::Ok);
            if replayed {
                main.replay_as_written(std::slice::from_ref(&activation));
            } else {
                main.order(activation.to_owned());
            }
            main.answer(0, ResponseStatus::Failure);
            assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
            let listeners = main.hub.state.http_listeners.values();
            let active: Vec<bool> = listeners.map(|listener| listener.active).collect();
            assert_eq!(active, [replayed]);
            assert_eq!(main.hub.rollbacks.live_tickets(), 0);
        }
    }

    /// `Processing` says that the answer is still to come. A worker that stops
    /// there has not accepted the entry, which is undone at the deadline of the
    /// replay: the time of one order, and a little more for each entry.
    ///
    /// TO SEE THIS RED: count `Processing` as an `ok` of the entry in the
    /// `Gatherer::on_message` of [`PerEntryGatherer`], or give `load_state`
    /// (`crates/bin/src/command/requests.rs`) the deadline of an empty replay.
    #[test]
    fn a_replayed_entry_still_in_progress_is_undone_when_its_time_is_over() {
        let mut main = Supervised::with_workers(1);
        main.replay(&[add("a.example.com"), add("b.example.com")]);
        main.answer(0, ResponseStatus::Processing);
        main.wait(TIMEOUT + 2 * PER_ENTRY);
        assert_eq!(main.frontends(), 2, "the worker still has time");

        main.wait(TICK);
        assert_eq!(main.frontends(), 0);
        let answer = main.last_answer();
        assert_eq!(answer.status, ResponseStatus::Failure as i32);
        assert!(
            answer
                .message
                .ends_with("timed out: true, reverted entries: 2")
        );
    }

    /// The reload of a configuration ends as a replay does: a failure when its
    /// time is over, with the number of entries it undid. A cluster and its
    /// backend have no inverse and stay.
    ///
    /// TO SEE THIS RED: answer the client of `LoadStaticConfigTask::on_finish`
    /// (`crates/bin/src/command/requests.rs`) from the errors alone, without
    /// `timed_out`. An operator is then told that a configuration no worker has
    /// was loaded.
    #[test]
    fn a_reload_nobody_answers_is_a_failure_that_says_what_it_undid() {
        let mut main = Supervised::with_workers(1);
        main.reload(
            r#"
            command_socket = "sozu.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8080"

            [clusters.cluster_1]
            protocol = "http"
            frontends = [{ address = "127.0.0.1:8080", hostname = "a.example.com" }]
            backends = [{ address = "127.0.0.1:1026" }]
            "#,
        );
        assert_eq!(main.frontends(), 1);
        assert_eq!(main.hub.state.http_listeners.len(), 1);

        main.wait(2 * TIMEOUT);
        let answer = main.last_answer();
        assert_eq!(answer.status, ResponseStatus::Failure as i32);
        assert!(
            answer
                .message
                .contains("0 OK, 0 errors, timed_out: true, reverted entries: 2:"),
            "{answer:?}"
        );
        assert_eq!(main.frontends(), 0);
        assert_eq!(read_gauge(names::configuration::FRONTENDS), Some(0));
        assert!(main.hub.state.http_listeners.is_empty());
        assert_eq!(main.hub.state.clusters.len(), 1);
        assert_eq!(main.hub.rollbacks.live_tickets(), 0);
    }

    /// A worker can be too slow to answer the configuration of a cold start in time. It
    /// applies it all the same, so the main process keeps it: the next reload would add
    /// again a route that the worker has, which refuses it, and the next worker would
    /// start without it. What a worker refused and none accepted is undone.
    ///
    /// TO SEE THIS RED: judge [`Origin::ConfigurationFile`] like [`Origin::Client`] in
    /// `ScatteredEntry::is_refused`.
    #[test]
    fn a_cold_start_keeps_what_a_slow_worker_has_not_answered() {
        const CONFIGURATION: &str = r#"
            command_socket = "sozu.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8080"

            [clusters.cluster_1]
            protocol = "http"
            frontends = [{ address = "127.0.0.1:8080", hostname = "a.example.com" }]
            backends = [{ address = "127.0.0.1:1026" }]
            "#;
        for refused in [false, true] {
            let mut main = Supervised::with_workers(1);
            main.starts_with(CONFIGURATION);
            if refused {
                main.answer(0, ResponseStatus::Failure);
            }
            let late = main.received(0);
            main.wait(2 * TIMEOUT);
            assert_eq!(main.hub.live_task_count(), 0);
            assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            assert_eq!(main.frontends(), usize::from(!refused));
            assert_eq!(main.hub.state.http_listeners.len(), usize::from(!refused));
            if refused {
                continue;
            }

            main.answer_to(0, late, ResponseStatus::Ok);
            main.reload(CONFIGURATION);
            let added_again = asked(&mut main, 0).into_iter().any(|order| {
                matches!(
                    order.request_type,
                    Some(RequestType::AddHttpFrontend(_) | RequestType::AddHttpListener(_))
                )
            });
            assert!(!added_again, "the worker has them");
        }
    }

    /// A worker that dies during a cold start refused nothing: the main process keeps
    /// what the configuration file and the saved state hold, for every type of listener,
    /// and the worker that replaces it starts with all of it. A second worker that is
    /// slow to answer the configuration file changes nothing. What a worker refused is
    /// undone although another one died, and so is what a client loads.
    ///
    /// TO SEE THIS RED: in `ScatteredEntry::is_refused`, count the lost workers for
    /// [`Origin::ConfigurationFile`] or for [`Origin::SavedState`], or leave them out for
    /// [`Origin::Client`].
    #[test]
    fn a_cold_start_keeps_what_a_dead_worker_has_not_answered() {
        const CONFIGURATION: &str = r#"
            command_socket = "sozu.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8080"

            [[listeners]]
            protocol = "https"
            address = "127.0.0.1:8443"

            [[listeners]]
            protocol = "tcp"
            address = "127.0.0.1:5432"

            [[listeners]]
            protocol = "udp"
            address = "127.0.0.1:5353"

            [clusters.web]
            protocol = "http"
            frontends = [
                { address = "127.0.0.1:8080", hostname = "a.example.com" },
                { address = "127.0.0.1:8443", hostname = "a.example.com", certificate = "ASSETS/certificate.pem", key = "ASSETS/key.pem", certificate_chain = "ASSETS/certificate_chain.pem" },
            ]
            backends = [{ address = "127.0.0.1:1026" }]

            [clusters.tcp]
            protocol = "tcp"
            frontends = [{ address = "127.0.0.1:5432" }]
            backends = [{ address = "127.0.0.1:1027" }]

            [clusters.udp]
            protocol = "tcp"
            frontends = [{ address = "127.0.0.1:5353" }]
            backends = [{ address = "127.0.0.1:1028" }]
            "#;
        let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/../lib/assets");
        let configuration = CONFIGURATION.replace("ASSETS", assets);
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Source {
            Configuration,
            SavedState,
            Client,
        }
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Other {
            Absent,
            Slow,
            Refuses,
        }
        for (source, other) in [
            (Source::Configuration, Other::Absent),
            (Source::Configuration, Other::Slow),
            (Source::Configuration, Other::Refuses),
            (Source::SavedState, Other::Absent),
            (Source::SavedState, Other::Refuses),
            (Source::Client, Other::Absent),
        ] {
            let mut main = Supervised::with_workers(if other == Other::Absent { 1 } else { 2 });
            let path = main.files.path().join("sozu.toml");
            std::fs::write(&path, &configuration).expect("the configuration file");
            let config = Config::load_from_path(path.to_str().expect("a UTF-8 path"))
                .expect("the configuration");
            match source {
                Source::Configuration => {
                    main.hub.server.config = config;
                    load_static_config(&mut main.hub.server, None, None);
                }
                Source::SavedState => {
                    let entries: Vec<_> = config
                        .generate_config_messages()
                        .expect("the orders of the configuration")
                        .into_iter()
                        .filter_map(|message| message.content.request_type)
                        .collect();
                    let saved = main.save(&entries);
                    let saved = saved.to_str().expect("a UTF-8 path");
                    load_state(&mut main.hub.server, None, saved);
                }
                Source::Client => main.reload(&configuration),
            }
            let loaded = main.hub.state.produce_initial_state();
            assert_eq!(main.hub.state.count_frontends(), 4);

            let dead = main
                .hub
                .workers
                .iter()
                .find_map(|(token, worker)| (worker.id == 0).then_some(*token))
                .expect("the first worker");
            main.hub.on_worker_channel_closed(&dead, 0);
            match other {
                Other::Absent => {}
                Other::Slow => main.wait(2 * TIMEOUT),
                Other::Refuses => main.answer(1, ResponseStatus::Failure),
            }
            main.wait(Duration::ZERO);

            assert_eq!(main.hub.live_task_count(), 0, "{source:?} {other:?}");
            assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            let state = &main.hub.state;
            if other == Other::Refuses || source == Source::Client {
                assert_eq!(state.count_frontends(), 0, "{source:?} {other:?}");
                assert!(state.http_listeners.is_empty() && state.https_listeners.is_empty());
                assert!(state.tcp_listeners.is_empty() && state.udp_listeners.is_empty());
            } else {
                assert_eq!(
                    state.produce_initial_state(),
                    loaded,
                    "{source:?} {other:?}"
                );
            }
        }
    }

    /// The only worker refuses the listener of a cold start, then answers nothing more. The
    /// activation that follows has no inverse, and its silence accepts nothing: the
    /// listener goes, and so does its frontend, which this worker will refuse. The listener
    /// of another address, and what no answer speaks against, stay.
    ///
    /// TO SEE THIS RED: in `ScatteredEntry::is_refused`, drop the arm for an entry that has
    /// no inverse, and the listener stays. Drop `lost_its_listener` from
    /// `PerEntryGatherer::settle`, and its frontend stays: a reload that adds the
    /// listener back would not send it again.
    #[test]
    fn a_cold_start_undoes_a_refused_listener_and_its_frontends() {
        const CONFIGURATION: &str = r#"
            command_socket = "sozu.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8080"

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8081"

            [clusters.cluster_1]
            protocol = "http"
            frontends = [
                { address = "127.0.0.1:8080", hostname = "a.example.com" },
                { address = "127.0.0.1:8080", hostname = "a.example.com", header_predicates = [{ name = "X-Canary", match = "present" }] },
                { address = "127.0.0.1:8081", hostname = "a.example.com" },
            ]
            backends = [{ address = "127.0.0.1:1026" }]
            "#;
        let refused_address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut main = Supervised::with_workers(1);
        main.starts_with(CONFIGURATION);

        let refused: Vec<_> = main
            .received(0)
            .into_iter()
            .filter(|order| {
                matches!(&order.content.request_type,
                    Some(RequestType::AddHttpListener(listener))
                        if listener.address == refused_address)
            })
            .collect();
        assert_eq!(refused.len(), 1);
        main.answer_to(0, refused, ResponseStatus::Failure);
        main.wait(2 * TIMEOUT);
        // The undo of the frontends, which it has yet to refuse, is not answered either.
        main.wait(TIMEOUT + TICK);

        assert_eq!(main.hub.live_task_count(), 0);
        assert_eq!(main.hub.rollbacks.live_tickets(), 0);
        let state = &main.hub.state;
        let kept: Vec<_> = state.http_listeners.keys().map(|key| key.address).collect();
        assert_eq!(kept, [std::net::SocketAddr::from(([127, 0, 0, 1], 8081))]);
        let kept: Vec<_> = state.http_fronts.values().map(|it| it.address).collect();
        assert_eq!(kept, [std::net::SocketAddr::from(([127, 0, 0, 1], 8081))]);
    }

    /// The only worker refuses one listener of a cold start, then answers nothing more. Its
    /// frontend goes with it, for each type of listener, and those of the others stay. One
    /// more listener at the same address, on an interface, would serve the frontend: it
    /// then stays too.
    ///
    /// TO SEE THIS RED: answer `None` for the removal of a frontend of one type in
    /// `listener_of`, or drop `refused.retain` from `PerEntryGatherer::refused_listeners`.
    #[test]
    fn a_cold_start_undoes_the_frontends_that_no_listener_serves() {
        const LISTENERS: [(&str, u16); 4] = [
            ("http", 8080),
            ("https", 8443),
            ("tcp", 5432),
            ("udp", 5353),
        ];
        const CLUSTERS: &str = r#"
            [clusters.web]
            protocol = "http"
            frontends = [
                { address = "127.0.0.1:8080", hostname = "a.example.com" },
                { address = "127.0.0.1:8443", hostname = "a.example.com", certificate = "ASSETS/certificate.pem", key = "ASSETS/key.pem", certificate_chain = "ASSETS/certificate_chain.pem" },
            ]
            backends = [{ address = "127.0.0.1:1026" }]

            [clusters.tcp]
            protocol = "tcp"
            frontends = [{ address = "127.0.0.1:5432" }]
            backends = [{ address = "127.0.0.1:1027" }]

            [clusters.udp]
            protocol = "tcp"
            frontends = [{ address = "127.0.0.1:5353" }]
            backends = [{ address = "127.0.0.1:1028" }]
            "#;
        let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/../lib/assets");
        let clusters = CLUSTERS.replace("ASSETS", assets);
        let listener = |(protocol, port): (&str, u16)| {
            format!("[[listeners]]\nprotocol = \"{protocol}\"\naddress = \"127.0.0.1:{port}\"\n")
        };
        for refused in LISTENERS {
            for has_sibling in [false, true] {
                let mut main = Supervised::with_workers(1);
                let mut listeners = LISTENERS.map(listener).concat();
                if has_sibling {
                    listeners += &(listener(refused) + "interface = \"lo\"\n");
                }
                main.starts_with(&format!(
                    "command_socket = \"sozu.sock\"\nworker_count = 1\n{listeners}{clusters}"
                ));
                let orders = main.received(0).into_iter().filter(|order| {
                    let (address, interface) = match &order.content.request_type {
                        Some(RequestType::AddHttpListener(it)) => (it.address, &it.interface),
                        Some(RequestType::AddHttpsListener(it)) => (it.address, &it.interface),
                        Some(RequestType::AddTcpListener(it)) => (it.address, &it.interface),
                        Some(RequestType::AddUdpListener(it)) => (it.address, &it.interface),
                        _ => return false,
                    };
                    address.port == u32::from(refused.1) && interface.is_none()
                });
                let orders: Vec<_> = orders.collect();
                assert_eq!(orders.len(), 1, "{refused:?}");
                main.answer_to(0, orders, ResponseStatus::Failure);
                main.wait(2 * TIMEOUT);
                // The undo of the frontend is not answered either.
                main.wait(TIMEOUT + TICK);

                assert_eq!(main.hub.live_task_count(), 0);
                let state = &main.hub.state;
                let kept = [
                    state.http_fronts.len(),
                    state.https_fronts.len(),
                    state.tcp_fronts.values().map(Vec::len).sum(),
                    state.udp_fronts.values().map(Vec::len).sum(),
                ];
                let expected = LISTENERS.map(|it| usize::from(it != refused || has_sibling));
                assert_eq!(kept, expected, "{refused:?}, sibling: {has_sibling}");
            }
        }
    }

    /// The last line of a cold start counts the entries that the state keeps although no
    /// worker accepted them, and no other one. A worker refuses the listener, its frontend
    /// and its activation, and accepts the cluster and its backend: nothing unconfirmed is
    /// kept. That holds when a saved state activates the listener too: its load ends last,
    /// or first if another worker is silent, since it has fewer entries and less time.
    ///
    /// If nobody answers, each line counts for its own load: the five entries of the
    /// configuration file, and the clusters that only the saved state has. The activation
    /// that both ask for is in both lines if the saved state ends last.
    ///
    /// TO SEE THIS RED: in `revert_unacknowledged`
    /// (`crates/bin/src/command/requests.rs`), count all of `Settled::unconfirmed`, or
    /// leave `gone` or `RollbackLedger::can_be_undone` out of `is_kept`. Or say nothing
    /// for `Origin::SavedState` in `kept_unconfirmed`.
    #[test]
    fn a_cold_start_counts_only_the_unconfirmed_entries_that_it_keeps() {
        const CONFIGURATION: &str = r#"
            command_socket = "sozu.sock"
            worker_count = 1

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8080"

            [clusters.cluster_1]
            protocol = "http"
            frontends = [{ address = "127.0.0.1:8080", hostname = "a.example.com" }]
            backends = [{ address = "127.0.0.1:1026" }]
            "#;
        const KEPT: &str = ", kept entries that no worker confirmed: ";
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let listener = RequestType::AddHttpListener(HttpListenerConfig {
            address,
            ..HttpListenerConfig::default()
        });
        let activation = RequestType::ActivateListener(ActivateListener {
            address,
            proxy: ListenerType::Http.into(),
            from_scm: false,
            interface: None,
        });
        let log = tempfile::NamedTempFile::new().expect("a log");
        let target = format!("file://{}", log.path().display());
        Logger::init(
            "COLD-START".to_owned(),
            "error",
            &target,
            false,
            None,
            None,
            None,
        )
        .expect("the log is a file");
        // The number is how many clusters the saved state has, beside the listener.
        for (workers, saved_clusters, answers, lines) in [
            (1, None, true, vec![("reverted entries: 2", "")]),
            (
                1,
                Some(0),
                true,
                vec![("reverted entries: 1", ""), ("reverted entries: 0", "")],
            ),
            (
                2,
                Some(0),
                true,
                vec![("reverted entries: 0", ""), ("reverted entries: 2", "")],
            ),
            (1, None, false, vec![("reverted entries: 0", "5")]),
            (
                1,
                Some(0),
                false,
                vec![("reverted entries: 0", ""), ("reverted entries: 0", "5")],
            ),
            (
                1,
                Some(1),
                false,
                vec![("reverted entries: 0", "1"), ("reverted entries: 0", "5")],
            ),
            (
                1,
                Some(10),
                false,
                vec![("reverted entries: 0", "5"), ("reverted entries: 0", "11")],
            ),
        ] {
            let mut main = Supervised::with_workers(workers);
            main.starts_with(CONFIGURATION);
            if let Some(clusters) = saved_clusters {
                let mut entries = vec![listener.to_owned(), activation.to_owned()];
                entries.extend((0..clusters).map(|cluster| {
                    RequestType::AddCluster(Cluster {
                        cluster_id: format!("saved_{cluster}"),
                        ..Cluster::default()
                    })
                }));
                let saved = main.save(&entries);
                let saved = saved.to_str().expect("a UTF-8 path");
                load_state(&mut main.hub.server, None, saved);
            }
            if answers {
                for order in main.received(0) {
                    let is_accepted = matches!(
                        order.content.request_type,
                        Some(RequestType::AddCluster(_) | RequestType::AddBackend(_))
                    );
                    let status = if is_accepted {
                        ResponseStatus::Ok
                    } else {
                        ResponseStatus::Failure
                    };
                    main.answer_to(0, vec![order], status);
                }
            }
            main.wait(TIMEOUT + TICK);
            for _ in 0..12 {
                main.wait(PER_ENTRY);
            }
            // The undos are not answered either.
            main.wait(TIMEOUT);
            assert_eq!(main.hub.live_task_count(), 0);
            assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            assert_eq!(main.hub.state.http_listeners.len(), usize::from(!answers));

            LOGGER.with(|logger| logger.borrow_mut().flush());
            let written = std::fs::read_to_string(log.path()).expect("the log");
            log.as_file().set_len(0).expect("an empty log");
            let ends: Vec<_> = written
                .lines()
                .filter(|line| line.contains("reverted entries: "))
                .collect();
            assert_eq!(ends.len(), lines.len(), "{written}");
            for (end, (reverted, kept)) in ends.into_iter().zip(lines) {
                assert!(end.contains(reverted), "{end}");
                let said = end.split_once(KEPT).map_or("", |(_, count)| count);
                let said = said.split(':').next().unwrap_or_default();
                assert_eq!(said.trim(), kept, "{end}");
            }
        }
    }

    /// The activation of a listener has no inverse when it changes nothing, and a
    /// patch never has one. A worker that accepts such an order has the listener, so
    /// the main process keeps it too, although nobody answered the order that added
    /// it. If the later order fails as well, the listener goes once both are over.
    ///
    /// TO SEE THIS RED: return `None` for an order without an inverse in
    /// `Server::claim_rollback` (`crates/bin/src/command/server.rs`). The main
    /// process then forgets, ten seconds after the first order, a listener that its
    /// workers have: the next one starts without it.
    #[test]
    fn a_listener_stands_once_a_worker_accepted_a_later_order_on_it() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let listener = RequestType::AddHttpListener(HttpListenerConfig {
            address,
            ..HttpListenerConfig::default()
        });
        let patch = RequestType::UpdateHttpListener(UpdateHttpListenerConfig {
            address,
            sticky_name: Some("another".to_owned()),
            ..UpdateHttpListenerConfig::default()
        });
        for replayed in [false, true] {
            for (accepted, kept) in [(true, 1), (false, 0)] {
                let mut main = Supervised::with_workers(1);
                main.order(listener.to_owned());
                assert_eq!(main.received(0).len(), 1, "it is never answered");
                main.wait(TIMEOUT / 2);
                if replayed {
                    let activation = ActivateListener {
                        address,
                        proxy: ListenerType::Http.into(),
                        from_scm: false,
                        interface: None,
                    };
                    main.replay(&[
                        listener.to_owned(),
                        RequestType::ActivateListener(activation),
                    ]);
                } else {
                    main.order(patch.to_owned());
                }

                main.wait(TIMEOUT / 2 + TICK);
                assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
                assert_eq!(
                    main.hub.state.http_listeners.len(),
                    1,
                    "the later order is in flight"
                );
                if accepted {
                    main.answer(0, ResponseStatus::Ok);
                } else {
                    main.wait(TIMEOUT);
                }
                assert_eq!(main.hub.state.http_listeners.len(), kept);
                assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            }
        }
    }

    /// A frontend is removed, then its cluster, before any worker has answered. The
    /// removal of the frontend fails, and its undo would put back a frontend whose
    /// cluster is gone. The removal of another cluster changes nothing for it.
    ///
    /// TO SEE THIS RED: delete the call of [`RollbackLedger::cluster_removed`] in
    /// `Server::claim_rollback` (`crates/bin/src/command/server.rs`), or one arm of
    /// [`adds_a_frontend_to`].
    #[test]
    fn a_failed_removal_does_not_bring_back_the_frontend_of_a_removed_cluster() {
        let answer = RequestHttpFrontend {
            redirect: Some(RedirectPolicy::Answer.into()),
            answer_status: Some(404),
            ..frontend("a.example.com")
        };
        let silent = RequestHttpFrontend {
            redirect: Some(RedirectPolicy::SilentClose.into()),
            ..frontend("a.example.com")
        };
        let predicate = RequestHttpFrontend {
            header_predicates: vec![HeaderPredicate {
                name: "x-tenant".to_owned(),
                kind: HeaderMatchKind::Present.into(),
                value: None,
            }],
            ..frontend("a.example.com")
        };
        let tcp = RequestTcpFrontend {
            cluster_id: "cluster_1".to_owned(),
            address: SocketAddress::new_v4(127, 0, 0, 1, 1026),
            ..RequestTcpFrontend::default()
        };
        let udp = RequestUdpFrontend {
            cluster_id: "cluster_1".to_owned(),
            address: SocketAddress::new_v4(127, 0, 0, 1, 1027),
            ..RequestUdpFrontend::default()
        };
        let mut frontends = vec![
            (
                RequestType::AddTcpFrontend(tcp.to_owned()),
                RequestType::RemoveTcpFrontend(tcp),
            ),
            (
                RequestType::AddUdpFrontend(udp.to_owned()),
                RequestType::RemoveUdpFrontend(udp),
            ),
        ];
        let priority = RequestHttpFrontend {
            priority: Some(10),
            ..frontend("a.example.com")
        };
        let see_other = RequestHttpFrontend {
            redirect: Some(RedirectPolicy::SeeOther.into()),
            ..frontend("a.example.com")
        };
        for front in [
            frontend("a.example.com"),
            answer,
            silent,
            predicate,
            priority,
            see_other,
        ] {
            frontends.push((
                RequestType::add_http_frontend(front.to_owned()),
                RequestType::remove_http_frontend(front.to_owned()),
            ));
            frontends.push((
                RequestType::add_https_frontend(front.to_owned()),
                RequestType::remove_https_frontend(front),
            ));
        }
        for (add, remove) in frontends {
            for (removed_cluster, left) in [("cluster_1", 0), ("cluster_2", 1)] {
                let mut main = Supervised::with_workers(1);
                for cluster_id in ["cluster_1", "cluster_2"] {
                    main.order(RequestType::AddCluster(Cluster {
                        cluster_id: cluster_id.to_owned(),
                        ..Cluster::default()
                    }));
                }
                main.order(add.to_owned());
                main.answer(0, ResponseStatus::Ok);
                assert_eq!(main.frontends(), 1, "{add:?}");

                main.order(remove.to_owned());
                assert_eq!(main.received(0).len(), 1, "it is never answered");
                main.order(RequestType::RemoveCluster(removed_cluster.to_owned()));
                main.answer(0, ResponseStatus::Ok);
                assert_eq!(main.frontends(), 0);

                main.wait(TIMEOUT + TICK);
                assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
                assert_eq!(main.frontends(), left, "{add:?} and {removed_cluster}");
                assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            }
        }
    }

    /// No worker answers to the removal, or to the new weights, of a frontend that two
    /// clusters share: it comes back as it was. It does although one of the two left in
    /// the meantime, and its share is then answered 503. As long as the frontend is
    /// there, no cluster that shares it leaves (sozu-proxy/sozu#2009).
    ///
    /// TO SEE THIS RED: in `Undo::drop_replaced_frontend_of`
    /// (`crates/command/src/state.rs`), drop a frontend that names the cluster among
    /// others. Or have `ConfigState::remove_cluster` accept the removal.
    #[test]
    fn a_shared_frontend_comes_back_whole_from_an_order_without_an_answer() {
        let shared = |first, second| RequestHttpFrontend {
            cluster_id: None,
            weighted_clusters: vec![
                WeightedCluster::new("cluster_1", first),
                WeightedCluster::new("cluster_2", second),
            ],
            ..frontend("a.example.com")
        };
        let alone = routed_to("a.example.com", "cluster_1");
        for https in [false, true] {
            let add = |front| {
                if https {
                    RequestType::add_https_frontend(front)
                } else {
                    RequestType::add_http_frontend(front)
                }
            };
            let replace = |front| {
                let order = ReplaceHttpFrontend {
                    frontend: front,
                    current_cluster_id: None,
                };
                if https {
                    RequestType::replace_https_frontend(order)
                } else {
                    RequestType::replace_http_frontend(order)
                }
            };
            let removal = if https {
                RequestType::remove_https_frontend(shared(95, 5))
            } else {
                RequestType::remove_http_frontend(shared(95, 5))
            };
            for (order, leaves) in [
                (removal, true),
                (replace(shared(50, 50)), false),
                (replace(alone.to_owned()), true),
            ] {
                let mut main = Supervised::with_workers(1);
                for order in [
                    add_cluster("cluster_1"),
                    add_cluster("cluster_2"),
                    add(shared(95, 5)),
                ] {
                    main.order(order);
                    main.answer(0, ResponseStatus::Ok);
                }
                let before = held(&main);

                main.order(order.to_owned());
                assert_eq!(main.received(0).len(), 1, "it is never answered");
                main.order(RequestType::RemoveCluster("cluster_2".to_owned()));
                if leaves {
                    main.answer(0, ResponseStatus::Ok);
                } else {
                    assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
                    assert_eq!(main.received(0), [], "the workers are not asked");
                }
                main.wait(TIMEOUT + TICK);
                assert_eq!(held(&main), before, "{order:?}");
                assert_eq!(main.hub.state.clusters.contains_key("cluster_2"), !leaves);
                assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            }
        }
    }

    /// The replacement of `front`, among the HTTPS frontends when `https`, that the
    /// cluster `current` had.
    fn replace(https: bool, front: &RequestHttpFrontend, current: &str) -> RequestType {
        let order = ReplaceHttpFrontend {
            frontend: front.to_owned(),
            current_cluster_id: Some(current.to_owned()),
        };
        if https {
            RequestType::ReplaceHttpsFrontend(order)
        } else {
            RequestType::ReplaceHttpFrontend(order)
        }
    }

    /// [`frontend`], on the cluster `cluster_id`.
    fn routed_to(hostname: &str, cluster_id: &str) -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: Some(cluster_id.to_owned()),
            ..frontend(hostname)
        }
    }

    fn add_cluster(cluster_id: &str) -> RequestType {
        RequestType::AddCluster(Cluster {
            cluster_id: cluster_id.to_owned(),
            ..Cluster::default()
        })
    }

    /// What happens in [`every_ending_leaves_the_kept_history`]: the client sends the order
    /// of this index, the cluster of this index goes, or the order of this index ends.
    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    enum Happening {
        Sent(usize),
        ClusterRemoved(usize),
        Ended { order: usize, kept: bool },
    }

    /// One way to get somewhere in [`every_ending_leaves_the_kept_history`].
    #[derive(Default)]
    struct Past {
        happenings: Vec<Happening>,
        state: ConfigState,
        ledger: RollbackLedgerSnapshot,
        /// How many orders were sent.
        sent: usize,
        /// The claims of the orders that the state accepted, until they end.
        in_flight: BTreeMap<usize, RollbackTicket>,
        undone: Vec<Happening>,
        kept: Vec<Happening>,
    }

    impl Past {
        /// What may come next, of `total` orders. The removal of a cluster matters to the
        /// orders in flight only.
        fn next(&self, total: usize) -> Vec<Happening> {
            let mut next = Vec::new();
            if self.sent < total {
                next.push(Happening::Sent(self.sent));
            }
            for &order in self.in_flight.keys() {
                next.extend([false, true].map(|kept| Happening::Ended { order, kept }));
            }
            if !self.in_flight.is_empty() {
                let removals = [0, 1].map(Happening::ClusterRemoved).into_iter();
                next.extend(removals.filter(|removal| !self.kept.contains(removal)));
            }
            next
        }

        /// `happening` comes next, `order` being the one that it is about. The ledger has
        /// gone through a handover between two main processes.
        fn then(&self, happening: Happening, order: RequestType) -> Self {
            let handed_over = serde_json::to_value(&self.ledger)
                .and_then(serde_json::from_value)
                .expect("a snapshot");
            let mut ledger = RollbackLedger::restore(handed_over).expect("a ledger");
            let mut next = Self {
                happenings: [self.happenings.as_slice(), &[happening]].concat(),
                state: self.state.to_owned(),
                ledger: RollbackLedgerSnapshot::default(),
                sent: self.sent,
                in_flight: self.in_flight.to_owned(),
                undone: self.undone.to_owned(),
                kept: self.kept.to_owned(),
            };
            match happening {
                Happening::Sent(index) => {
                    next.sent += 1;
                    let undo = next.state.undo_for(&order);
                    if next.state.dispatch(&order.into()).is_ok() {
                        let undo = undo.expect("a frontend has an inverse");
                        let ticket = ledger.owe_undo(undo).expect("a frontend has a key");
                        next.in_flight.insert(index, ticket);
                        next.kept.push(happening);
                    }
                }
                Happening::ClusterRemoved(_) => {
                    if let RequestType::RemoveCluster(cluster_id) = &order {
                        ledger.cluster_removed(cluster_id);
                    }
                    next.state.dispatch(&order.into()).expect("a cluster");
                    next.kept.push(happening);
                }
                Happening::Ended { order, kept } => {
                    let ticket = next.in_flight.remove(&order).expect("a claim");
                    for unwind in ledger.settle(ticket, !kept) {
                        let applied = next.state.undo(&unwind.inverse);
                        assert!(applied.is_ok(), "{applied:?}, {:?}", next.happenings);
                    }
                    if !kept {
                        next.undone.push(Happening::Sent(order));
                    }
                    let is_sent = |past: &Happening| matches!(past, Happening::Sent(_));
                    while let Some(newest) = next.kept.iter().rposition(is_sent)
                        && next.undone.contains(&next.kept[newest])
                    {
                        next.kept.remove(newest);
                    }
                }
            }
            assert_eq!(ledger.live_tickets() == 0, next.in_flight.is_empty());
            next.ledger = ledger.snapshot();
            next
        }
    }

    /// A frontend is added, replaced and removed, and each order ends at any time after
    /// it, kept or undone, while the clusters of the frontend go at any time. After each
    /// step the state holds what the kept history gives on an empty one, in the same
    /// order (sozu-proxy/sozu#2181).
    ///
    /// The kept history: an undone order leaves it once every newer order on the
    /// frontend has left it too. Under a kept one it stays, because the workers that took
    /// the newer order went on from there. The removal of a cluster is never undone: it
    /// stays where it is, and takes the frontend that the history then has. So a
    /// replacement undone after the new cluster went gives the old frontend back, and
    /// undone after the old one went leaves nothing.
    ///
    /// The ledger goes through its handover between two main processes before each end,
    /// and no undo is refused.
    ///
    /// TO SEE THIS RED: in [`RollbackLedger::cluster_removed`], delete the call of
    /// `Undo::drop_replaced_frontend_of`. Or in `RollbackLedger::settle`, release an
    /// order without looking at the newer ones. Or take a replacement out of
    /// `rollback_key`, or have `ConfigState::undo` forget the place of the frontend
    /// (`crates/command/src/state.rs`).
    #[test]
    fn every_ending_leaves_the_kept_history() {
        const CLUSTERS: [&str; 2] = ["cluster_1", "cluster_2"];
        // The segments of the hostnames are tried in the order of their numbers, and
        // "/b+/" is between the two others. The rules of one hostname are in the order of
        // their priority, then of their arrival.
        const HOSTNAME: &str = "/b+/.example.com";
        let on = |cluster: usize| routed_to(HOSTNAME, CLUSTERS[cluster]);
        let changed = |cluster: usize| RequestHttpFrontend {
            priority: Some(5),
            required_auth: Some(true),
            ..on(cluster)
        };
        let sibling = |hostname: &str, path: &str, priority| RequestHttpFrontend {
            path: PathRule::prefix(path.to_owned()),
            priority,
            ..routed_to(hostname, "others")
        };
        let before = [
            sibling("/a+/.example.com", "/", None),
            sibling(HOSTNAME, "/before", None),
        ];
        let after = [
            sibling(HOSTNAME, "/first", Some(5)),
            sibling(HOSTNAME, "/after", None),
            sibling("/c+/.example.com", "/", None),
        ];

        for https in [false, true] {
            let add = |front| {
                if https {
                    RequestType::add_https_frontend(front)
                } else {
                    RequestType::add_http_frontend(front)
                }
            };
            let remove = |cluster| {
                if https {
                    RequestType::remove_https_frontend(on(cluster))
                } else {
                    RequestType::remove_http_frontend(on(cluster))
                }
            };
            let replace = |front, current: usize| replace(https, front, CLUSTERS[current]);
            // Whether the frontend is there first, on the first cluster, then the orders.
            for (is_held, orders) in [
                (false, vec![add(on(0)), replace(&changed(1), 0)]),
                (true, vec![replace(&changed(1), 0), remove(1)]),
                (true, vec![replace(&on(1), 0), remove(1), add(on(0))]),
                (true, vec![replace(&changed(0), 0), remove(0), add(on(0))]),
                (true, vec![replace(&on(1), 0), replace(&changed(1), 1)]),
                (true, vec![replace(&changed(0), 0), replace(&on(1), 0)]),
                (true, vec![replace(&changed(1), 0), replace(&on(0), 1)]),
                (false, vec![add(on(0)), replace(&changed(1), 0), remove(1)]),
            ] {
                let mut start: Vec<_> = CLUSTERS.map(add_cluster).into();
                start.extend(before.to_owned().map(add));
                start.extend(is_held.then(|| add(on(0))));
                start.extend(after.to_owned().map(add));
                let mut held = ConfigState::new();
                for order in start {
                    held.dispatch(&order.into()).expect("a frontend");
                }
                let order_of = |happening: &Happening| match *happening {
                    Happening::ClusterRemoved(cluster) => {
                        RequestType::RemoveCluster(CLUSTERS[cluster].to_owned())
                    }
                    Happening::Sent(order) | Happening::Ended { order, .. } => {
                        orders[order].to_owned()
                    }
                };
                let fronts = |state: &ConfigState| -> Vec<_> {
                    let http = state.http_fronts_in_replay_order(None);
                    let https = state.https_fronts_in_replay_order(None);
                    http.chain(https).cloned().collect()
                };
                // What each kept history gives.
                let mut expected = BTreeMap::new();
                let mut pasts = vec![Past {
                    state: held.to_owned(),
                    ..Past::default()
                }];
                while let Some(past) = pasts.pop() {
                    for happening in past.next(orders.len()) {
                        let next = past.then(happening, order_of(&happening));
                        let expected = expected.entry(next.kept.to_owned()).or_insert_with(|| {
                            let mut state = held.to_owned();
                            for order in next.kept.iter().map(order_of) {
                                state
                                    .dispatch(&order.into())
                                    .expect("an order that the state accepted");
                            }
                            fronts(&state)
                        });
                        assert_eq!(
                            fronts(&next.state),
                            *expected,
                            "HTTPS: {https}, {orders:?}, {:?}",
                            next.happenings
                        );
                        pasts.push(next);
                    }
                }
            }
        }
    }

    /// A replacement that no worker accepted is undone, whether they refuse it or say
    /// nothing, and whether a client or a file gave it: the old frontend is back, at its
    /// place, and the client is told that the order failed. One worker that took it keeps
    /// it (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: ask [`compute_rollback`] for the inverse of an order in
    /// `worker_request` or in `apply_saved_entry` (`crates/bin/src/command/requests.rs`):
    /// it has none for a replacement, and the new frontend stays.
    #[test]
    fn a_replacement_that_no_worker_took_is_undone() {
        let (ok, failure) = (Some(ResponseStatus::Ok), Some(ResponseStatus::Failure));
        for https in [false, true] {
            for replayed in [false, true] {
                for (answers, is_kept) in [
                    ([failure, failure], false),
                    ([None, None], false),
                    ([ok, failure], true),
                    ([ok, None], true),
                ] {
                    let mut main = Supervised::with_workers(2);
                    // The `PRE` rules of an address are in the order of their arrival.
                    let rule = |hostname: &str, cluster_id: &str| RequestHttpFrontend {
                        position: RulePosition::Pre.into(),
                        ..routed_to(hostname, cluster_id)
                    };
                    for hostname in ["a.example.com", "b.example.com"] {
                        let front = rule(hostname, "cluster_1");
                        main.order(if https {
                            RequestType::add_https_frontend(front)
                        } else {
                            RequestType::add_http_frontend(front)
                        });
                    }
                    for worker in 0..2 {
                        main.answer(worker, ResponseStatus::Ok);
                    }
                    let rules = |main: &Supervised| -> Vec<_> {
                        let state = &main.hub.state;
                        let fronts = state
                            .http_fronts_in_replay_order(None)
                            .chain(state.https_fronts_in_replay_order(None));
                        fronts
                            .map(|front| (front.hostname.to_owned(), front.cluster_id.to_owned()))
                            .collect()
                    };
                    let before = rules(&main);

                    // A new priority moves the rule too.
                    let new = RequestHttpFrontend {
                        priority: Some(-1),
                        ..rule("a.example.com", "cluster_2")
                    };
                    let order = replace(https, &new, "cluster_1");
                    if replayed {
                        main.replay_as_written(std::slice::from_ref(&order));
                    } else {
                        main.order(order.to_owned());
                    }
                    let in_flight = rules(&main);
                    assert_ne!(in_flight, before);
                    for (worker, answer) in answers.into_iter().enumerate() {
                        let orders = main.received(worker);
                        assert_eq!(orders.len(), 1);
                        assert_eq!(orders[0].content.request_type, Some(order.to_owned()));
                        if let Some(status) = answer {
                            main.answer_to(worker, orders, status);
                        }
                    }
                    main.wait(TIMEOUT + PER_ENTRY + TICK);

                    assert_eq!(rules(&main), if is_kept { in_flight } else { before });
                    assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
                    assert_eq!(main.hub.rollbacks.live_tickets(), 0);
                }
            }
        }
    }

    /// A worker starts while a replacement is in flight, with the new frontend. When the
    /// replacement is undone, this worker is told what the state did, and so is the one that
    /// never answered: the replacement by
    /// the old frontend, or its add when the new one went with its cluster, or the removal
    /// of the new one when the cluster of the old one went. The main process may be
    /// replaced in the meantime (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `WorkerTask::on_finish`
    /// (`crates/bin/src/command/requests.rs`), keep the inverse as the ledger gave it, or
    /// delete the call of `Undo::drop_replaced_frontend_of` in
    /// [`RollbackLedger::cluster_removed`].
    #[test]
    fn a_replacement_is_undone_on_the_worker_that_started_with_it() {
        let (old, new) = (
            frontend("a.example.com"),
            routed_to("a.example.com", "cluster_2"),
        );
        for https in [false, true] {
            let (add, remove): (fn(_) -> _, fn(_) -> _) = if https {
                (
                    RequestType::add_https_frontend,
                    RequestType::remove_https_frontend,
                )
            } else {
                (
                    RequestType::add_http_frontend,
                    RequestType::remove_http_frontend,
                )
            };
            for (gone, undone, left) in [
                (None, Some(replace(https, &old, "cluster_2")), 1),
                (Some("cluster_2"), Some(add(old.to_owned())), 1),
                (Some("cluster_1"), Some(remove(new.to_owned())), 0),
            ] {
                for is_upgraded in [false, true] {
                    let mut main = Supervised::with_workers(1);
                    for order in [
                        add_cluster("cluster_1"),
                        add_cluster("cluster_2"),
                        add(old.to_owned()),
                    ] {
                        main.order(order);
                        main.answer(0, ResponseStatus::Ok);
                    }
                    main.order(replace(https, &new, "cluster_1"));
                    main.hub
                        .launch_new_worker(None)
                        .expect("the system launches a worker");
                    main.answer(1, ResponseStatus::Ok);
                    assert_eq!(asked(&mut main, 0).len(), 1, "it is never answered");
                    if let Some(cluster_id) = gone {
                        main.order(RequestType::RemoveCluster(cluster_id.to_owned()));
                        main.answer(0, ResponseStatus::Ok);
                        main.answer(1, ResponseStatus::Ok);
                    }
                    if is_upgraded {
                        main = main.upgraded();
                    }
                    main.wait(TIMEOUT + TICK);

                    let context = format!("{gone:?} went, HTTPS: {https}");
                    assert_eq!(main.frontends(), left, "{context}");
                    for worker in [0, 1] {
                        let told: Vec<_> = asked(&mut main, worker)
                            .into_iter()
                            .map(|order| order.request_type)
                            .collect();
                        assert_eq!(told, std::slice::from_ref(&undone), "{context}");
                    }
                    assert_eq!(main.hub.rollbacks.live_tickets(), 0, "{context}");
                }
            }
        }
    }

    /// Two unanswered orders on one frontend, and the main process is replaced: while
    /// both wait, or once the first one has failed and waits for the second one. The
    /// next main process undoes both, newest first, as this one would have.
    ///
    /// TO SEE THIS RED: restore an empty ledger in `CommandHub::prepare_with_system`
    /// (`crates/bin/src/command/server.rs`), or restore a task without its
    /// `rollback_ticket` in `RequestTaskSnapshot::restore`
    /// (`crates/bin/src/command/requests.rs`), or skip [`ScatteredEntry::ticket`]
    /// when an entry is serialized. The undo of the removal then puts back a frontend
    /// that no worker ever had.
    #[test]
    fn unanswered_orders_are_undone_newest_first_across_an_upgrade() {
        for replayed in [false, true] {
            for first_is_over in [false, true] {
                let mut main = Supervised::with_workers(1);
                if replayed {
                    main.replay(&[add("a.example.com")]);
                } else {
                    main.order(add("a.example.com"));
                }
                main.wait(TIMEOUT / 2);
                main.order(remove("a.example.com"));
                if first_is_over {
                    main.wait(TIMEOUT / 2 + PER_ENTRY + TICK);
                }
                assert_eq!(asked(&mut main, 0).len(), 2, "they are never answered");
                assert_eq!(main.hub.rollbacks.live_tickets(), 2);

                let mut main = main.upgraded();
                assert_eq!(main.hub.rollbacks.live_tickets(), 2);
                if !first_is_over {
                    main.wait(TIMEOUT / 2 + PER_ENTRY + TICK);
                }
                assert_eq!(main.frontends(), 0, "the removal is in flight");
                main.wait(TIMEOUT / 2);
                assert_eq!(main.frontends(), 0);
                assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            }
        }
    }

    /// The `PRE` rules of an address answer in the order in which they were added. The
    /// removal of the first one is never answered, and the rule is back ahead of the
    /// other one, for the next workers: whether a client or a file removed it, and when
    /// the main process was replaced in the meantime.
    ///
    /// TO SEE THIS RED: in `WorkerTask::on_finish` or in `revert_unacknowledged`
    /// (`crates/bin/src/command/requests.rs`), give the inverse alone to the state:
    /// `server.state.dispatch(&unwound.inverse.request)`.
    #[test]
    fn a_frontend_whose_removal_is_undone_keeps_its_place() {
        let rule = |hostname: &str| RequestHttpFrontend {
            position: RulePosition::Pre.into(),
            ..frontend(hostname)
        };
        let in_order = |main: &Supervised| -> Vec<String> {
            let rules = main.hub.state.http_fronts_in_replay_order(None);
            rules.map(|rule| rule.hostname.to_owned()).collect()
        };
        let ahead_and_behind = ["protected.example.com", "*.example.com"];
        for replayed in [false, true] {
            for upgraded in [false, true] {
                let mut main = Supervised::with_workers(1);
                for hostname in ahead_and_behind {
                    main.order(RequestType::add_http_frontend(rule(hostname)));
                    main.answer(0, ResponseStatus::Ok);
                }
                assert_eq!(in_order(&main), ahead_and_behind);

                let removal = RequestType::remove_http_frontend(rule(ahead_and_behind[0]));
                if replayed {
                    main.replay_as_written(&[removal]);
                } else {
                    main.order(removal);
                }
                assert_eq!(asked(&mut main, 0).len(), 1, "it is never answered");
                assert_eq!(in_order(&main), ahead_and_behind[1..]);
                if upgraded {
                    main = main.upgraded();
                }
                main.wait(TIMEOUT + PER_ENTRY + TICK);
                assert_eq!(
                    in_order(&main),
                    ahead_and_behind,
                    "replayed: {replayed}, upgraded: {upgraded}"
                );
                assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            }
        }
    }

    /// What a main process that kept its ledger for itself handed over.
    fn without_claims(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for name in ["rollbacks", "rollback_ticket", "ticket"] {
                    fields.remove(name);
                }
                fields.values_mut().for_each(without_claims);
            }
            Value::Array(values) => values.iter_mut().for_each(without_claims),
            _ => {}
        }
    }

    /// Sōzu is upgraded from a version whose main process kept its ledger. The next
    /// one gets the orders in flight without their claims, and undoes each on its own.
    ///
    /// TO SEE THIS RED: delete one `serde(default)` of `UpgradeSnapshot::rollbacks`
    /// (`crates/bin/src/command/upgrade.rs`),
    /// `WorkerTaskSnapshot::rollback_ticket` (`crates/bin/src/command/requests.rs`) or
    /// [`ScatteredEntry::ticket`]: the upgrade is refused.
    #[test]
    fn an_order_of_an_older_main_process_is_undone_on_its_own() {
        for replayed in [false, true] {
            let mut main = Supervised::with_workers(1);
            if replayed {
                main.replay(&[add("a.example.com")]);
            } else {
                main.order(add("a.example.com"));
            }
            let mut main = main.upgraded_with(without_claims);
            assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            assert_eq!(main.frontends(), 1);
            main.wait(TIMEOUT + PER_ENTRY + TICK);
            assert_eq!(main.frontends(), 0);
        }
    }

    /// What the worker launched in position `worker` was asked since the last look.
    fn asked(main: &mut Supervised, worker: usize) -> Vec<Request> {
        let orders = main.received(worker);
        orders.into_iter().map(|order| order.content).collect()
    }

    /// A worker that starts while an order is in flight finds it in its first state,
    /// and nobody asks what it makes of the order. When the order is undone, it is on
    /// that worker too, and on the silent one, which may still do it. The undo goes on
    /// when the main process is replaced. An order that a worker accepted stays on both.
    ///
    /// TO SEE THIS RED: delete the call of [`RollbackLedger::worker_started`] in
    /// `Server::launch_worker_awaiting_status`
    /// (`crates/bin/src/command/server/workers.rs`), or one call of
    /// `undo_on_carriers` (`crates/bin/src/command/requests.rs`). The new worker
    /// then routes to a frontend that the main process has forgotten, as long as
    /// this worker runs.
    #[test]
    fn an_order_is_undone_on_the_worker_that_started_with_it() {
        for replayed in [false, true] {
            for accepted in [false, true] {
                let mut main = Supervised::with_workers(1);
                if replayed {
                    main.replay(&[add("a.example.com")]);
                } else {
                    main.order(add("a.example.com"));
                }
                main.hub
                    .launch_new_worker(None)
                    .expect("the system launches a worker");
                main.answer(1, ResponseStatus::Ok);
                if accepted {
                    main.answer(0, ResponseStatus::Ok);
                } else {
                    assert_eq!(asked(&mut main, 0).len(), 1, "it is never answered");
                }
                main.wait(TIMEOUT + PER_ENTRY + TICK);

                assert_eq!(main.frontends(), usize::from(accepted));
                let undo = [Request::from(remove("a.example.com"))];
                let undone: &[_] = if accepted { &[] } else { &undo };
                assert_eq!(asked(&mut main, 0), undone, "accepted: {accepted}");
                if accepted {
                    assert_eq!(asked(&mut main, 1), []);
                    continue;
                }
                assert_eq!(main.hub.live_task_count(), 1);
                let mut main = main.upgraded();
                assert_eq!(asked(&mut main, 1), [remove("a.example.com").into()]);
                main.wait(TICK);
                assert_eq!(main.hub.live_task_count(), 1, "it waits for the worker");
                main.wait(TIMEOUT);
                assert_eq!(main.hub.live_task_count(), 0);
            }
        }
    }

    /// A worker whose upgrade is aborted has to listen again on what the main state
    /// holds active. An activation that this worker refused, and that another one has not
    /// answered yet, is part of it: when it is undone, that worker stops listening. The
    /// other orders in flight are not undone there, since the worker refused them and was
    /// not given them again. The one that said nothing is told to undo both.
    ///
    /// TO SEE THIS RED: delete the call of [`RollbackLedger::worker_listens`] in
    /// `Server::have_worker_listen` (`crates/bin/src/command/server.rs`), or have it
    /// take every order.
    #[test]
    fn an_activation_is_undone_on_the_worker_made_to_listen_with_it() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut main = Supervised::with_workers(2);
        main.order(RequestType::AddHttpListener(HttpListenerConfig {
            address,
            ..HttpListenerConfig::default()
        }));
        main.answer(0, ResponseStatus::Ok);
        main.answer(1, ResponseStatus::Ok);
        let activation = RequestType::ActivateListener(ActivateListener {
            address,
            proxy: ListenerType::Http.into(),
            from_scm: false,
            interface: None,
        });
        main.order(activation.to_owned());
        main.order(add("a.example.com"));
        main.answer(0, ResponseStatus::Failure);
        assert_eq!(asked(&mut main, 1).len(), 2, "they are never answered");

        let (server, client) = main.hub.get_client_mut(&main.client).expect("the client");
        upgrade_worker(server, client, 0);
        main.answer(0, ResponseStatus::Failure);
        assert_eq!(asked(&mut main, 0), [activation.into()]);

        main.wait(TIMEOUT + TICK);
        assert_eq!(main.frontends(), 0);
        let undo = RequestType::DeactivateListener(DeactivateListener {
            address,
            proxy: ListenerType::Http.into(),
            to_scm: false,
            interface: None,
        });
        let mut told = asked(&mut main, 1);
        assert_eq!(told.len(), 2, "the silent worker undoes both");
        told.retain(|order| *order != remove("a.example.com").into());
        assert_eq!(told, [undo.to_owned().into()]);
        assert_eq!(asked(&mut main, 0), [undo.into()]);
    }

    /// The undo of a late order waits for a newer one, and the main process is replaced
    /// meanwhile: the next one still knows which worker was late. The worker has the
    /// listener that it added late, and refuses to activate it.
    ///
    /// TO SEE THIS RED: put `#[serde(skip)]` on [`Owed::silent`].
    #[test]
    fn an_undo_that_waits_keeps_its_late_workers_across_an_upgrade() {
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8080);
        let mut main = Supervised::with_workers(1);
        main.order(RequestType::AddHttpListener(HttpListenerConfig {
            address,
            ..HttpListenerConfig::default()
        }));
        main.wait(TIMEOUT / 2);
        main.order(RequestType::ActivateListener(ActivateListener {
            address,
            proxy: ListenerType::Http.into(),
            from_scm: false,
            interface: None,
        }));
        main.wait(TIMEOUT / 2 + TICK);
        assert_eq!(main.hub.rollbacks.live_tickets(), 2, "the older one waits");

        let mut main = main.upgraded();
        let mut orders = main.received(0);
        assert_eq!(orders.len(), 2, "no undo yet");
        let activation = orders.split_off(1);
        main.answer_to(0, orders, ResponseStatus::Ok);
        main.answer_to(0, activation, ResponseStatus::Failure);
        assert!(main.hub.state.http_listeners.is_empty());
        let undo = RequestType::RemoveListener(RemoveListener {
            address,
            proxy: ListenerType::Http.into(),
            interface: None,
        });
        assert_eq!(asked(&mut main, 0), [undo.into()]);
    }

    /// When the main process is replaced, around the deadline of an order.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum HandOver {
        Never,
        BeforeTheDeadline,
        /// From a main process that kept its ledger for itself.
        BeforeTheDeadlineWithoutClaims,
        AfterTheDeadline,
    }

    /// The first of two workers refuses an order, and the second one is late: the time of
    /// the order is over before it reads it. It is told to undo it, behind it on the same
    /// channel, whether the client sent the order alone, in a file to reload or in a saved
    /// state, and when the main process is replaced. The first worker is told nothing. The
    /// client hears once that its order failed, and the answers of the late worker change
    /// nothing, whether it did the order or refused both.
    ///
    /// TO SEE THIS RED: delete the call of `TaskTable::workers_silent` in
    /// `CommandHub::handle_finishing_task` (`crates/bin/src/command/server.rs`), or
    /// answer no `silent` worker in the `None` arm of [`RollbackLedger::settle_order`].
    #[test]
    fn an_order_is_undone_on_the_worker_that_is_late() {
        const LISTENER: &str = "command_socket = \"sozu.sock\"\n\
             [[listeners]]\nprotocol = \"tcp\"\naddress = \"127.0.0.1:5432\"\n";
        let removed_listener = RequestType::RemoveListener(RemoveListener {
            address: SocketAddress::new_v4(127, 0, 0, 1, 5432),
            proxy: ListenerType::Tcp.into(),
            interface: None,
        });
        for way in ["live", "saved state", "reload"] {
            for hand_over in [
                HandOver::Never,
                HandOver::BeforeTheDeadline,
                HandOver::BeforeTheDeadlineWithoutClaims,
                HandOver::AfterTheDeadline,
            ] {
                for is_done_late in [true, false] {
                    let context = format!("{way}, {hand_over:?}, done late: {is_done_late}");
                    let mut main = Supervised::with_workers(2);
                    let undo = match way {
                        "live" => {
                            main.order(add("a.example.com"));
                            remove("a.example.com")
                        }
                        "saved state" => {
                            main.replay(&[add("a.example.com")]);
                            remove("a.example.com")
                        }
                        _ => {
                            main.reload(LISTENER);
                            removed_listener.to_owned()
                        }
                    };
                    main.answer(0, ResponseStatus::Failure);
                    if hand_over == HandOver::BeforeTheDeadline {
                        main = main.upgraded();
                    }
                    if hand_over == HandOver::BeforeTheDeadlineWithoutClaims {
                        main = main.upgraded_with(without_claims);
                    }
                    main.wait(TIMEOUT + 2 * PER_ENTRY + TICK);
                    assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
                    if hand_over == HandOver::AfterTheDeadline {
                        main = main.upgraded();
                    }

                    let orders = main.received(1);
                    let told: Vec<_> = (orders.iter())
                        .filter_map(|order| order.content.request_type.to_owned())
                        .filter(|order| !matches!(order, RequestType::ActivateListener(_)))
                        .collect();
                    assert_eq!(told.len(), 2, "{context}");
                    assert_eq!(compute_rollback(&told[0]), Some(undo.to_owned().into()));
                    assert_eq!(told[1], undo, "{context}");
                    assert_eq!(asked(&mut main, 0), [], "{context}");
                    assert_eq!(main.hub.live_task_count(), 1, "it waits for the undo");

                    let before = main.hub.state.hash_state();
                    let status = if is_done_late {
                        ResponseStatus::Ok
                    } else {
                        ResponseStatus::Failure
                    };
                    main.answer_to(1, orders, status);
                    assert_eq!(main.hub.live_task_count(), 0, "{context}");
                    assert_eq!(main.answers(), [], "the client was told already");
                    assert_eq!(main.hub.state.hash_state(), before);
                    assert_eq!(main.frontends(), 0, "{context}");
                    assert!(main.hub.state.tcp_listeners.is_empty(), "{context}");
                    assert_eq!(main.hub.rollbacks.live_tickets(), 0);
                }
            }
        }
    }

    /// A late worker is told to undo several orders on one frontend, the newest first,
    /// once all of them are over: it ends with the frontend that it had before. An order
    /// that comes after the undo is behind it on the channel, and stands.
    ///
    /// TO SEE THIS RED: in [`RollbackLedger::settle`], give the older `Unwind` before the
    /// newer one, or leave `silent` empty for one whose revert is `deferred`.
    #[test]
    fn a_late_worker_undoes_the_newest_order_first() {
        let mut main = Supervised::with_workers(1);
        main.order(add("a.example.com"));
        main.wait(TIMEOUT / 2);
        main.order(remove("a.example.com"));
        main.wait(TIMEOUT / 2 + TICK);
        assert_eq!(main.hub.rollbacks.live_tickets(), 2, "the older one waits");
        main.wait(TIMEOUT / 2);
        assert_eq!(main.hub.rollbacks.live_tickets(), 0);
        main.order(add("a.example.com"));

        let orders = main.received(0);
        let mut late = ConfigState::new();
        for order in &orders {
            late.dispatch(&order.content)
                .expect("the late worker does each order in turn");
        }
        let verbs: Vec<_> = orders
            .iter()
            .map(|order| order.content.to_owned())
            .collect();
        let (add, remove) = (
            Request::from(add("a.example.com")),
            Request::from(remove("a.example.com")),
        );
        assert_eq!(
            verbs,
            [&add, &remove, &add, &remove, &add].map(Clone::clone),
            "two orders, the undo of each, and the last order"
        );
        main.answer_to(0, orders, ResponseStatus::Ok);
        assert_eq!(late.hash_state(), main.hub.state.hash_state());
        assert_eq!(main.frontends(), 1);
        assert_eq!(main.last_answer().status, ResponseStatus::Ok as i32);
        assert_eq!(main.hub.live_task_count(), 0);
    }

    /// A worker refuses the removal of a frontend, then is late: it still has to refuse the
    /// add that follows, since it has the frontend. The undo of that add takes the
    /// frontend away from it, so the undo of the removal must follow, although it had
    /// answered the removal in time.
    ///
    /// TO SEE THIS RED: delete the call of `Owed::is_late_on` in [`RollbackLedger::settle`].
    #[test]
    fn a_late_worker_ends_with_the_frontend_that_it_refused_to_remove() {
        for first_is_short in [false, true] {
            let mut main = Supervised::with_workers(1);
            main.order(add("a.example.com"));
            let mut late = ConfigState::new();
            for order in main.received(0) {
                late.dispatch(&order.content).expect("it has the frontend");
                main.answer_to(0, vec![order], ResponseStatus::Ok);
            }
            if first_is_short {
                main.replay_as_written(&[remove("a.example.com")]);
            } else {
                main.order(remove("a.example.com"));
            }
            let refused = main.received(0);
            main.order(add("a.example.com"));
            if first_is_short {
                // The add ends first, and the removal is answered in between.
                main.wait(TIMEOUT + TICK);
            }
            main.answer_to(0, refused, ResponseStatus::Failure);
            main.wait(TIMEOUT + PER_ENTRY + TICK);

            assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            assert_eq!(main.frontends(), 1);
            let orders = main.received(0);
            assert_eq!(
                orders.len(),
                3,
                "the add, its undo, and that of the removal"
            );
            for order in orders {
                // It refuses what it cannot do.
                let _ = late.dispatch(&order.content);
            }
            assert_eq!(late.hash_state(), main.hub.state.hash_state());
        }
    }

    /// Nothing is undone on a late worker when the order stands, or when nothing undoes
    /// it: another worker accepted the frontend, and the cluster has no inverse. Nor is
    /// anything sent to a worker that is gone.
    ///
    /// TO SEE THIS RED: in [`RollbackLedger::settle`], release the inverse of an order
    /// that is kept, or drop `takes_orders` from `Server::scatter_on_workers`
    /// (`crates/bin/src/command/server.rs`).
    #[test]
    fn a_late_worker_is_told_nothing_of_an_order_that_stands() {
        let mut main = Supervised::with_workers(2);
        main.order(add("a.example.com"));
        main.order(add_cluster("cluster_1"));
        main.answer(0, ResponseStatus::Ok);
        main.wait(TIMEOUT + TICK);
        assert_eq!(asked(&mut main, 1).len(), 2, "the two orders, and no undo");
        assert_eq!(main.frontends(), 1);
        assert_eq!(main.hub.live_task_count(), 0);

        let mut main = Supervised::with_workers(2);
        main.order(add("a.example.com"));
        main.answer(0, ResponseStatus::Failure);
        assert_eq!(asked(&mut main, 1).len(), 1, "it is never answered");
        for worker in main.hub.workers.values_mut().filter(|it| it.id == 1) {
            worker.run_state = RunState::Stopped;
        }
        main.wait(TIMEOUT + TICK);
        assert_eq!(main.frontends(), 0);
        assert_eq!(asked(&mut main, 1), []);
        main.wait(Duration::ZERO);
        assert_eq!(main.hub.live_task_count(), 0, "nobody is waited for");
    }

    /// What a cold start keeps, a slow worker keeps: it is told to undo only what the main
    /// process undoes. That is nothing of a configuration file that no worker refused, the
    /// listener that another worker refused, with its frontend, and what the saved state
    /// holds, for which the end of the time is a refusal.
    ///
    /// TO SEE THIS RED: in [`PerEntryGatherer::settle`], give no `silent` worker to
    /// [`RollbackLedger::settle_order`] for another `Origin` than `Client`, or release
    /// the inverse of an entry that is kept.
    #[test]
    fn a_cold_start_undoes_on_a_slow_worker_what_the_main_process_undoes() {
        const CONFIGURATION: &str = r#"
            command_socket = "sozu.sock"
            worker_count = 2

            [[listeners]]
            protocol = "http"
            address = "127.0.0.1:8080"

            [clusters.cluster_1]
            protocol = "http"
            frontends = [{ address = "127.0.0.1:8080", hostname = "a.example.com" }]
            backends = [{ address = "127.0.0.1:1026" }]
            "#;
        for (is_saved, is_refused, is_undone) in [
            (false, false, false),
            (false, true, true),
            (true, false, true),
        ] {
            let mut main = Supervised::with_workers(2);
            if is_saved {
                let saved = main.save(&[add("b.example.com")]);
                let saved = saved.to_str().expect("a UTF-8 path");
                load_state(&mut main.hub.server, None, saved);
            } else {
                main.starts_with(CONFIGURATION);
            }
            if is_refused {
                main.answer(0, ResponseStatus::Failure);
            }
            let sent = asked(&mut main, 1);
            assert_eq!(sent.len(), if is_saved { 1 } else { 5 });
            main.wait(2 * TIMEOUT);

            let kept = usize::from(!is_undone);
            assert_eq!(main.frontends(), kept, "{is_saved} {is_refused}");
            assert_eq!(main.hub.state.http_listeners.len(), kept);
            // Neither the cluster, nor its backend, nor the activation has an inverse.
            let mut undone: Vec<_> = (sent.iter().rev())
                .filter_map(|order| compute_rollback(order.request_type.as_ref()?))
                .collect();
            if !is_undone {
                undone.clear();
            }
            assert_eq!(asked(&mut main, 1), undone, "{is_saved} {is_refused}");
        }
    }

    /// A late worker that refused the order has nothing to undo, and says so: this is no
    /// failure. The log only tells of a worker that
    /// has not answered the undo, after the replacement of the main process too, and of one
    /// that started with the order and refuses the undo.
    ///
    /// TO SEE THIS RED: in `UndoTask::on_finish` (`crates/bin/src/command/requests.rs`),
    /// count every refusal, or restore the undo of a former main process as a
    /// `WorkerTask`.
    #[test]
    fn a_late_worker_with_nothing_to_undo_is_no_failure() {
        let log = tempfile::NamedTempFile::new().expect("a log");
        let target = format!("file://{}", log.path().display());
        Logger::init("UNDO".to_owned(), "warn", &target, false, None, None, None)
            .expect("the log is a file");
        let refused = Some(ResponseStatus::Failure);
        for (is_new, answer, warned) in [
            (false, refused, None),
            (false, None, Some("1 of the 1")),
            (true, refused, Some("1 of the 1")),
        ] {
            for is_upgraded in [false, true] {
                let mut main = Supervised::with_workers(1);
                main.order(add("a.example.com"));
                if is_new {
                    main.hub
                        .launch_new_worker(None)
                        .expect("the system launches a worker");
                    main.answer(1, ResponseStatus::Ok);
                    main.answer(0, ResponseStatus::Failure);
                } else {
                    main.wait(TIMEOUT + TICK);
                }
                if is_upgraded {
                    main = main.upgraded();
                }
                LOGGER.with(|logger| logger.borrow_mut().flush());
                log.as_file().set_len(0).expect("an empty log");
                if let Some(status) = answer {
                    main.answer(usize::from(is_new), status);
                }
                main.wait(TIMEOUT + TICK);
                assert_eq!(main.hub.live_task_count(), 0);

                LOGGER.with(|logger| logger.borrow_mut().flush());
                let written = std::fs::read_to_string(log.path()).expect("the log");
                let said: Vec<_> = (written.lines())
                    .filter(|line| !line.contains("Got a response for an unknown task"))
                    .collect();
                assert_eq!(said.len(), usize::from(warned.is_some()), "{written}");
                assert!(
                    warned.is_none_or(|warned| written.contains(warned)),
                    "{written}"
                );
            }
        }
    }

    /// The object of an unacknowledged order may be gone when the order is
    /// undone: here with its cluster, whose removal a worker accepted. The state
    /// has nothing left to undo, and nothing changes.
    ///
    /// TO SEE THIS RED: in one of the two `Ok(None)` arms for an undo, in
    /// `WorkerTask::on_finish` or in `revert_unacknowledged`
    /// (`crates/bin/src/command/requests.rs`), panic.
    #[test]
    fn an_inverse_with_nothing_left_to_undo_changes_nothing() {
        for replayed in [false, true] {
            let mut main = Supervised::with_workers(2);
            let cluster = Cluster {
                cluster_id: "cluster_1".to_owned(),
                ..Cluster::default()
            };
            main.hub
                .state
                .dispatch(&RequestType::AddCluster(cluster).into())
                .expect("the cluster of the frontend");
            if replayed {
                main.replay(&[add("a.example.com")]);
            } else {
                main.order(add("a.example.com"));
            }
            main.answer(0, ResponseStatus::Failure);
            main.order(RequestType::RemoveCluster("cluster_1".to_owned()));
            main.answer(0, ResponseStatus::Ok);
            assert_eq!(main.frontends(), 0, "it went with its cluster");
            let before = main.hub.state.hash_state();

            main.wait(TIMEOUT + PER_ENTRY + TICK);
            assert_eq!(main.hub.state.hash_state(), before);
            assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
            assert_eq!(main.hub.rollbacks.live_tickets(), 0);
        }
    }

    /// The frontend of an order that nobody acknowledges goes with its cluster before the
    /// order is over: the main process has nothing left to undo. Nor has a worker that
    /// removed the cluster too. But a worker that had refused the cluster refuses its
    /// removal as well, and still has the frontend: the undo takes it away, from a late
    /// worker and from one that started with the order, even if the cluster is back.
    ///
    /// TO SEE THIS RED: send nothing in one of the two `Ok(None)` arms for an undo, in
    /// `crates/bin/src/command/requests.rs`. Or in `ConfigState::undo`
    /// (`crates/command/src/state.rs`), return the error once the cluster is back.
    #[test]
    fn a_frontend_that_went_with_its_cluster_stays_on_no_worker() {
        for case in 0..16 {
            let [replayed, is_new, has_cluster, is_back] = [1, 2, 4, 8].map(|bit| case & bit != 0);
            let mut main = Supervised::with_workers(1);
            main.order(add_cluster("cluster_1"));
            let answer = if has_cluster {
                ResponseStatus::Ok
            } else {
                ResponseStatus::Failure
            };
            main.answer(0, answer);
            let mut state = main.hub.state.clone();
            if replayed {
                main.replay(&[add("a.example.com")]);
            } else {
                main.order(add("a.example.com"));
            }
            if is_new {
                main.hub
                    .launch_new_worker(None)
                    .expect("the system launches a worker");
                main.answer(1, ResponseStatus::Ok);
                state = main.hub.state.clone();
            }
            if !has_cluster {
                state.clusters.clear();
            }
            main.order(RequestType::RemoveCluster("cluster_1".to_owned()));
            assert_eq!(main.frontends(), 0, "it goes with its cluster");
            if is_back {
                main.order(add_cluster("cluster_1"));
            }
            if is_new {
                main.answer(0, ResponseStatus::Failure);
            } else {
                main.wait(TIMEOUT + PER_ENTRY + TICK);
            }

            let worker = usize::from(is_new);
            for order in main.received(worker) {
                let status = match state.dispatch(&order.content) {
                    Err(error) if !state.removed_with_its_cluster(&order.content, &error) => {
                        ResponseStatus::Failure
                    }
                    _ => ResponseStatus::Ok,
                };
                main.answer_to(worker, vec![order], status);
            }
            let context = format!("{replayed} {is_new} {has_cluster} {is_back}");
            assert_eq!(state.count_frontends(), 0, "{context}");
            assert_eq!(main.hub.live_task_count(), 0, "{context}");
        }
    }

    fn add_listener(port: u16) -> RequestType {
        RequestType::AddHttpListener(HttpListenerConfig {
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            ..HttpListenerConfig::default()
        })
    }

    fn activate(port: u16) -> RequestType {
        RequestType::ActivateListener(ActivateListener {
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            proxy: ListenerType::Http.into(),
            from_scm: false,
            interface: None,
        })
    }

    fn deactivate(port: u16) -> RequestType {
        RequestType::DeactivateListener(DeactivateListener {
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            proxy: ListenerType::Http.into(),
            to_scm: false,
            interface: None,
        })
    }

    fn remove_listener(port: u16) -> RequestType {
        RequestType::RemoveListener(RemoveListener {
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            proxy: ListenerType::Http.into(),
            interface: None,
        })
    }

    /// `main` accepts traffic on more listeners than one message can give the sockets of.
    /// Returns the messages that a worker gives them in, and the socket that stands for
    /// each of them there.
    fn many_listeners(main: &mut Supervised) -> (Vec<Listeners>, TcpListener) {
        let socket = TcpListener::bind("127.0.0.1:0").expect("a listening socket");
        let mut listeners = Listeners::default();
        for port in 10_000..10_201 {
            for order in [add_listener(port), activate(port)] {
                let accepted = main.hub.state.dispatch(&order.into());
                accepted.expect("a new listener");
            }
            let address = SocketAddress::new_v4(127, 0, 0, 1, port);
            listeners.http.push((address.into(), socket.as_raw_fd()));
        }
        let messages = listeners.into_batches().expect("messages");
        assert_eq!(messages.len(), 2);
        (messages, socket)
    }

    /// The client has the worker `id` replaced.
    fn upgrade(main: &mut Supervised, id: WorkerId) {
        let (server, client) = main.hub.get_client_mut(&main.client).expect("the client");
        upgrade_worker(server, client, id);
    }

    fn is_handing_over(main: &Supervised) -> bool {
        matches!(
            main.hub.generate_upgrade_data(main.client),
            Err(HubError::RestoreTask(
                TaskSnapshotError::ListenerHandoffInFlight
                    | TaskSnapshotError::WorkerReadinessInFlight
                    | TaskSnapshotError::OldWorkerRestoreInFlight
            ))
        )
    }

    /// Two workers that said nothing of a new listener, of its activation and of a frontend
    /// when the time of these orders is over. The client asked for the replacement of the
    /// first one meanwhile, if `is_upgraded`. Returns what this client is told by then.
    fn late_workers(is_upgraded: bool) -> (Supervised, Vec<Response>) {
        let mut main = Supervised::with_workers(2);
        many_listeners(&mut main);
        main.order(add_listener(9_999));
        main.order(activate(9_999));
        main.order(add("a.example.com"));
        main.wait(TIMEOUT / 2);
        if is_upgraded {
            upgrade(&mut main, 0);
        }
        main.wait(TIMEOUT / 2);
        main.answers();
        main.wait(TICK);
        let answers = main.answers();
        (main, answers)
    }

    /// How a worker that is asked for its listening sockets, in several messages, keeps
    /// them.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kept {
        Refuses,
        SaysNothing,
        Dies,
    }

    /// A worker that hands its listening sockets over in several messages gives up when an
    /// order changes a listener. The clients are asked to come back later with such an
    /// order, and what the worker has to undo there waits for the end, even when nothing
    /// comes of it. All the rest goes on: the client of the order hears the same at the
    /// same time, the other worker undoes everything at once, and this one the frontend.
    /// The undos keep their order, and the main process can be replaced right behind.
    ///
    /// TO SEE THIS RED: in `undo_on_carriers` (`crates/bin/src/command/requests.rs`), hold
    /// nothing back, or an undo of any kind, or for every worker. Or never call
    /// `undo_what_waited`.
    #[test]
    fn a_worker_undoes_the_change_of_a_listener_behind_its_handoff() {
        let (_, usual) = late_workers(false);
        assert_eq!(usual.len(), 3);
        for kept in [Kept::Refuses, Kept::SaysNothing, Kept::Dies] {
            let (mut main, answers) = late_workers(true);
            assert_eq!(answers, usual, "{kept:?}");
            let undo = [deactivate(9_999), remove_listener(9_999)].map(Request::from);
            let frontend = Request::from(remove("a.example.com"));
            let told = asked(&mut main, 1).split_off(3);
            assert!(told.iter().eq(undo.iter().chain([&frontend])), "{told:?}");
            let mut orders = main.received(0).split_off(3);
            assert_eq!(orders.len(), 2, "{orders:?}");
            assert_eq!(orders.pop().expect("the last one").content, frontend);
            assert!(is_handing_over(&main));

            match kept {
                Kept::Refuses => main.answer_to(0, orders, ResponseStatus::Failure),
                Kept::SaysNothing => main.wait(TIMEOUT / 2),
                Kept::Dies => {
                    let mut workers = main.hub.workers.iter();
                    let (token, _) = workers.find(|(_, worker)| worker.id == 0).expect("it");
                    let token = *token;
                    main.hub.on_worker_channel_closed(&token, 0);
                    main.wait(Duration::ZERO);
                }
            }
            assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
            assert_eq!(main.hub.unsettled().held_undos, 0, "{kept:?}");
            if kept == Kept::Dies {
                assert_eq!(asked(&mut main, 0), []);
                continue;
            }
            let mut main = main.upgraded();
            let orders = main.received(0);
            assert!(orders.iter().map(|order| &order.content).eq(&undo));
            main.answer_to(0, orders, ResponseStatus::Ok);
            assert_eq!(asked(&mut main, 0), []);
        }
    }

    /// The worker launched in position `worker` gives `batch` of its listening sockets.
    fn give(main: &Supervised, worker: usize, batch: &Listeners) {
        let (_, scm) = &main.system.launched.borrow()[worker];
        let scm = ScmSocket::new(scm.as_raw_fd()).expect("an SCM socket");
        scm.send_listeners(batch).expect("the sockets leave");
    }

    /// The main process gives the worker launched in position `worker` its listening
    /// sockets, then its first order.
    fn first_orders(main: &mut Supervised, worker: usize) -> Vec<WorkerRequest> {
        loop {
            let (channel, _) = &mut main.system.launched.borrow_mut()[worker];
            channel.handle_events(Ready::READABLE);
            let orders = extract_messages(channel);
            if !orders.is_empty() {
                return orders;
            }
            assert!(main.hub.turn().is_continue());
        }
    }

    /// A worker that started with an order in flight has it, and can be at any step of a
    /// handoff of its listening sockets when nobody else accepted this order in time. It is
    /// told to undo it once another worker listens in its place, or once it listens again
    /// itself, and not before: a worker that is replaced stays paused until its replacement
    /// is known to be gone. The one that takes over is told at once if it started with the
    /// order too, and so is the late one.
    ///
    /// TO SEE THIS RED: in `UpgradeWorkerTask::holds_listener_set`
    /// (`crates/bin/src/command/upgrade.rs`), answer `false` for a stage. Or in
    /// `Unwind::split_off`, leave the carriers where they are.
    #[test]
    fn a_worker_undoes_the_change_of_a_listener_behind_every_step_of_its_handoff() {
        const LATE: usize = 0;
        const OLD: usize = 1;
        const NEW: usize = 2;
        /// Prepare, two messages and the end, commit, then the start of the new worker and
        /// its first accept.
        const STEPS: [usize; 7] = [OLD, OLD, OLD, OLD, OLD, NEW, NEW];
        /// Behind the last step: the new worker refused one of its own, and has yet to exit.
        const EXIT: usize = 7;
        /// It never exits. The old worker stays paused, until someone asks again.
        const NO_EXIT: usize = 8;
        let undo = [Request::from(remove_listener(9_999))];
        let end_order = |main: &mut Supervised, context: &str| {
            main.wait(TIMEOUT / 2 + TICK);
            assert_eq!(main.hub.state.http_listeners.len(), 201, "{context}");
            assert_eq!(asked(main, LATE).split_off(1), undo);
        };
        let histories = (0..7).flat_map(|at| (at..=7).map(move |end| (at, end)));
        let slow = [EXIT, NO_EXIT].map(|at| [(at, 5), (at, 6)]);
        for (undone_at, refused_at) in histories.chain(slow.into_iter().flatten()) {
            let context = format!("undone at step {undone_at}, refused at step {refused_at}");
            let mut main = Supervised::with_workers(1);
            let (messages, _socket) = many_listeners(&mut main);
            let mut messages = messages.into_iter();
            main.order(add_listener(9_999));
            let launched = main.hub.launch_new_worker(None);
            launched.expect("the system launches a worker");
            main.answer(OLD, ResponseStatus::Ok);
            main.wait(TIMEOUT / 2);
            upgrade(&mut main, 1);
            for (step, worker) in STEPS.into_iter().enumerate() {
                let mut orders = if step == 5 {
                    first_orders(&mut main, NEW)
                } else {
                    main.received(worker)
                };
                if step == undone_at {
                    end_order(&mut main, &context);
                    if step >= 5 {
                        assert_eq!(asked(&mut main, NEW), undo, "{context}");
                    }
                }
                assert_eq!(main.received(OLD), [], "{context}");
                assert!(is_handing_over(&main), "{context}");
                assert_eq!(orders.len(), 1, "{context}: {orders:?}");
                if let Some(RequestType::ListenerHandoff(handoff)) = &orders[0].content.request_type
                    && handoff.batch.is_some()
                {
                    give(&main, OLD, &messages.next().unwrap_or_default());
                }
                let exited = WaitStatus::Exited(Pid::from_raw(WORKER_PID), 0);
                if step != refused_at {
                    main.answer_to(worker, std::mem::take(&mut orders), ResponseStatus::Ok);
                    continue;
                }
                if undone_at < EXIT {
                    main.system.status.set(exited);
                }
                main.answer_to(worker, std::mem::take(&mut orders), ResponseStatus::Failure);
                if undone_at >= EXIT {
                    end_order(&mut main, &context);
                    assert_eq!(main.received(OLD), [], "{context}");
                    assert!(is_handing_over(&main), "{context}");
                }
                if undone_at == EXIT {
                    main.system.status.set(exited);
                    // The main process looks whether it has exited every 20 ms.
                    main.wait(Duration::from_millis(20) + TICK);
                } else if undone_at == NO_EXIT {
                    main.wait(TIMEOUT);
                }
                break;
            }
            if (4..7).contains(&refused_at) && undone_at != NO_EXIT {
                let resume = main.received(OLD);
                assert_eq!(resume.len(), 1, "{context}: {resume:?}");
                if undone_at % 2 == 0 {
                    main.answer_to(OLD, resume, ResponseStatus::Ok);
                } else {
                    // It never says that it listens again, and has the order all the same.
                    main.wait(TIMEOUT + TICK);
                }
            }
            let mut told = asked(&mut main, OLD);
            if refused_at == 7 {
                let stop = told.remove(0);
                assert_eq!(stop, RequestType::SoftStop(SoftStop {}).into(), "{context}");
            }
            assert_eq!(told, undo, "{context}");
        }
    }

    /// A worker that owes sockets since an older upgrade is asked where it is before it is
    /// told to prepare another handoff. The time of an order can be over in the turn in which
    /// it answers: the undo then finds the new handoff already on its way to this worker, and
    /// waits for it too.
    ///
    /// TO SEE THIS RED: in `Server::hands_listeners_over`
    /// (`crates/bin/src/command/server/workers.rs`), do not look at the queued tasks.
    #[test]
    fn a_worker_undoes_the_change_of_a_listener_behind_a_handoff_of_the_same_turn() {
        let mut main = Supervised::with_workers(1);
        many_listeners(&mut main);
        upgrade(&mut main, 0);
        main.answer(0, ResponseStatus::Ok);
        main.wait(TIMEOUT + TICK);
        assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
        assert_eq!(main.received(0).len(), 1, "it gives no socket");

        upgrade(&mut main, 0);
        main.order(add_listener(9_999));
        let orders = main.received(0);
        let status = Request::from(RequestType::Status(Status {}));
        assert_eq!(orders[0].content, status, "it is asked where it is");
        let answer = WorkerResponse::ok(&orders[0].id);
        main.hub.handle_worker_response(0, answer);
        main.wait(TIMEOUT + TICK);
        assert_eq!(main.hub.state.http_listeners.len(), 201, "it is undone");
        let prepare = main.received(0);
        assert_eq!(prepare.len(), 1, "{prepare:?}");
        main.answer_to(0, prepare, ResponseStatus::Failure);
        assert_eq!(asked(&mut main, 0), [remove_listener(9_999).into()]);
    }

    /// The last task of a handoff can end just before the main process reads that it is to
    /// be replaced. What a worker has yet to undo is not lost: the main process stays, unless
    /// this worker is gone.
    ///
    /// TO SEE THIS RED: in `CommandHub::generate_upgrade_data`
    /// (`crates/bin/src/command/server.rs`), do not ask `Server::owes_an_undo`. Or do not look
    /// there for the worker.
    #[test]
    fn a_main_process_is_not_replaced_while_a_worker_has_an_undo_to_come() {
        let cases = [
            (vec![0], vec![], false),
            (vec![], vec![0], false),
            (vec![1], vec![1], true),
        ];
        for (carriers, silent, is_replaced) in cases {
            let mut main = Supervised::with_workers(1);
            let undo = Unwind {
                inverse: Request::from(remove_listener(9_999)).into(),
                deferred: false,
                carriers,
                silent,
            };
            let context = format!("{undo:?}");
            main.hub.held_undos.push(undo);
            assert_eq!(is_handing_over(&main), !is_replaced, "{context}");
            let handed_over = main.hub.generate_upgrade_data(main.client);
            assert_eq!(handed_over.is_ok(), is_replaced, "{context}");
        }
    }

    /// A file that turns out to be broken ends its replay on the spot. No answer
    /// settles its entries any more, so all their claims go with it.
    ///
    /// TO SEE THIS RED: give back the claim of one entry only in the
    /// `Gatherer::take_rollback_tickets` of [`PerEntryGatherer`].
    #[test]
    fn a_replay_that_stops_halfway_gives_back_every_claim() {
        let mut main = Supervised::with_workers(1);
        let saved = main.save(&[add("a.example.com"), add("b.example.com")]);
        File::options()
            .append(true)
            .open(&saved)
            .and_then(|mut file| file.write_all(b"not an entry"))
            .expect("the end of the file is broken");

        main.load(&saved);
        assert_eq!(main.last_answer().status, ResponseStatus::Failure as i32);
        assert_eq!(main.frontends(), 2, "what was read before stays");
        assert_eq!(main.hub.rollbacks.live_tickets(), 0);
    }

    /// Every claim has an owner or is given back: when no task has the number it
    /// was made for, and when the task keeps no claim.
    ///
    /// TO SEE THIS RED: keep the claim that is not `adopted` in
    /// `Server::adopt_rollback_ticket` (`crates/bin/src/command/server.rs`). Every
    /// older order on its object would then wait for it forever.
    #[test]
    fn a_claim_that_no_task_takes_is_given_back() {
        let mut main = Supervised::with_workers(1);
        main.order(add("a.example.com"));
        let live_order = main.hub.peek_next_task_id() - 1;
        let nobody = main.hub.peek_next_task_id();
        for task in [live_order, nobody] {
            let ticket = main
                .hub
                .rollbacks
                .owe(remove("b.example.com").into())
                .expect("a keyed inverse");
            main.hub.adopt_rollback_ticket(task, 0, ticket);
            assert_eq!(main.hub.rollbacks.live_tickets(), 1, "that of the order");
        }
    }
    /// The cluster `cluster_id` of a configuration file, with a backend, and one
    /// frontend by element of `fronts`: what comes after its address. The frontends with
    /// a certificate are HTTPS ones.
    fn declared(cluster_id: &str, https: bool, fronts: &[&str]) -> String {
        format!(
            "[clusters.{cluster_id}]\nprotocol = \"http\"\n{}\
             backends = [{{ address = \"127.0.0.1:1026\" }}]\n",
            frontends(https, fronts)
        )
    }

    /// The key `frontends` of a cluster, or of the top level of the file.
    fn frontends(https: bool, fronts: &[&str]) -> String {
        let assets = concat!(env!("CARGO_MANIFEST_DIR"), "/../lib/assets");
        let certificate = if https {
            format!(
                ", certificate = \"{assets}/local-certificate.pem\", key = \"{assets}/local-key.pem\""
            )
        } else {
            String::new()
        };
        let fronts: Vec<_> = fronts
            .iter()
            .map(|front| format!("{{ address = \"127.0.0.1:8080\"{certificate}, {front} }}"))
            .collect();
        format!("frontends = [{}]\n", fronts.join(", "))
    }

    /// The client reloads a file that holds `clusters`, and the workers are sent the
    /// orders that this returns.
    fn reloaded(main: &mut Supervised, clusters: &[String]) -> Vec<WorkerRequest> {
        main.reload(&format!(
            "command_socket = \"sozu.sock\"\n{}",
            clusters.concat()
        ));
        main.received(0)
    }

    /// The same, and the worker takes them all.
    fn reloaded_well(main: &mut Supervised, clusters: &[String]) -> Vec<Request> {
        let orders = reloaded(main, clusters);
        main.answer_to(0, orders.to_owned(), ResponseStatus::Ok);
        orders.into_iter().map(|order| order.content).collect()
    }

    /// The orders of `orders` that change an HTTP or HTTPS frontend.
    fn on_frontends(orders: Vec<Request>) -> Vec<RequestType> {
        let is_on_frontend =
            |order: &Request| rollback_key(order).is_some_and(|key| key.starts_with("http"));
        orders
            .into_iter()
            .filter(is_on_frontend)
            .filter_map(|order| order.request_type)
            .collect()
    }

    /// The frontends of the main process, in the order of a replay.
    fn held(main: &Supervised) -> Vec<HttpFrontend> {
        let http = main.hub.state.http_fronts_in_replay_order(None);
        let https = main.hub.state.https_fronts_in_replay_order(None);
        http.chain(https).cloned().collect()
    }

    /// A reload replaces the frontend that changed in the file, and names the cluster
    /// that it leaves. The replacement comes after the backend of the new cluster. The
    /// client is told how many there are, by the next main process too, and the same
    /// file again changes nothing (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`
    /// (`crates/bin/src/command/requests.rs`), leave the frontend in the orders of the
    /// file, or name the new cluster as the current one. Or have `load_static_config`
    /// send the replacements first.
    #[test]
    fn a_reload_replaces_the_frontend_that_changed_in_the_file() {
        const PLAIN: &str = r#"hostname = "a.example.com""#;
        const CHANGED: &str = r#"hostname = "a.example.com", required_auth = true, priority = 3"#;
        for https in [false, true] {
            for is_upgraded in [false, true] {
                let mut main = Supervised::with_workers(1);
                reloaded_well(&mut main, &[declared("cluster_1", https, &[PLAIN])]);

                let new = [
                    declared("cluster_1", https, &[]),
                    declared("cluster_2", https, &[CHANGED]),
                ];
                let orders = reloaded(&mut main, &new);
                if is_upgraded {
                    main = main.upgraded();
                }
                main.answer_to(0, orders.to_owned(), ResponseStatus::Ok);
                let answer = main.last_answer();
                assert_eq!(answer.status, ResponseStatus::Ok as i32);
                assert!(
                    answer
                        .message
                        .ends_with("; replacements of changed frontends: 1"),
                    "{answer:?}"
                );
                let expected = RequestHttpFrontend {
                    address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
                    path: PathRule::prefix(String::new()),
                    required_auth: Some(true),
                    priority: Some(3),
                    ..routed_to("a.example.com", "cluster_2")
                };
                let expected = replace(https, &expected, "cluster_1");
                assert_eq!(
                    orders.last().map(|order| &order.content),
                    Some(&expected.to_owned().into()),
                    "the last order, HTTPS: {https}"
                );
                let sent = orders.into_iter().map(|order| order.content).collect();
                assert_eq!(on_frontends(sent), [expected]);
                let after = held(&main);
                assert!(
                    matches!(after.as_slice(), [front]
                        if front.cluster_id.as_deref() == Some("cluster_2")
                            && front.required_auth == Some(true)
                            && front.priority == Some(3)),
                    "{after:?}"
                );
                assert_eq!(main.hub.rollbacks.live_tickets(), 0);

                assert_eq!(on_frontends(reloaded_well(&mut main, &new)), []);
                assert!(!main.last_answer().message.contains("changed frontends"));
                assert_eq!(held(&main), after);
            }
        }
    }

    /// The frontend of a cluster goes to the top level of the file, where two clusters
    /// share it: a reload makes it so, moves the weights, and gives the frontend back to
    /// one cluster, by one replacement each time. Each comes after the clusters that it
    /// names, and the same file again changes nothing (sozu-proxy/sozu#2009).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`
    /// (`crates/bin/src/command/requests.rs`), drop the arm of
    /// `AddHttpFrontendWithWeightedClusters`: the state refuses the add. Or in
    /// `Config::generate_config_messages` (`crates/command/src/config.rs`), send the
    /// frontends of the top level before the clusters.
    #[test]
    fn a_reload_moves_the_weights_of_a_frontend() {
        const PLAIN: &str = r#"hostname = "a.example.com""#;
        for https in [false, true] {
            let alone = [
                declared("cluster_1", https, &[PLAIN]),
                declared("cluster_2", https, &[]),
            ];
            let shared = |first, second| {
                let front = format!(
                    r#"{PLAIN}, weighted_clusters = [
                        {{ cluster_id = "cluster_1", weight = {first} }},
                        {{ cluster_id = "cluster_2", weight = {second} }}]"#
                );
                [
                    frontends(https, &[&front]),
                    declared("cluster_1", https, &[]),
                    declared("cluster_2", https, &[]),
                ]
            };
            let mut main = Supervised::with_workers(1);
            reloaded_well(&mut main, &alone);
            for (file, expected) in [
                (&shared(95, 5)[..], "cluster_1: 95, cluster_2: 5"),
                (&shared(50, 50), "cluster_1: 50, cluster_2: 50"),
                (&alone, ""),
            ] {
                let orders = reloaded_well(&mut main, file);
                let is_replacement = |order: &Request| {
                    matches!(
                        (https, &order.request_type),
                        (
                            false,
                            Some(
                                RequestType::ReplaceHttpFrontend(_)
                                    | RequestType::ReplaceHttpFrontendWithWeightedClusters(_)
                            )
                        ) | (
                            true,
                            Some(
                                RequestType::ReplaceHttpsFrontend(_)
                                    | RequestType::ReplaceHttpsFrontendWithWeightedClusters(_)
                            )
                        )
                    )
                };
                assert_eq!(on_frontends(orders.to_owned()).len(), 1);
                // The frontend of a cluster goes with that cluster.
                let place = orders.iter().position(is_replacement).expect("replaced");
                let is_last = place == orders.len() - 1;
                assert!(is_last || expected.is_empty(), "{orders:?}");
                let after = held(&main);
                let shares: Vec<_> = after[0]
                    .weighted_clusters
                    .iter()
                    .map(|share| format!("{}: {}", share.cluster_id, share.weight))
                    .collect();
                assert_eq!((after.len(), shares.join(", ").as_str()), (1, expected));
                assert_eq!(on_frontends(reloaded_well(&mut main, file)), []);
                assert_eq!(held(&main), after);
            }
        }
    }

    /// The file says what the state holds, although a client spelled it another way:
    /// nothing is sent, and the client of the reload hears of no refusal
    /// (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`
    /// (`crates/bin/src/command/requests.rs`), compare the frontends with `==`, or not
    /// at all.
    #[test]
    fn a_reload_sends_nothing_for_a_frontend_that_did_not_change() {
        for https in [false, true] {
            let mut main = Supervised::with_workers(1);
            let front = RequestHttpFrontend {
                address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
                path: PathRule::prefix(String::new()),
                required_auth: Some(false),
                redirect: Some(RedirectPolicy::Forward.into()),
                priority: Some(0),
                ..frontend("a.example.com")
            };
            main.order(if https {
                RequestType::add_https_frontend(front)
            } else {
                RequestType::add_http_frontend(front)
            });
            main.answer(0, ResponseStatus::Ok);
            main.answers();

            let file = [declared(
                "cluster_1",
                https,
                &[r#"hostname = "a.example.com""#],
            )];
            assert_eq!(on_frontends(reloaded_well(&mut main, &file)), []);
            let answers = main.answers();
            let is_refusal = |answer: &&Response| {
                answer.message.contains("Skipping") || answer.message.contains("Could not execute")
            };
            assert_eq!(answers.iter().find(is_refusal), None, "HTTPS: {https}");
            assert_eq!(
                answers.last().map(|answer| answer.status),
                Some(ResponseStatus::Ok as i32)
            );
        }
    }

    /// Two clusters of a file declare the same route: the first one has it, as at a
    /// start, reload after reload. So it is when the first declaration is skipped, for its
    /// position or because it is not valid. When nobody holds the route, the second one
    /// still gets it from a first one that is not valid (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`
    /// (`crates/bin/src/command/requests.rs`), do not look at `seen`, or note only the
    /// keys of the frontends that are replaced.
    #[test]
    fn the_first_declaration_of_a_route_in_a_file_decides() {
        const PLAIN: &str = r#"hostname = "a.example.com""#;
        const CHANGED: &str = r#"hostname = "a.example.com", required_auth = true"#;
        const MOVED: &str = r#"hostname = "a.example.com", position = "PRE""#;
        const INVALID: &str = r#"hostname = "a.example.com", rewrite_host = "$HOST[9]""#;
        let route = |main: &Supervised| {
            let held = held(main).into_iter();
            held.map(|front| (front.cluster_id, front.required_auth))
                .collect::<Vec<_>>()
        };
        for https in [false, true] {
            let file = |first, second| {
                [
                    declared("cluster_1", https, &[first]),
                    declared("cluster_2", https, &[second]),
                ]
            };
            let mut main = Supervised::with_workers(1);
            reloaded_well(&mut main, &file(PLAIN, CHANGED));
            let before = route(&main);
            assert_eq!(before, [(Some("cluster_1".into()), None)]);
            for first in [PLAIN, MOVED, INVALID, PLAIN] {
                let orders = reloaded_well(&mut main, &file(first, CHANGED));
                assert_eq!(on_frontends(orders), [], "{first}, HTTPS: {https}");
                assert_eq!(route(&main), before, "{first}, HTTPS: {https}");
            }
            for _ in 0..2 {
                reloaded_well(&mut main, &file(CHANGED, PLAIN));
                assert_eq!(route(&main), [(Some("cluster_1".into()), Some(true))]);
            }

            let mut main = Supervised::with_workers(1);
            reloaded_well(&mut main, &file(INVALID, CHANGED));
            assert_eq!(route(&main), [(Some("cluster_2".into()), Some(true))]);
        }
    }

    /// A frontend that the file moves to another position is left as it is, its other
    /// settings included, and the client is told why (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`
    /// (`crates/bin/src/command/requests.rs`), give the new frontend the position of the
    /// stored one.
    #[test]
    fn a_reload_skips_a_frontend_whose_position_changed() {
        for https in [false, true] {
            let file = |front| [declared("cluster_1", https, &[front])];
            let mut main = Supervised::with_workers(1);
            reloaded_well(
                &mut main,
                &file(r#"hostname = "a.example.com", position = "PRE""#),
            );
            let before = held(&main);
            main.answers();

            let changed = r#"hostname = "a.example.com", position = "POST", required_auth = true"#;
            let orders = reloaded_well(&mut main, &file(changed));
            assert_eq!(on_frontends(orders), []);
            assert_eq!(held(&main), before);
            let answers = main.answers();
            assert!(
                answers.iter().any(|answer| {
                    answer.message.starts_with(
                        "Skipping a frontend of 127.0.0.1:8080 (cluster cluster_1) whose",
                    ) && answer.message.contains("is at position PRE")
                }),
                "{answers:?}"
            );
            let last = answers.last().expect("the end of the reload");
            assert_eq!(last.status, ResponseStatus::Ok as i32);
            assert!(
                last.message
                    .ends_with("; changed frontends skipped for their position: 1"),
                "{last:?}"
            );
        }
    }

    /// The file wins over a client on the frontends that it declares, and leaves the
    /// others alone: the one that a client added, and the one that it no longer declares
    /// (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `load_static_config` (`crates/bin/src/command/requests.rs`),
    /// drop the replacements.
    #[test]
    fn a_reload_overwrites_a_frontend_that_a_client_changed() {
        let mut main = Supervised::with_workers(1);
        const A: &str = r#"hostname = "a.example.com""#;
        const B: &str = r#"hostname = "b.example.com""#;
        reloaded_well(&mut main, &[declared("cluster_1", false, &[A, B])]);
        main.order(add("c.example.com"));
        let file = held(&main);
        let is_a = |front: &&HttpFrontend| front.hostname == "a.example.com";
        let stored = file.iter().find(is_a).expect("a frontend of the file");
        let changed = RequestHttpFrontend {
            required_auth: Some(true),
            ..stored.to_owned().into()
        };
        main.order(replace(false, &changed, "cluster_1"));
        main.answer(0, ResponseStatus::Ok);
        assert_ne!(held(&main), file);

        reloaded_well(&mut main, &[declared("cluster_1", false, &[A])]);
        assert_eq!(held(&main), file);
        assert_eq!(file.len(), 3);
    }

    /// The reload of a frontend that no worker takes, whether they refuse it or say
    /// nothing, gives the old one back at its place, although its priority had moved it
    /// (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `load_static_config` (`crates/bin/src/command/requests.rs`),
    /// ask [`compute_rollback`] for the inverse, or ask `undo_of_entry` for it once the
    /// state holds the new frontend.
    #[test]
    fn a_reload_that_no_worker_took_gives_the_old_frontend_back() {
        const A: &str = r#"hostname = "a.example.com", position = "PRE""#;
        const B: &str = r#"hostname = "b.example.com", position = "PRE""#;
        const CHANGED: &str = r#"hostname = "a.example.com", position = "PRE", priority = -1"#;
        for https in [false, true] {
            for refused in [false, true] {
                let mut main = Supervised::with_workers(1);
                reloaded_well(&mut main, &[declared("cluster_1", https, &[A, B])]);
                let before = held(&main);

                let orders = reloaded(&mut main, &[declared("cluster_1", https, &[CHANGED, B])]);
                assert_eq!(held(&main)[1].priority, Some(-1), "it is behind the other");
                if refused {
                    main.answer_to(0, orders, ResponseStatus::Failure);
                } else {
                    main.wait(2 * TIMEOUT);
                }
                assert_eq!(held(&main), before, "HTTPS: {https}, refused: {refused}");
                let answer = main.last_answer();
                assert_eq!(answer.status, ResponseStatus::Failure as i32);
                assert!(
                    answer
                        .message
                        .contains("reverted entries: 1; replacements of changed frontends: 1:"),
                    "{answer:?}"
                );
                assert_eq!(main.hub.rollbacks.live_tickets(), 0);
            }
        }
    }

    /// A client replaces a frontend, and a reload replaces it again before the workers
    /// answered. Each of the two may fail, and end first: what is left is the frontend of
    /// the newest one that a worker took, or the first one of all
    /// (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `load_static_config` (`crates/bin/src/command/requests.rs`),
    /// send the replacements with `Server::scatter_on` rather than
    /// `scatter_accepted_entry`.
    #[test]
    fn a_reload_and_a_client_that_replace_one_frontend_are_undone_newest_first() {
        const FILE: &str = r#"hostname = "a.example.com", position = "PRE""#;
        const B: &str = r#"hostname = "b.example.com", position = "PRE""#;
        const NEXT: &str = r#"hostname = "a.example.com", position = "PRE", priority = -2"#;
        for client_ends_first in [false, true] {
            for client_status in [ResponseStatus::Ok, ResponseStatus::Failure] {
                for reload_status in [ResponseStatus::Ok, ResponseStatus::Failure] {
                    let mut main = Supervised::with_workers(1);
                    reloaded_well(&mut main, &[declared("cluster_1", false, &[FILE, B])]);
                    let first = held(&main);
                    let by_client = RequestHttpFrontend {
                        priority: Some(-1),
                        ..first[0].to_owned().into()
                    };
                    main.order(replace(false, &by_client, "cluster_1"));
                    let of_client = main.received(0);
                    let after_client = held(&main);
                    let of_reload =
                        reloaded(&mut main, &[declared("cluster_1", false, &[NEXT, B])]);
                    let after_reload = held(&main);
                    assert_ne!(after_client, first);
                    assert_ne!(after_reload, after_client);

                    let mut ends = [(of_client, client_status), (of_reload, reload_status)];
                    if !client_ends_first {
                        ends.reverse();
                    }
                    for (orders, status) in ends {
                        main.answer_to(0, orders, status);
                    }
                    let expected = match (client_status, reload_status) {
                        (_, ResponseStatus::Ok) => after_reload,
                        (ResponseStatus::Ok, _) => after_client,
                        _ => first,
                    };
                    assert_eq!(
                        held(&main),
                        expected,
                        "client first: {client_ends_first}, {client_status:?}, {reload_status:?}"
                    );
                    assert_eq!(main.hub.rollbacks.live_tickets(), 0);
                }
            }
        }
    }

    /// A file moves the priorities of a protected frontend and of an open one below it,
    /// up or down: after each replacement, the protected one still comes first
    /// (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`
    /// (`crates/bin/src/command/requests.rs`), do not sort the replacements.
    #[test]
    fn a_scale_of_priorities_moves_without_an_open_frontend_on_top() {
        let front = |path: &str, priority: i32, is_protected: bool| {
            format!(
                "hostname = \"a.example.com\", path = \"{path}\", position = \"PRE\", \
                 priority = {priority}, required_auth = {is_protected}"
            )
        };
        // The order of the file is the wrong one for each move.
        let up = [front("/", 21, false), front("/admin", 22, true)];
        let down = [front("/admin", 2, true), front("/", 1, false)];
        let (up, down) = (
            up.each_ref().map(String::as_str),
            down.each_ref().map(String::as_str),
        );
        let mut main = Supervised::with_workers(1);
        reloaded_well(&mut main, &[declared("cluster_1", false, &down)]);
        for (file, count) in [(up, 2), (down, 2)] {
            let mut worker = main.hub.state.to_owned();
            let orders = on_frontends(reloaded_well(
                &mut main,
                &[declared("cluster_1", false, &file)],
            ));
            assert_eq!(orders.len(), count);
            for order in orders {
                worker.dispatch(&order.into()).expect("a replacement");
                let first = worker.http_fronts.values().max_by_key(|f| f.priority);
                assert_eq!(
                    first.and_then(|front| front.required_auth),
                    Some(true),
                    "{file:?}"
                );
            }
        }
    }

    /// A frontend on `path` of a file, at the position `PRE` unless `position` says
    /// otherwise.
    fn on_path(path: &str, position: &str, priority: i32, is_protected: bool) -> String {
        format!(
            "hostname = \"a.example.com\", path = \"{path}\", position = \"{position}\", \
             priority = {priority}, required_auth = {is_protected}"
        )
    }

    /// The paths of the frontends that `orders` change, in order.
    fn changed_paths(orders: Vec<Request>) -> Vec<String> {
        on_frontends(orders)
            .into_iter()
            .map(|order| match order {
                RequestType::ReplaceHttpFrontend(replace) => replace.frontend.path.value,
                other => panic!("{other:?} is not a replacement"),
            })
            .collect()
    }

    /// The protection of a path goes from its own frontend to a broader one, which is
    /// replaced first: the path is never open in between (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`
    /// (`crates/bin/src/command/requests.rs`), make every replacement in the order of the
    /// file.
    #[test]
    fn a_reload_protects_before_it_opens() {
        let file = |fronts: [String; 2]| {
            let fronts = fronts.each_ref().map(String::as_str);
            [declared("cluster_1", false, &fronts)]
        };
        let old = file([
            on_path("/admin", "PRE", 10, true),
            on_path("/", "PRE", 5, false),
        ]);
        let new = file([
            on_path("/admin", "PRE", 1, false),
            on_path("/", "PRE", 5, true),
        ]);
        let mut main = Supervised::with_workers(1);
        reloaded_well(&mut main, &old);
        let there = changed_paths(reloaded_well(&mut main, &new));
        assert_eq!(there, ["/", "/admin"]);
        let back = changed_paths(reloaded_well(&mut main, &old));
        assert_eq!(back, ["/admin", "/"]);
    }

    /// A reload that skips a frontend of the file, for its position or because it is not
    /// valid, held or new, makes no replacement that could open a path: the one skipped
    /// may be the one that protects it. The client is told so, the replacements that
    /// protect are made, and the others once the file is right. A second declaration of a
    /// route, which a start ignores too, holds nothing back (sozu-proxy/sozu#2181).
    ///
    /// TO SEE THIS RED: in `FrontendReplacements::take_from`
    /// (`crates/bin/src/command/requests.rs`), hold nothing back, or do not look at one of
    /// `moved`, `is_one_invalid` and the frontends in `added`, or look at every order that
    /// is left rather than at those in `added`. Or in `may_open`, forget the open frontend
    /// that goes up.
    #[test]
    fn a_reload_that_skips_a_frontend_opens_nothing() {
        const NOT_VALID: &str = ", rewrite_host = \"$HOST[9]\"";
        let file = |fronts: &[String]| {
            let fronts: Vec<_> = fronts.iter().map(String::as_str).collect();
            [declared("cluster_1", false, &fronts)]
        };
        let old = [
            on_path("/admin", "PRE", 10, true),
            on_path("/", "PRE", 5, false),
            on_path("/api", "PRE", 5, false),
        ];
        let api = on_path("/api", "PRE", 5, true);
        let opened = on_path("/admin", "PRE", 1, false);
        let raised = on_path("/", "PRE", 20, false);
        let not_valid = |front: String| front + NOT_VALID;
        // What the file says of `/`, of `/admin` and of another frontend, and the change
        // that is held back.
        let cases = [
            (
                [opened.clone(), on_path("/", "POST", 5, true)].to_vec(),
                "/admin",
            ),
            (
                [opened.clone(), not_valid(on_path("/", "PRE", 5, true))].to_vec(),
                "/admin",
            ),
            (
                [
                    opened,
                    old[1].clone(),
                    not_valid(on_path("/admin/x", "PRE", 30, true)),
                ]
                .to_vec(),
                "/admin",
            ),
            (
                [raised.clone(), on_path("/admin", "POST", 30, true)].to_vec(),
                "/",
            ),
        ];
        for (fronts, held_back) in cases {
            let mut main = Supervised::with_workers(1);
            reloaded_well(&mut main, &file(&old));
            main.answers();
            let mut fronts = fronts;
            fronts.push(api.clone());
            let orders = reloaded_well(&mut main, &file(&fronts));
            assert_eq!(changed_paths(orders), ["/api"], "{fronts:?}");
            let answers = main.answers();
            let is_told = |answer: &Response| {
                answer.message.starts_with(
                    "Holding back the change of a frontend of 127.0.0.1:8080 (cluster cluster_1): ",
                )
            };
            assert!(answers.iter().any(is_told), "{answers:?}");
            let last = answers.last().expect("the end of the reload");
            assert_eq!(last.status, ResponseStatus::Ok as i32);
            assert!(
                last.message
                    .contains("; replacements of changed frontends: 1")
                    && last.message.ends_with(
                        "; changed frontends held back until the skipped ones are fixed: 1"
                    ),
                "{last:?}"
            );

            // Without the frontend that is skipped, nothing is held back any more.
            fronts.retain(|front| !front.contains("POST") && !front.contains(NOT_VALID));
            let orders = reloaded_well(&mut main, &file(&fronts));
            assert_eq!(changed_paths(orders), [held_back], "{fronts:?}");
        }

        let twice = [raised.clone(), not_valid(raised), old[0].clone(), api];
        let mut main = Supervised::with_workers(1);
        reloaded_well(&mut main, &file(&old));
        let orders = reloaded_well(&mut main, &file(&twice));
        assert_eq!(changed_paths(orders), ["/api", "/"]);
    }
}
