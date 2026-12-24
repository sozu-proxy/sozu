//! Newest-first unwinding of the changes the main process committed before any
//! worker answered.
//!
//! The main process applies an order to its own [`ConfigState`] first and
//! fans it out afterwards (`worker_request`, `load_state`,
//! `load_static_config`). When no worker acknowledges the order, the change is
//! reverted with the inverse captured at admission (`should_rollback_fanout`).
//! That inverse is only the exact undo of the order while the order is the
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
//! Every order that registers here MUST settle, whether it is reverted or
//! kept, or it holds back the reverts of every older order on its object for
//! the life of the process. A task that is dropped without finishing releases
//! its claims through [`RollbackLedger::settle`] with `revert = false`. The
//! ledger is never part of an upgrade snapshot: a task restored by a main
//! process upgrade holds no claim and reverts on its own, as it did before the
//! ledger existed. A revert that was parked in the ledger when the upgrade
//! began, because a newer order on its object was still in flight, is lost with
//! the old process: its task has already ended, so nothing restores it.

use std::collections::HashMap;

use sozu_command_lib::{proto::command::Request, state::rollback_key};

/// The claim of one order on the ledger. Unique for the life of the process,
/// so two orders with equal inverses (add, remove, add) never share one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RollbackTicket(u64);

/// What the fan-out of an order decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// the fan-out is still in flight
    Pending,
    /// at least one worker acknowledged the order, or nothing was owed
    Keep,
    /// no worker acknowledged the order
    Revert,
}

#[derive(Debug)]
struct Owed {
    ticket: RollbackTicket,
    inverse: Request,
    verdict: Verdict,
}

/// An inverse [`RollbackLedger::settle`] released, to be dispatched to the
/// main process state in the order returned.
#[derive(Debug)]
pub(crate) struct Unwind {
    pub(crate) inverse: Request,
    /// `true` when the inverse belongs to an older order than the one that
    /// settled, which had to wait for it
    pub(crate) deferred: bool,
}

#[derive(Debug, Default)]
pub(crate) struct RollbackLedger {
    next_ticket: u64,
    /// per object, oldest order first
    stacks: HashMap<String, Vec<Owed>>,
    /// the object each live ticket is stacked under
    keys: HashMap<RollbackTicket, String>,
}

impl RollbackLedger {
    /// Register an order the main process state has just accepted, with the
    /// inverse that restores the state as it was before the order.
    ///
    /// Call this in the order the orders are applied to the state: the stack
    /// of an object is its history. `None` when the inverse names no object
    /// the ledger stacks; such an order reverts on its own.
    pub(crate) fn owe(&mut self, inverse: Request) -> Option<RollbackTicket> {
        let key = rollback_key(&inverse)?;
        let ticket = RollbackTicket(self.next_ticket);
        self.next_ticket += 1;
        self.keys.insert(ticket, key.clone());
        self.stacks.entry(key).or_default().push(Owed {
            ticket,
            inverse,
            verdict: Verdict::Pending,
        });
        debug_assert_eq!(
            self.keys.len(),
            self.stacks.values().map(Vec::len).sum::<usize>(),
            "every live ticket sits in exactly one stack"
        );
        Some(ticket)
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
        // is still in flight. `superseded`: a newer order was kept.
        let mut unwind = Vec::new();
        let mut resolved = vec![false; stack.len()];
        let mut blocked = false;
        let mut superseded = false;
        for (index, owed) in stack.iter().enumerate().rev() {
            match owed.verdict {
                Verdict::Pending => blocked = true,
                Verdict::Keep => superseded = true,
                Verdict::Revert if superseded => resolved[index] = true,
                Verdict::Revert if blocked => {}
                Verdict::Revert => {
                    resolved[index] = true;
                    unwind.push(Unwind {
                        inverse: owed.inverse.clone(),
                        deferred: owed.ticket != ticket,
                    });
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

    /// The orders still holding a claim, for the tests.
    #[cfg(test)]
    pub(crate) fn live_tickets(&self) -> usize {
        self.keys.len()
    }
}

#[cfg(test)]
mod tests {
    use sozu_command_lib::proto::command::{
        PathRule, RequestHttpFrontend, RulePosition, SocketAddress, request::RequestType,
    };

    use super::*;
    use crate::command::{requests::PerEntryGatherer, tasks::Gatherer};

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
        unwind.iter().map(|unwound| &unwound.inverse).collect()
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
    /// `RollbackLedger::owe`, so that every order gets the same ticket: the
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
    /// TO SEE THIS RED: key every order the same in `RollbackLedger::owe`
    /// (`let key = rollback_key(&inverse).map(|_| String::new())?;`): the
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
    /// TO SEE THIS RED: replace the `?` of `let key = rollback_key(&inverse)?;`
    /// in `RollbackLedger::owe` with `.unwrap_or_default()`: the inverse of a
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
    /// to the next one during an upgrade; the claim stays behind.
    ///
    /// TO SEE THIS RED: let a second scatter replace the inverse, the claim or
    /// the expected answers of `ScatteredEntry`, or rename one of its fields
    /// (`crates/bin/src/command/requests.rs`).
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
                    },
                },
            })
        );
        assert_eq!(gatherer.take_rollback_tickets(), [first]);
    }
}

#[cfg(test)]
mod order_tests {
    //! An order no worker acknowledged, from the client that sends it to the
    //! state it leaves: the main process, its command channels and its tasks are
    //! the real ones, on a scripted clock.
    use std::{
        fs::File,
        io::Write,
        path::{Path, PathBuf},
        rc::Rc,
        time::Duration,
    };

    use mio::{Token, net::UnixStream};
    use sozu_command_lib::{
        channel::Channel,
        config::Config,
        proto::command::{
            Cluster, Response, ResponseStatus, RunState, WorkerRequest, WorkerResponse,
            request::RequestType,
        },
        ready::Ready,
        state::ConfigState,
    };
    use sozu_lib::metrics::names;

    use super::{tests::frontend, *};
    use crate::command::{
        requests::{load_state, load_static_config, worker_request},
        server::{CommandHub, tests::read_gauge},
        sessions::extract_messages,
        system::{
            System,
            tests::{Scripted, scripted_hub},
        },
    };

    /// How long the workers have to answer one order.
    const TIMEOUT: Duration = Duration::from_secs(10);

    /// What a replay adds to [`TIMEOUT`] for each of its entries.
    const PER_ENTRY: Duration = Duration::from_millis(10);

    /// The shortest time after a deadline.
    const TICK: Duration = Duration::from_nanos(1);

    /// A main process with one client, and workers that run and answer nothing
    /// but what a test makes them answer.
    struct Supervised {
        system: Rc<Scripted>,
        hub: CommandHub,
        client: Token,
        peer: Channel<Request, Response>,
        files: tempfile::TempDir,
    }

    impl Supervised {
        fn with_workers(count: usize) -> Self {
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
        fn order(&mut self, order: RequestType) {
            let (server, client) = self
                .hub
                .get_client_mut(&self.client)
                .expect("the client is connected");
            worker_request(server, client, order);
        }

        /// The client loads a saved state that holds the objects `entries` add.
        fn replay(&mut self, entries: &[RequestType]) {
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

        fn load(&mut self, saved: &Path) {
            let (server, client) = self
                .hub
                .get_client_mut(&self.client)
                .expect("the client is connected");
            load_state(server, Some(client), saved.to_str().expect("a UTF-8 path"));
        }

        /// The client reloads a configuration file whose content is `config`.
        fn reload(&mut self, config: &str) {
            let path = self.files.path().join("sozu.toml");
            std::fs::write(&path, config).expect("the configuration file");
            let (server, client) = self
                .hub
                .get_client_mut(&self.client)
                .expect("the client is connected");
            let path = path.to_str().expect("a UTF-8 path");
            assert!(load_static_config(server, Some(client), Some(path)));
        }

        /// The worker launched in position `worker` gives `status` to every order
        /// it received since the last call.
        fn answer(&mut self, worker: usize, status: ResponseStatus) {
            for session in self.hub.workers.values_mut() {
                session.update_readiness(Ready::WRITABLE);
                session.ready();
            }
            let orders: Vec<WorkerRequest> = {
                let (channel, _) = &mut self.system.launched.borrow_mut()[worker];
                channel.handle_events(Ready::READABLE);
                extract_messages(channel)
            };
            let id = u32::try_from(worker).expect("workers are numbered from zero");
            for order in orders {
                let answer = WorkerResponse {
                    id: order.id,
                    status: status.into(),
                    ..WorkerResponse::default()
                };
                self.hub.handle_worker_response(id, answer);
            }
            self.wait(Duration::ZERO);
        }

        /// The clock moves, and the tasks that are over end.
        fn wait(&mut self, duration: Duration) {
            self.system.advance(duration);
            self.hub.finish_ready_tasks(self.system.now());
        }

        /// The last answer the client got, which ends one of its orders.
        fn last_answer(&mut self) -> Response {
            let (_, client) = self
                .hub
                .get_client_mut(&self.client)
                .expect("the client is connected");
            client.channel.handle_events(Ready::WRITABLE);
            client.channel.run().expect("the answers leave");
            self.peer.handle_events(Ready::READABLE);
            let answer = extract_messages(&mut self.peer)
                .pop()
                .expect("the client was answered");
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

    /// An order that was accepted settles its claim like any other, or it would
    /// hold back every older order on its object.
    ///
    /// TO SEE THIS RED: settle the claims of the reverted orders only, in
    /// `WorkerTask::on_finish` or in `PerEntryGatherer::revert_unacknowledged`
    /// (`crates/bin/src/command/requests.rs`).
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
    /// `PerEntryGatherer::revert_unacknowledged`
    /// (`crates/bin/src/command/requests.rs`), and not only those that are not
    /// `deferred`. The second replay then claims three reverts.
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

    /// `Processing` says that the answer is still to come. A worker that stops
    /// there has not accepted the entry, which is undone at the deadline of the
    /// replay: the time of one order, and a little more for each entry.
    ///
    /// TO SEE THIS RED: count `Processing` as an `ok` of the entry in the
    /// `Gatherer::on_message` of `PerEntryGatherer`
    /// (`crates/bin/src/command/requests.rs`), or give `load_state` the deadline
    /// of an empty replay.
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

    /// The object of an unacknowledged order may be gone when the order is
    /// undone: here with its cluster, whose removal a worker accepted. The state
    /// refuses the inverse, and nothing else changes.
    ///
    /// TO SEE THIS RED: replace the `error!` for an inverse that is refused, in
    /// `WorkerTask::on_finish` or in `PerEntryGatherer::revert_unacknowledged`
    /// (`crates/bin/src/command/requests.rs`), by a panic.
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

    /// A file that turns out to be broken ends its replay on the spot. No answer
    /// settles its entries any more, so all their claims go with it.
    ///
    /// TO SEE THIS RED: give back the claim of one entry only in the
    /// `Gatherer::take_rollback_tickets` of `PerEntryGatherer`
    /// (`crates/bin/src/command/requests.rs`).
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
}
