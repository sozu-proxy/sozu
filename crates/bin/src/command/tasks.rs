//! The task table of the main process.
//!
//! An order that needs the workers becomes a task: a [`GatheringTask`] that
//! gathers their answers and concludes once it has them all, or once its
//! deadline has passed. [`TaskTable`] holds every live task and, for each order
//! sent to a worker, the route its answer takes back to its task.
//!
//! The table reads no clock, no socket and no process: a deadline, and the time
//! it is compared with, are arguments. `CommandHub` and `Server`
//! (`crates/bin/src/command/server.rs`) own those. They run the callbacks of
//! the tasks and queue what the callbacks send. Long-form lifecycle:
//! `crates/bin/src/command/LIFECYCLE.md`.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::{self, Debug},
    time::{Duration, Instant},
};

use mio::Token;
use serde::{Deserialize, Serialize};
use sozu_command_lib::proto::command::{Request, ResponseStatus, WorkerResponse};

use crate::command::{
    rollback::RollbackTicket,
    server::{MessageClient, Server, WorkerId},
    sessions::OptionalClient,
};

pub type TaskId = usize;
pub type RequestId = String;

/// The `(worker_id, task_id, request_index)` triple [`Server::scatter_on`]
/// embeds in every per-worker request id, `"{worker_id}-{task_id}-{request_index}"`.
///
/// The id carries no request name: a name would be a free-form prefix nothing
/// reads back (the request itself is logged next to the id), and it is exactly
/// what would make this parse ambiguous. `None` for any id that was not built
/// by `scatter_on` (`INITIAL-STATUS-<worker>`, a worker-initiated event), which
/// callers treat as "not attributable".
pub fn parse_scatter_request_id(request_id: &str) -> Option<(WorkerId, TaskId, usize)> {
    let mut segments = request_id.split('-');
    let worker_id = segments.next()?.parse().ok()?;
    let task_id = segments.next()?.parse().ok()?;
    let request_index = segments.next()?.parse().ok()?;
    // POSTCONDITION: exactly three segments. A longer id is some other
    // producer's and must not be attributed to a scattered entry.
    if segments.next().is_some() {
        return None;
    }
    Some((worker_id, task_id, request_index))
}

/// The id of an order for one worker, which [`parse_scatter_request_id`] reads
/// back when its answer comes.
pub(super) fn scatter_request_id(
    worker_id: WorkerId,
    task_id: TaskId,
    request_index: usize,
) -> RequestId {
    let request_id = format!("{worker_id}-{task_id}-{request_index}");
    debug_assert_eq!(
        parse_scatter_request_id(&request_id),
        Some((worker_id, task_id, request_index)),
        "the answer to a scattered order must lead back to its worker and its task"
    );
    request_id
}

/// Gather messages and notifies when there are no more left to read.
#[allow(unused)]
pub trait Gatherer {
    /// increment how many responses we expect
    fn inc_expected_responses(&mut self, count: usize);

    /// Called once per [`Server::scatter_on`] fan-out, BEFORE any response
    /// arrives.
    ///
    /// The default implementation only grows the expected-response budget,
    /// which is all a single-request task ever needs. A BULK task — the state
    /// replay and the static-configuration reload, which scatter hundreds of
    /// entries onto the SAME gatherer — overrides it to keep a per-entry
    /// budget keyed by `request_id` (the index `scatter_on` embeds in every
    /// per-worker request id), plus whatever it must derive from the request
    /// itself: sozu#1313 keeps the inverse used to revert an entry no worker
    /// acknowledged, which is only reachable here, while the request is still
    /// in hand.
    fn on_scatter(&mut self, request_id: usize, worker_count: usize, request: &Request) {
        let _ = (request_id, request);
        self.inc_expected_responses(worker_count);
    }

    /// Take over the claim `ticket` that `Server::rollbacks` holds for the
    /// entry `request_id` of this gatherer, which the main process state
    /// already accepted. Returns whether the gatherer owns it now: it must
    /// then settle it when the task ends, or hand it to
    /// [`Self::take_rollback_tickets`] when the task is dropped. The default
    /// refuses, and the caller releases the claim.
    fn adopt_rollback_ticket(&mut self, request_id: usize, ticket: RollbackTicket) -> bool {
        let _ = (request_id, ticket);
        false
    }

    /// The claims this gatherer still owns, given up because its task is
    /// dropped without ending ([`Server::cancel_task`]).
    fn take_rollback_tickets(&mut self) -> Vec<RollbackTicket> {
        Vec::new()
    }

    /// A worker closed before it answered the entry `request_id`. The `Failure` that
    /// stands for its answer follows, and says nothing about the entry.
    fn on_worker_lost(&mut self, request_id: usize) {
        let _ = request_id;
    }

    /// The time of the task is over, and the worker `worker_id` has not answered the entry
    /// `request_id`: it may still apply it.
    fn on_worker_silent(&mut self, request_id: usize, worker_id: WorkerId) {
        let _ = (request_id, worker_id);
    }

    /// Return true if enough responses has been gathered
    fn has_finished(&self) -> bool;

    /// Aggregate a response
    fn on_message(
        &mut self,
        server: &mut Server,
        client: &mut OptionalClient,
        worker_id: WorkerId,
        message: WorkerResponse,
    );
}

/// Must be satisfied by commands that need to wait for worker responses
#[allow(unused)]
pub(crate) trait GatheringTask: Debug {
    /// Return a payload-free identifier suitable for retained-task logs.
    fn kind(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// get access to the client that sent the command (if any)
    fn client_token(&self) -> Option<Token>;

    /// get access to the gatherer for this task (each task can implement its own gathering strategy)
    fn get_gatherer(&mut self) -> &mut dyn Gatherer;

    /// Capture the complete task state without replaying its request.
    fn snapshot(&self, timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError>;

    /// Worker session whose SCM/channel state must outlive this task.
    /// Only the first phase of a worker upgrade owns such a dependency.
    fn retained_worker_token(&self) -> Option<Token> {
        None
    }

    /// Worker sessions whose exit evidence must outlive this task.
    /// The collector keeps them even after their final response route retires.
    fn retained_worker_ids(&self) -> Vec<WorkerId> {
        Vec::new()
    }

    /// The worker whose `upgrade --worker` this task is a stage of, whichever
    /// stage it is: while any live task names a worker here, no second upgrade
    /// of that worker is admitted ([`Server::worker_upgrade_in_flight`]), unless
    /// it can go on from this task ([`Self::give_recovery_to`]).
    fn upgrading_worker_id(&self) -> Option<WorkerId> {
        None
    }

    /// Have `client` wait for this task, if the main process started it on its own to find
    /// the listening sockets of `worker` again. Returns whether it does.
    fn give_recovery_to(&mut self, _client: Token, _worker: WorkerId) -> bool {
        false
    }

    /// This task owns the listener set for a reversible worker handoff.
    fn holds_listener_set(&self) -> bool {
        false
    }

    /// This is called once every worker has answered
    /// It allows to operate both on the server (launch workers...) and the client (send an answer...)
    fn on_finish(
        self: Box<Self>,
        server: &mut Server,
        client: &mut OptionalClient,
        timed_out: bool,
    );
}

/// One shared clock sample used while snapshotting every task in a handoff.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TaskSnapshotTiming {
    pub(crate) now: Instant,
}

/// Clock context used when rebuilding task-local elapsed timers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TaskRestoreTiming {
    pub(crate) now: Instant,
    pub(crate) handoff_elapsed: Duration,
}

/// Serializable elapsed-time value used by task audit timers.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct ElapsedSnapshot {
    nanos: u64,
}

impl ElapsedSnapshot {
    pub(crate) fn capture(
        started_at: Instant,
        timing: TaskSnapshotTiming,
    ) -> Result<Self, TaskSnapshotError> {
        Ok(Self {
            nanos: duration_nanos(
                timing.now.saturating_duration_since(started_at),
                "task elapsed time",
            )?,
        })
    }

    pub(crate) fn restore(self, timing: TaskRestoreTiming) -> Result<Instant, TaskSnapshotError> {
        let elapsed = Duration::from_nanos(self.nanos)
            .checked_add(timing.handoff_elapsed)
            .ok_or(TaskSnapshotError::DurationOverflow(
                "restored task elapsed time",
            ))?;
        timing
            .now
            .checked_sub(elapsed)
            .ok_or(TaskSnapshotError::InstantOutOfRange)
    }
}

pub(super) fn duration_nanos(
    duration: Duration,
    field: &'static str,
) -> Result<u64, TaskSnapshotError> {
    u64::try_from(duration.as_nanos()).map_err(|_| TaskSnapshotError::DurationOverflow(field))
}

#[derive(thiserror::Error, Debug)]
pub enum TaskSnapshotError {
    #[error("{0} exceeds the serializable monotonic duration range")]
    DurationOverflow(&'static str),
    #[error("restored task instant predates the process monotonic clock")]
    InstantOutOfRange,
    #[error("unknown audit tag pair {verb}/{counter}")]
    UnknownAuditTag { verb: String, counter: String },
    #[error("a protected health check change is in flight and cannot be handed over")]
    ProtectedTransactionInFlight,
    #[error("a new worker has not confirmed it is ready and cannot be handed over")]
    WorkerReadinessInFlight,
    #[error(
        "an aborted worker upgrade is waiting for its old worker to listen again and cannot be handed over"
    )]
    OldWorkerRestoreInFlight,
    #[error(
        "a worker listener handoff is in flight or needs SCM reconciliation before main upgrade"
    )]
    ListenerHandoffInFlight,
    #[error("an in-flight worker listener handoff is missing its dispatch-time manifest")]
    MissingListenerHandoffManifest,
    #[error("test-only task {0} cannot be upgraded")]
    #[cfg_attr(not(test), allow(dead_code))]
    UnsupportedTestTask(&'static str),
}

/// Exhaustive wire representation of every production gathering task.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum TaskSnapshot {
    Request(Box<super::requests::RequestTaskSnapshot>),
    UpgradeWorker(super::upgrade::UpgradeWorkerTaskSnapshot),
}

impl TaskSnapshot {
    pub(crate) fn is_stop(&self) -> bool {
        match self {
            Self::Request(snapshot) => snapshot.is_stop(),
            Self::UpgradeWorker(_) => false,
        }
    }

    pub(crate) fn restore(
        self,
        timing: TaskRestoreTiming,
    ) -> Result<Box<dyn GatheringTask>, TaskSnapshotError> {
        match self {
            Self::Request(snapshot) => (*snapshot).restore(timing),
            Self::UpgradeWorker(snapshot) => snapshot.restore(),
        }
    }
}

/// A timeout for the tasks of the main process server
pub enum Timeout {
    None,
    Default,
    #[allow(unused)]
    Custom(Duration),
}

/// Contains a task and its execution timeout
pub(super) struct TaskContainer {
    pub(super) job: Box<dyn GatheringTask>,
    pub(super) timeout: Option<Instant>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TaskContainerSnapshot {
    pub(super) job: TaskSnapshot,
    pub(super) deadline: DeadlineSnapshot,
}

impl TaskContainer {
    pub(super) fn snapshot(
        &self,
        timing: TaskSnapshotTiming,
    ) -> Result<TaskContainerSnapshot, TaskSnapshotError> {
        Ok(TaskContainerSnapshot {
            job: self.job.snapshot(timing)?,
            deadline: DeadlineSnapshot::capture(self.timeout, timing)?,
        })
    }
}

impl TaskContainerSnapshot {
    pub(crate) fn is_stop(&self) -> bool {
        self.job.is_stop()
    }

    pub(super) fn restore(
        self,
        timing: TaskRestoreTiming,
    ) -> Result<TaskContainer, TaskSnapshotError> {
        Ok(TaskContainer {
            job: self.job.restore(timing)?,
            timeout: self.deadline.restore(timing)?,
        })
    }
}

/// Remaining timeout budget at the snapshot boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct DeadlineSnapshot {
    remaining_nanos: Option<u64>,
}

impl DeadlineSnapshot {
    fn capture(
        timeout: Option<Instant>,
        timing: TaskSnapshotTiming,
    ) -> Result<Self, TaskSnapshotError> {
        Ok(Self {
            remaining_nanos: timeout
                .map(|deadline| {
                    duration_nanos(
                        deadline.saturating_duration_since(timing.now),
                        "task deadline",
                    )
                })
                .transpose()?,
        })
    }

    pub(super) fn restore(
        self,
        timing: TaskRestoreTiming,
    ) -> Result<Option<Instant>, TaskSnapshotError> {
        self.remaining_nanos
            .map(|remaining_nanos| {
                let remaining =
                    Duration::from_nanos(remaining_nanos).saturating_sub(timing.handoff_elapsed);
                timing
                    .now
                    .checked_add(remaining)
                    .ok_or(TaskSnapshotError::InstantOutOfRange)
            })
            .transpose()
    }
}

impl Debug for TaskContainer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskContainer")
            .field("task_kind", &self.job.kind())
            .field("timeout_armed", &self.timeout.is_some())
            .finish()
    }
}

/// What a sweep of the event loop does with a task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TaskVerdict {
    /// The fleet is stopping, and the upgrade of this worker stops with it.
    Interrupted(WorkerId),
    /// Every expected answer is in.
    Finished,
    /// The deadline has passed before the last answer.
    TimedOut,
    /// Answers are missing and there is time left.
    Waiting,
}

impl TaskContainer {
    /// Judge this task at `now`. A task that has all its answers is finished
    /// even past its deadline, and one with no deadline waits for its answers.
    pub(super) fn verdict(&mut self, now: Instant, workers_stopping: bool) -> TaskVerdict {
        // Fleet shutdown owns the workers and retained replacements.
        // Its stop can replace the upgrade's source stop on the worker.
        if workers_stopping && let Some(worker_id) = self.job.upgrading_worker_id() {
            return TaskVerdict::Interrupted(worker_id);
        }
        if self.job.get_gatherer().has_finished() {
            return TaskVerdict::Finished;
        }
        match self.timeout {
            Some(deadline) if deadline < now => TaskVerdict::TimedOut,
            _ => TaskVerdict::Waiting,
        }
    }
}

/// Where an answer from a worker leads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Route {
    /// To the task that waits for it.
    Task(TaskId),
    /// To the task of an order that was sent to another worker, which alone
    /// may answer it.
    OtherWorker,
    /// Nowhere: no order with this id waits for an answer.
    Unknown,
}

/// A task taken out of the table while one of its callbacks holds the server.
pub(super) struct TakenTask {
    task_id: TaskId,
    was_queued: bool,
    pub(super) container: TaskContainer,
}

/// Every live task, and the route of every answer the workers still owe.
///
/// [`Self::queue`] creates a task in `queued_tasks`, where the handler that
/// created it scatters its orders, and may still rearm or cancel it. The next
/// sweep of the event loop ends it or moves it to `tasks`. A task leaves the
/// table when it has its answers, when its deadline has passed or when it is
/// cancelled, and its routes leave with it.
#[derive(Debug, Default)]
pub struct TaskTable {
    /// The tasks a sweep has already seen.
    pub(super) tasks: BTreeMap<TaskId, TaskContainer>,
    /// The tasks created since the last sweep.
    pub(super) queued_tasks: BTreeMap<TaskId, TaskContainer>,
    /// The orders the workers have not answered, each with its task.
    pub(super) in_flight: HashMap<RequestId, TaskId>,
    pub(super) next_task_id: TaskId,
}

impl TaskTable {
    fn next_task_id(&mut self) -> TaskId {
        let id = self.next_task_id;
        self.next_task_id += 1;
        debug_assert_eq!(
            self.next_task_id,
            id + 1,
            "task id counter must advance by exactly one"
        );
        id
    }

    /// Add a task, to be swept from the next iteration of the event loop on.
    pub(super) fn queue(
        &mut self,
        job: Box<dyn GatheringTask>,
        deadline: Option<Instant>,
    ) -> TaskId {
        let task_id = self.next_task_id();
        // `next_task_id` is monotonic, so this id must be unused in the queue;
        // reusing one would silently drop the job already parked there.
        debug_assert!(
            !self.queued_tasks.contains_key(&task_id),
            "a new task must have a fresh, unused id"
        );
        let queued_before = self.queued_tasks.len();
        self.queued_tasks.insert(
            task_id,
            TaskContainer {
                job,
                timeout: deadline,
            },
        );
        // INVARIANT: exactly one task was queued, retrievable by the id we
        // return, which the caller looks it up by to scatter its orders.
        debug_assert_eq!(
            self.queued_tasks.len(),
            queued_before + 1,
            "exactly one task must have been queued"
        );
        debug_assert!(
            self.queued_tasks.contains_key(&task_id),
            "the queued task must be retrievable by the returned id"
        );
        task_id
    }

    /// Every live task, active or queued.
    pub(super) fn live(&self) -> impl Iterator<Item = &TaskContainer> {
        self.tasks.values().chain(self.queued_tasks.values())
    }

    /// Whether no task is live.
    pub(super) fn is_empty(&self) -> bool {
        self.tasks.is_empty() && self.queued_tasks.is_empty()
    }

    /// The live task `task_id`, active or queued.
    pub(super) fn get_mut(&mut self, task_id: TaskId) -> Option<&mut TaskContainer> {
        self.tasks
            .get_mut(&task_id)
            .or_else(|| self.queued_tasks.get_mut(&task_id))
    }

    /// Take the task `task_id` out of the table, active or queued, so that one
    /// of its callbacks can be given the server the table is part of.
    ///
    /// sozu#1313: a task scattered during THIS event-loop iteration is still in
    /// `queued_tasks`, and only moves to `tasks` at the top of the next one. A
    /// synthetic failure raised in the same iteration as the scatter (a worker
    /// closing while its requests are in flight) must reach it all the same, so
    /// both maps are searched.
    pub(super) fn take(&mut self, task_id: TaskId) -> Option<TakenTask> {
        let (container, was_queued) = match self.tasks.remove(&task_id) {
            Some(container) => (container, false),
            None => (self.queued_tasks.remove(&task_id)?, true),
        };
        debug_assert!(
            !self.tasks.contains_key(&task_id) && !self.queued_tasks.contains_key(&task_id),
            "a task is either active or queued, never both"
        );
        Some(TakenTask {
            task_id,
            was_queued,
            container,
        })
    }

    /// Put a task back where [`Self::take`] found it.
    pub(super) fn put_back(&mut self, task: TakenTask) {
        let TakenTask {
            task_id,
            was_queued,
            container,
        } = task;
        let map = if was_queued {
            &mut self.queued_tasks
        } else {
            &mut self.tasks
        };
        let previous = map.insert(task_id, container);
        debug_assert!(previous.is_none(), "no other task may have taken its id");
    }

    /// The worker of `request_id` owes an answer to `task_id`.
    pub(super) fn expect_answer(&mut self, request_id: RequestId, task_id: TaskId) {
        debug_assert!(
            parse_scatter_request_id(&request_id).is_some_and(|(_, task, _)| task == task_id),
            "a route must lead to the task its request id names"
        );
        let previous = self.in_flight.insert(request_id, task_id);
        // The id holds the worker, the task and the index of the request: a
        // second one would mean that the answer to the first was lost.
        debug_assert!(previous.is_none(), "an order must be sent only once");
    }

    /// Where the answer of `worker_id` to `request_id` leads.
    pub(super) fn route(&self, worker_id: WorkerId, request_id: &str) -> Route {
        let Some(task_id) = self.in_flight.get(request_id).copied() else {
            return Route::Unknown;
        };
        if parse_scatter_request_id(request_id)
            .is_none_or(|(expected_worker, ..)| expected_worker != worker_id)
        {
            return Route::OtherWorker;
        }
        Route::Task(task_id)
    }

    /// The worker of `request_id` closed before it answered: tell the gatherer.
    pub(super) fn worker_lost(&mut self, request_id: &str) {
        let Some((_, task_id, index)) = parse_scatter_request_id(request_id) else {
            return;
        };
        let task = (self.tasks.get_mut(&task_id)).or_else(|| self.queued_tasks.get_mut(&task_id));
        if let Some(task) = task {
            task.job.get_gatherer().on_worker_lost(index);
        }
    }

    /// The time of the task `task_id`, which is out of the table, is over: tell its
    /// gatherer which workers have not answered.
    pub(super) fn workers_silent(&self, task_id: TaskId, gatherer: &mut dyn Gatherer) {
        let mut silent: Vec<_> = self
            .in_flight
            .iter()
            .filter(|(_, in_flight_task_id)| **in_flight_task_id == task_id)
            .filter_map(|(request_id, _)| parse_scatter_request_id(request_id))
            .map(|(worker_id, _, index)| (index, worker_id))
            .collect();
        silent.sort_unstable();
        for (index, worker_id) in silent {
            gatherer.on_worker_silent(index, worker_id);
        }
    }

    /// The worker of `request_id` has given its last answer to it.
    ///
    /// sozu#1313: this used to wait for the end of the whole task, so a worker
    /// that answered the first entries of a bulk replay and then closed had
    /// every one of its ids fed again as a synthetic `Failure`: phantom
    /// rejections that failed a replay the fleet had applied.
    pub(super) fn retire_route(&mut self, request_id: &str) {
        self.in_flight.remove(request_id);
    }

    /// The task `task_id` has ended: no answer may reach it any more.
    pub(super) fn retire_routes_of(&mut self, task_id: TaskId) {
        self.in_flight
            .retain(|_, in_flight_task_id| *in_flight_task_id != task_id);
        // POST-CONDITION: every in-flight entry pointing at this finished task
        // has been purged. A leftover would make a late/duplicate worker
        // response resolve to a task that is already gone, mis-routing it.
        debug_assert!(
            self.in_flight.values().all(|id| *id != task_id),
            "no route may outlive its task"
        );
    }

    /// The orders `worker_id` has not answered, in the order they were sent.
    pub(super) fn unanswered_by(&self, worker_id: WorkerId) -> Vec<RequestId> {
        let mut unanswered: Vec<_> = self
            .in_flight
            .keys()
            .filter_map(|request_id| {
                parse_scatter_request_id(request_id)
                    .filter(|(id, ..)| *id == worker_id)
                    .map(|(_, task_id, index)| (task_id, index, request_id.to_owned()))
            })
            .collect();
        unanswered.sort_unstable();
        unanswered
            .into_iter()
            .map(|(_, _, request_id)| request_id)
            .collect()
    }

    /// The workers that owe an answer to a live task.
    pub(super) fn workers_with_live_routes(&self) -> HashSet<WorkerId> {
        self.in_flight
            .iter()
            .filter(|(_, task_id)| {
                self.tasks.contains_key(task_id) || self.queued_tasks.contains_key(task_id)
            })
            .filter_map(|(request_id, _)| {
                parse_scatter_request_id(request_id).map(|(worker_id, ..)| worker_id)
            })
            .collect()
    }

    /// Give a queued task another deadline. `false` when no queued task has
    /// this id.
    pub(super) fn rearm(&mut self, task_id: TaskId, deadline: Option<Instant>) -> bool {
        match self.queued_tasks.get_mut(&task_id) {
            Some(task) => {
                task.timeout = deadline;
                true
            }
            None => false,
        }
    }

    /// Have `client` wait, until `deadline`, for the recovery of the listening sockets of
    /// `worker` that nobody waits for. `false` when there is none.
    pub(super) fn give_recovery_to(
        &mut self,
        client: Token,
        worker: WorkerId,
        deadline: Option<Instant>,
    ) -> bool {
        let mut live = self
            .tasks
            .values_mut()
            .chain(self.queued_tasks.values_mut());
        live.any(|task| {
            let is_given = task.job.give_recovery_to(client, worker);
            if is_given {
                task.timeout = deadline;
            }
            is_given
        })
    }

    /// Hand the claim `ticket` to the gatherer of the queued task `task_id`, for
    /// the entry `request_id` it just scattered. Returns whether it owns the
    /// claim now.
    pub(super) fn adopt_rollback_ticket(
        &mut self,
        task_id: TaskId,
        request_id: usize,
        ticket: RollbackTicket,
    ) -> bool {
        self.queued_tasks.get_mut(&task_id).is_some_and(|task| {
            task.job
                .get_gatherer()
                .adopt_rollback_ticket(request_id, ticket)
        })
    }

    /// Drop a queued task without ending it, together with its routes. Also
    /// retire the routes of an active task its caller has already removed.
    /// Returns the rollback claims the task gives up.
    ///
    /// sozu#1827: the routes used to stay in `in_flight`. A late worker answer
    /// or a worker closing then resolved to the cancelled task, found no task,
    /// and returned before any cleanup, so every failed replay leaked its
    /// routes for the life of the main process. Routes of other tasks are kept.
    pub(super) fn cancel(&mut self, task_id: TaskId) -> Vec<RollbackTicket> {
        debug_assert!(
            !self.tasks.contains_key(&task_id),
            "an active task must have been removed before it is cancelled"
        );
        let tickets = self
            .queued_tasks
            .remove(&task_id)
            .map(|mut task| task.job.get_gatherer().take_rollback_tickets())
            .unwrap_or_default();
        self.retire_routes_of(task_id);
        tickets
    }

    /// Take every live task out of the table for one sweep, oldest first. The
    /// tasks that go on waiting come back through [`Self::end_sweep`]. A task
    /// the callbacks of this sweep queue waits for the next one.
    pub(super) fn begin_sweep(&mut self) -> impl Iterator<Item = (TaskId, TaskContainer)> + use<> {
        let active = std::mem::take(&mut self.tasks);
        let queued = std::mem::take(&mut self.queued_tasks);
        active.into_iter().chain(queued)
    }

    /// The tasks of the sweep that still wait for an answer or a deadline.
    pub(super) fn end_sweep(&mut self, waiting: BTreeMap<TaskId, TaskContainer>) {
        debug_assert!(
            self.tasks.is_empty(),
            "a task created during a sweep is queued, not active"
        );
        self.tasks = waiting;
        #[cfg(debug_assertions)]
        self.check_invariants();
    }

    /// Take the orders of the clients, connected or not, out of the table, oldest first.
    /// What the main process asked the workers for of its own accord stays in it.
    pub(super) fn take_orders(&mut self) -> Vec<(TaskId, TaskContainer)> {
        let is_order = |_: &TaskId, task: &mut TaskContainer| task.job.client_token().is_some();
        let active = self.tasks.extract_if(.., is_order);
        let queued = self.queued_tasks.extract_if(.., is_order);
        active.chain(queued).collect()
    }

    /// Whether a task queued since the last sweep waits for no answer: a finish
    /// callback can queue an order that no worker is left to receive. No answer
    /// and maybe no deadline would bring the event loop back to end it.
    pub(super) fn has_finished_task(&mut self) -> bool {
        self.queued_tasks
            .values_mut()
            .any(|task| task.job.get_gatherer().has_finished())
    }

    /// The first deadline of a live task: `None` when no task has one.
    ///
    /// sozu#1826: this used to be the LAST deadline. A silent worker produces
    /// no readiness, so with two tasks pending, the one due first was only
    /// reaped, and its client only answered, once the later one expired.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        // A finish callback can queue a fence check without sending a
        // command. Its deadline must wake the loop by itself.
        let deadline = self.live().filter_map(|task| task.timeout).min();
        debug_assert!(
            self.live()
                .filter_map(|task| task.timeout)
                .all(|timeout| deadline.is_some_and(|deadline| deadline <= timeout)),
            "no task may be due before the deadline the event loop waits for"
        );
        deadline
    }

    /// What holds between two sweeps. Compiled out in release.
    ///
    /// A route whose task is gone is not an error here: a main process older
    /// than sozu#1827 can hand some over. The routes of this process leave with
    /// their task, which [`Self::retire_routes_of`] asserts.
    #[cfg(debug_assertions)]
    fn check_invariants(&self) {
        for task_id in self.tasks.keys() {
            debug_assert!(
                !self.queued_tasks.contains_key(task_id),
                "task {task_id} is both active and queued"
            );
        }
        for task_id in self
            .tasks
            .keys()
            .chain(self.queued_tasks.keys())
            .chain(self.in_flight.values())
        {
            debug_assert!(
                *task_id < self.next_task_id,
                "a new task could receive the id {task_id}, which is still in use"
            );
        }
    }
}

/// Default strategy when gathering responses from workers
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct DefaultGatherer {
    /// number of OK responses received from workers
    pub ok: usize,
    /// number of failures received from workers
    pub errors: usize,
    /// worker responses are accumulated here
    pub responses: Vec<(WorkerId, WorkerResponse)>,
    /// number of expected responses, excluding processing responses
    pub expected_responses: usize,
    /// the workers that have not answered, once the time of the task is over
    #[serde(skip)]
    pub silent: Vec<WorkerId>,
}

impl fmt::Debug for DefaultGatherer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DefaultGatherer")
            .field("ok", &self.ok)
            .field("errors", &self.errors)
            .field("responses_count", &self.responses.len())
            .field("expected_responses", &self.expected_responses)
            .finish()
    }
}

#[allow(unused)]
impl Gatherer for DefaultGatherer {
    fn inc_expected_responses(&mut self, count: usize) {
        let before = self.expected_responses;
        self.expected_responses += count;
        // INVARIANT: the expected-response budget advances by exactly `count`
        // — this is the number tracked against `ok + errors` to decide when a
        // scattered task has heard from every worker. An off-by-one here means
        // the task either finishes early (drops a worker's answer) or hangs
        // until timeout.
        debug_assert_eq!(
            self.expected_responses,
            before + count,
            "inc_expected_responses must grow the budget by exactly count"
        );
    }

    fn on_worker_silent(&mut self, _request_id: usize, worker_id: WorkerId) {
        self.silent.push(worker_id);
    }

    fn has_finished(&self) -> bool {
        self.ok + self.errors >= self.expected_responses
    }

    fn on_message(
        &mut self,
        server: &mut Server,
        client: &mut OptionalClient,
        worker_id: WorkerId,
        message: WorkerResponse,
    ) {
        // Snapshot the accounting before classifying so the post-conditions
        // can assert that each message bumps at most one terminal counter and
        // is always recorded exactly once.
        let ok_before = self.ok;
        let errors_before = self.errors;
        let responses_before = self.responses.len();
        match ResponseStatus::try_from(message.status) {
            Ok(ResponseStatus::Ok) => self.ok += 1,
            Ok(ResponseStatus::Failure) => self.errors += 1,
            Ok(ResponseStatus::Processing) => client.return_processing(format!(
                "Worker {} is processing {}. {}",
                worker_id, message.id, message.message
            )),
            Err(e) => warn!("error decoding response status: {}", e),
        }
        self.responses.push((worker_id, message));
        // INVARIANT: a single worker message counts toward completion at most
        // once. An Ok bumps `ok`, a Failure bumps `errors`, a Processing /
        // undecodable status bumps neither (it is not terminal). Double-
        // counting would let `has_finished` fire before every worker replied.
        debug_assert!(
            self.ok - ok_before <= 1 && self.errors - errors_before <= 1,
            "on_message must advance a terminal counter by at most one"
        );
        debug_assert_eq!(
            (self.ok - ok_before) + (self.errors - errors_before),
            usize::from(matches!(
                ResponseStatus::try_from(self.responses[responses_before].1.status),
                Ok(ResponseStatus::Ok | ResponseStatus::Failure)
            )),
            "exactly one terminal counter advances iff the message was Ok/Failure"
        );
        // INVARIANT: every message is archived exactly once for `on_finish`.
        debug_assert_eq!(
            self.responses.len(),
            responses_before + 1,
            "on_message must record the response exactly once"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::rollback::RollbackLedger;
    use sozu_command_lib::proto::command::{
        CertificateSummary, CertificatesByAddress, ListOfCertificatesByAddress,
        RequestHttpFrontend, ResponseContent, request::RequestType, response_content::ContentType,
    };

    /// A task that ends once `gatherer` has its answers. The table never runs
    /// the callbacks of a task: only `CommandHub` and `Server` do.
    #[derive(Debug, Default)]
    struct WaitingTask {
        gatherer: WaitingGatherer,
        upgrading: Option<WorkerId>,
    }

    #[derive(Debug, Default)]
    struct WaitingGatherer {
        answers: DefaultGatherer,
        claims: Vec<RollbackTicket>,
    }

    impl Gatherer for WaitingGatherer {
        fn inc_expected_responses(&mut self, count: usize) {
            self.answers.inc_expected_responses(count);
        }

        fn take_rollback_tickets(&mut self) -> Vec<RollbackTicket> {
            std::mem::take(&mut self.claims)
        }

        fn has_finished(&self) -> bool {
            self.answers.has_finished()
        }

        fn on_message(
            &mut self,
            server: &mut Server,
            client: &mut OptionalClient,
            worker_id: WorkerId,
            message: WorkerResponse,
        ) {
            self.answers.on_message(server, client, worker_id, message);
        }
    }

    impl GatheringTask for WaitingTask {
        fn client_token(&self) -> Option<Token> {
            None
        }

        fn get_gatherer(&mut self) -> &mut dyn Gatherer {
            &mut self.gatherer
        }

        fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
            Err(TaskSnapshotError::UnsupportedTestTask("WaitingTask"))
        }

        fn upgrading_worker_id(&self) -> Option<WorkerId> {
            self.upgrading
        }

        fn on_finish(
            self: Box<Self>,
            _server: &mut Server,
            _client: &mut OptionalClient,
            _timed_out: bool,
        ) {
        }
    }

    /// A task that waits for one answer.
    fn waiting() -> Box<WaitingTask> {
        let mut task = WaitingTask::default();
        task.gatherer.inc_expected_responses(1);
        Box::new(task)
    }

    fn after(now: Instant, milliseconds: u64) -> Option<Instant> {
        now.checked_add(Duration::from_millis(milliseconds))
    }

    /// Move every queued task to the active ones, as a sweep in which none ends
    /// does.
    fn sweep(table: &mut TaskTable) {
        let waiting = table.begin_sweep().collect();
        table.end_sweep(waiting);
    }

    #[derive(Debug)]
    struct SecretBearingTask {
        gatherer: DefaultGatherer,
        secret: String,
    }

    impl GatheringTask for SecretBearingTask {
        fn client_token(&self) -> Option<Token> {
            None
        }

        fn get_gatherer(&mut self) -> &mut dyn Gatherer {
            &mut self.gatherer
        }

        fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
            Err(TaskSnapshotError::UnsupportedTestTask("SecretBearingTask"))
        }

        fn on_finish(
            self: Box<Self>,
            _server: &mut Server,
            _client: &mut OptionalClient,
            _timed_out: bool,
        ) {
        }
    }

    #[test]
    fn task_sink_debug_does_not_format_concrete_task_payloads() {
        const TASK_SECRET: &str = "RETAINED_TASK_PAYLOAD_SECRET_SENTINEL";

        let secret = format!("{TASK_SECRET}{}", "x".repeat(4096));
        let secret_len = secret.len();
        let job = SecretBearingTask {
            gatherer: DefaultGatherer::default(),
            secret,
        };
        assert_eq!(
            job.secret.len(),
            secret_len,
            "fixture must retain the full task payload before logging"
        );
        let task = TaskContainer {
            job: Box::new(job),
            timeout: None,
        };
        let output = format!("Task finish: {task:?}");

        assert!(
            !output.contains(TASK_SECRET),
            "task completion sink leaked the concrete task payload: {output}"
        );
        assert!(
            output.contains("SecretBearingTask"),
            "task completion sink omitted the bounded task kind: {output}"
        );
        assert!(
            output.len() <= 512,
            "task completion sink output is not bounded: {} bytes",
            output.len()
        );
    }

    #[test]
    fn default_gatherer_debug_bounds_retained_certificate_query_responses() {
        const DOMAIN_SECRET: &str = "RETAINED_QUERY_DOMAIN_SECRET_SENTINEL";
        const FINGERPRINT_SECRET: &str = "RETAINED_QUERY_FINGERPRINT_SECRET_SENTINEL";
        const RESPONSE_ID_SECRET: &str = "RETAINED_QUERY_RESPONSE_ID_SECRET_SENTINEL";
        const MESSAGE_SECRET: &str = "RETAINED_QUERY_MESSAGE_SECRET_SENTINEL";

        let long_value = |marker: &str| format!("{marker}{}", "x".repeat(4096));
        let content: ResponseContent =
            ContentType::CertificatesByAddress(ListOfCertificatesByAddress {
                certificates: vec![CertificatesByAddress {
                    address: Default::default(),
                    certificate_summaries: vec![CertificateSummary {
                        domain: long_value(DOMAIN_SECRET),
                        fingerprint: long_value(FINGERPRINT_SECRET),
                    }],
                }],
            })
            .into();
        let responses = (0..128)
            .map(|worker_id| {
                (
                    worker_id,
                    WorkerResponse {
                        id: long_value(RESPONSE_ID_SECRET),
                        status: ResponseStatus::Ok as i32,
                        message: long_value(MESSAGE_SECRET),
                        content: Some(content.clone()),
                    },
                )
            })
            .collect();
        let gatherer = DefaultGatherer {
            ok: 128,
            errors: 0,
            responses,
            expected_responses: 128,
            silent: Vec::new(),
        };

        let output = format!("{gatherer:?}");

        for secret in [
            DOMAIN_SECRET,
            FINGERPRINT_SECRET,
            RESPONSE_ID_SECRET,
            MESSAGE_SECRET,
        ] {
            assert!(
                !output.contains(secret),
                "DefaultGatherer Debug leaked retained response marker {secret}: {output}"
            );
        }
        assert!(
            output.contains("responses_count: 128"),
            "DefaultGatherer Debug omitted the retained response count: {output}"
        );
        assert!(
            output.len() <= 512,
            "DefaultGatherer Debug output is not cardinality-bounded: {} bytes",
            output.len()
        );
    }

    #[test]
    fn task_elapsed_snapshot_includes_time_spent_in_handoff_without_sleeping() {
        let capture_now = Instant::now();
        let original_started_at = capture_now
            .checked_sub(Duration::from_secs(7))
            .expect("test clock supports seven seconds of history");
        let snapshot =
            ElapsedSnapshot::capture(original_started_at, TaskSnapshotTiming { now: capture_now })
                .expect("elapsed audit timer should snapshot");
        let restore_now = capture_now
            .checked_add(Duration::from_secs(5))
            .expect("test clock supports five seconds in the future");

        let restored_started_at = snapshot
            .restore(TaskRestoreTiming {
                now: restore_now,
                handoff_elapsed: Duration::from_secs(5),
            })
            .expect("elapsed audit timer should restore");

        assert_eq!(restored_started_at, original_started_at);
        assert_eq!(
            restore_now.duration_since(restored_started_at),
            Duration::from_secs(12),
            "audit elapsed time must include the seven pre-freeze seconds and five handoff seconds"
        );
    }

    #[test]
    fn task_deadline_snapshot_spends_handoff_time_and_expires_without_sleeping() {
        let capture_now = Instant::now();
        let restore_now = capture_now
            .checked_add(Duration::from_secs(7))
            .expect("test clock supports seven seconds in the future");
        let timing = TaskSnapshotTiming { now: capture_now };
        let restore_timing = TaskRestoreTiming {
            now: restore_now,
            handoff_elapsed: Duration::from_secs(7),
        };

        let live = DeadlineSnapshot::capture(
            Some(
                capture_now
                    .checked_add(Duration::from_secs(30))
                    .expect("test clock supports a thirty-second deadline"),
            ),
            timing,
        )
        .expect("live deadline should snapshot")
        .restore(restore_timing)
        .expect("live deadline should restore")
        .expect("live deadline should remain armed");
        assert_eq!(live.duration_since(restore_now), Duration::from_secs(23));

        let expired = DeadlineSnapshot::capture(
            Some(
                capture_now
                    .checked_add(Duration::from_secs(5))
                    .expect("test clock supports a five-second deadline"),
            ),
            timing,
        )
        .expect("deadline should snapshot")
        .restore(restore_timing)
        .expect("deadline should restore")
        .expect("expired deadline should remain armed");
        assert_eq!(expired, restore_now);

        assert_eq!(
            DeadlineSnapshot::capture(None, timing)
                .expect("unarmed deadline should snapshot")
                .restore(restore_timing)
                .expect("unarmed deadline should restore"),
            None
        );
    }

    #[test]
    fn an_answer_reaches_its_task_only_from_the_worker_that_owes_it() {
        let mut table = TaskTable::default();
        let task_id = table.queue(waiting(), None);
        let request_id = scatter_request_id(3, task_id, 0);
        assert_eq!(
            table.route(3, &request_id),
            Route::Unknown,
            "an order that was not sent has no answer"
        );

        table.expect_answer(request_id.to_owned(), task_id);
        assert_eq!(table.route(3, &request_id), Route::Task(task_id));
        assert_eq!(
            table.route(4, &request_id),
            Route::OtherWorker,
            "worker 4 must not answer for worker 3"
        );
        assert_eq!(table.route(3, "INITIAL-STATUS-3"), Route::Unknown);

        table.retire_route(&request_id);
        assert_eq!(
            table.route(3, &request_id),
            Route::Unknown,
            "a second last answer has nobody to go to"
        );
    }

    #[test]
    fn a_closed_worker_leaves_only_its_own_orders_oldest_first() {
        let mut table = TaskTable::default();
        for _ in 0..12 {
            table.queue(waiting(), None);
        }
        // Task 10 and index 10 would come first in the order of the ids.
        for (worker_id, task_id, index) in
            [(1, 10, 0), (1, 2, 10), (2, 2, 0), (1, 2, 9), (11, 1, 0)]
        {
            table.expect_answer(scatter_request_id(worker_id, task_id, index), task_id);
        }

        assert_eq!(table.unanswered_by(1), ["1-2-9", "1-2-10", "1-10-0"]);
        assert_eq!(table.unanswered_by(11), ["11-1-0"]);
        assert!(table.unanswered_by(3).is_empty());
    }

    #[test]
    fn only_the_routes_of_live_tasks_keep_a_worker() {
        let mut table = TaskTable::default();
        let active = table.queue(waiting(), None);
        sweep(&mut table);
        let queued = table.queue(waiting(), None);
        let taken = table.queue(waiting(), None);
        for (worker_id, task_id) in [(1, active), (2, queued), (3, taken)] {
            table.expect_answer(scatter_request_id(worker_id, task_id, 0), task_id);
        }
        assert!(table.take(taken).is_some());

        assert_eq!(table.workers_with_live_routes(), HashSet::from([1, 2]));
    }

    #[test]
    fn the_event_loop_wakes_for_the_first_deadline_active_or_queued() {
        let now = Instant::now();
        let mut table = TaskTable::default();
        assert_eq!(table.next_deadline(), None, "nothing is due");
        table.queue(waiting(), None);
        assert_eq!(table.next_deadline(), None, "a task may have no deadline");

        table.queue(waiting(), after(now, 20));
        table.queue(waiting(), after(now, 30));
        sweep(&mut table);
        assert_eq!(table.next_deadline(), after(now, 20));

        let queued = table.queue(waiting(), after(now, 10));
        assert_eq!(table.next_deadline(), after(now, 10));
        assert!(table.rearm(queued, after(now, 40)));
        assert_eq!(table.next_deadline(), after(now, 20));

        sweep(&mut table);
        assert!(
            !table.rearm(queued, after(now, 5)),
            "only the iteration that created a task moves its deadline"
        );
        assert_eq!(table.next_deadline(), after(now, 20));
    }

    #[test]
    fn a_task_is_judged_on_its_answers_then_on_its_deadline() {
        let now = Instant::now();
        let mut task = TaskContainer {
            job: waiting(),
            timeout: after(now, 10),
        };
        let on_time = after(now, 10).expect("the test clock supports 10 ms");
        let late = after(now, 11).expect("the test clock supports 11 ms");
        assert_eq!(task.verdict(on_time, false), TaskVerdict::Waiting);
        assert_eq!(task.verdict(late, false), TaskVerdict::TimedOut);

        task.timeout = None;
        assert_eq!(task.verdict(late, false), TaskVerdict::Waiting);

        let mut answered = TaskContainer {
            job: Box::new(WaitingTask::default()),
            timeout: Some(now),
        };
        assert_eq!(
            answered.verdict(late, false),
            TaskVerdict::Finished,
            "the last answer counts even when it is read after the deadline"
        );
    }

    #[test]
    fn a_stopping_fleet_interrupts_only_the_upgrade_of_a_worker() {
        let now = Instant::now();
        let mut upgrade = TaskContainer {
            job: Box::new(WaitingTask {
                upgrading: Some(7),
                ..WaitingTask::default()
            }),
            timeout: None,
        };
        assert_eq!(upgrade.verdict(now, false), TaskVerdict::Finished);
        assert_eq!(upgrade.verdict(now, true), TaskVerdict::Interrupted(7));

        let mut other = TaskContainer {
            job: waiting(),
            timeout: None,
        };
        assert_eq!(other.verdict(now, true), TaskVerdict::Waiting);
    }

    #[test]
    fn a_cancelled_task_gives_up_its_routes_and_its_claims() {
        let claim = RollbackLedger::default()
            .owe(
                RequestType::RemoveHttpFrontend(RequestHttpFrontend {
                    hostname: "example.com".to_owned(),
                    ..RequestHttpFrontend::default()
                })
                .into(),
            )
            .expect("the ledger holds the revert of an added frontend");

        let mut table = TaskTable::default();
        let kept = table.queue(waiting(), None);
        let mut job = waiting();
        job.gatherer.claims.push(claim);
        let cancelled = table.queue(job, None);
        for task_id in [kept, cancelled] {
            for worker_id in 0..2 {
                table.expect_answer(scatter_request_id(worker_id, task_id, 0), task_id);
            }
        }

        assert_eq!(table.cancel(cancelled), [claim]);

        assert!(table.get_mut(cancelled).is_none());
        assert!(table.get_mut(kept).is_some());
        assert_eq!(table.unanswered_by(0), [scatter_request_id(0, kept, 0)]);
        assert_eq!(table.unanswered_by(1), [scatter_request_id(1, kept, 0)]);
        assert_eq!(
            table.cancel(cancelled),
            [],
            "a claim must be given up only once"
        );
    }

    #[test]
    fn a_task_taken_for_a_callback_goes_back_where_it_was() {
        let mut table = TaskTable::default();
        let active = table.queue(waiting(), None);
        sweep(&mut table);
        let queued = table.queue(waiting(), None);

        for task_id in [active, queued] {
            let task = table.take(task_id).expect("the task is live");
            assert!(table.take(task_id).is_none(), "a task is taken only once");
            // The callback that holds the task may create another one.
            table.queue(waiting(), None);
            table.put_back(task);
        }

        assert!(table.tasks.keys().eq([&active]));
        assert!(table.queued_tasks.contains_key(&queued));
        assert_eq!(table.live().count(), 4);
    }

    #[test]
    fn a_sweep_takes_the_oldest_task_first_and_leaves_new_ones_to_the_next() {
        let mut table = TaskTable::default();
        let first = table.queue(waiting(), None);
        let second = table.queue(waiting(), None);
        sweep(&mut table);
        let third = table.queue(waiting(), None);

        let mut kept = BTreeMap::new();
        let mut order = Vec::new();
        for (task_id, task) in table.begin_sweep() {
            order.push(task_id);
            if task_id == second {
                kept.insert(task_id, task);
            }
        }
        // What the end of a task does: the next stage of an order is a new one.
        let fourth = table.queue(waiting(), None);
        table.end_sweep(kept);

        assert_eq!(order, [first, second, third]);
        assert!(table.tasks.keys().eq([&second]));
        assert!(table.queued_tasks.keys().eq([&fourth]));
        assert!(!table.is_empty());
    }
}
