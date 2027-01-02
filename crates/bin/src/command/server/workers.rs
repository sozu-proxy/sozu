//! The life of a worker, from its launch to the proof that its process is gone.
//!
//! A worker is one [`WorkerSession`], whose `run_state` says which orders it is
//! sent:
//!
//! - `NotAnswering`: its process has started and has not yet answered its first
//!   order, a `Status` ([`WorkerReadinessTask`]);
//! - `Running`: it takes every order;
//! - `Stopping`: a soft stop is draining it, and it still takes orders until it says
//!   that it is done (`WorkerSession::takes_orders`);
//! - `Stopped`: it is sent nothing more. This says nothing of its process.
//!
//! What the process does is known apart from that. A worker is killed at most
//! once (`kill_requested`), and its end is proven by its wait status or by its
//! exit handle (`WorkerSession::exit_is_confirmed`). Until that proof its slot
//! stays taken, so that two processes never serve the same slot, and its session
//! stays registered.
//!
//! The clock and the processes are those of the server's [`System`]. Long-form
//! lifecycle: `crates/bin/src/command/LIFECYCLE.md`.

use std::{
    collections::{BTreeSet, HashSet},
    io::Error as IoError,
    net::Shutdown,
    os::fd::AsRawFd,
    rc::Rc,
    time::{Duration, Instant},
};

use libc::pid_t;
use mio::{Interest, Token, unix::SourceFd};
use nix::{
    errno::Errno,
    sys::{
        signal::Signal,
        socket::{Shutdown as SocketShutdown, shutdown},
        wait::WaitStatus,
    },
};
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        Event, EventKind, ResponseStatus, RunState, Status, WorkerRequest, WorkerResponse,
        request::RequestType,
    },
    ready::Ready,
    scm_socket::{ListenerBatchProgress, ListenerBatchSend, Listeners, ScmSocket, ScmSocketError},
};

use super::{CommandHub, Server, ServerError, ServerState, WorkerId};
use crate::{
    command::{
        protected,
        sessions::{ListenerHandoffRecovery, OptionalClient, WorkerSession},
        system::{LaunchedWorker, System, WorkerLaunch},
        tasks::{
            Gatherer, GatheringTask, TaskId, TaskSnapshot, TaskSnapshotError, TaskSnapshotTiming,
            Timeout, parse_scatter_request_id,
        },
        upgrade::ListenerHandoffReplacement,
    },
    worker::{OwnedListeners, WorkerError},
};

/// Longest the event loop waits between nonblocking exit checks for stopped
/// workers. The poll registry does not monitor process exits.
pub(in crate::command) const REAP_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(in crate::command) const UNCONFIRMED_WORKER_EXIT: &str = "worker exit is unconfirmed; wait for exit confirmation or arrange a controlled service restart";

/// How long automatic worker restart waits after a launch failed before it
/// tries again ([`Server::paced_workers_to_spawn`]). A launch fails on resource
/// exhaustion (`fork`, descriptors, the disk behind the state file), which
/// retrying at once only repeats: each attempt writes and syncs a state file,
/// and the event loop would not block in `poll` meanwhile.
///
/// Also the first of the pauses that follow the workers that were launched and
/// ended before they were ready ([`Server::pace_failed_start`]).
pub(super) const SPAWN_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// The longest of these pauses.
pub(super) const SPAWN_RETRY_MAX_INTERVAL: Duration = Duration::from_secs(30);

impl Server {
    /// Cold-start entry (`CommandHub::boot`): fork a worker, register it as
    /// `NotAnswering` and queue a correlated headerless `Status` for it.
    ///
    /// The worker becomes `Running` only once that `Status` is answered `Ok`
    /// (see `WorkerReadinessTask`). Until then it is a live child that
    /// `workers_to_spawn` counts, so startup never double-spawns, and it is
    /// admitted to untargeted fan-out through `startup_workers` because the
    /// caller scatters the static configuration before the event loop runs
    /// (see `Server::begin_worker_initialization`).
    pub fn launch_new_worker(
        &mut self,
        listeners: Option<Listeners>,
    ) -> Result<&mut WorkerSession, ServerError> {
        let (_, token) = self.launch_worker_awaiting_status(listeners, None, |id| {
            Box::new(WorkerReadinessTask::new(id))
        })?;
        self.workers
            .get_mut(&token)
            .ok_or(ServerError::WorkerNotFound)
    }

    /// - fork the main process into a new worker
    /// - register the worker in mio, `NotAnswering`
    /// - queue `make_task(worker_id)` and send it a correlated `Status`
    ///
    /// The task decides what the answer means; it must promote the session
    /// through [`Self::mark_worker_ready`] on an exact `Ok` only.
    /// A reversible handoff whose forwarding setup fails retains its
    /// registered child under the source worker ID until it is reaped.
    pub(crate) fn launch_worker_awaiting_status(
        &mut self,
        listeners: Option<Listeners>,
        paused_listener_handoff: Option<(WorkerId, &str)>,
        make_task: impl FnOnce(WorkerId) -> Box<dyn GatheringTask>,
    ) -> Result<(WorkerId, Token), ServerError> {
        let worker_id = self.next_worker_id();
        let listeners = listeners.unwrap_or_default();
        let (listeners, forwarding) = match paused_listener_handoff {
            Some((source, transfer_id)) => {
                (None, Some((OwnedListeners(listeners), source, transfer_id)))
            }
            None => (Some(listeners), None),
        };
        let LaunchedWorker {
            pid,
            channel,
            scm_socket,
        } = self
            .system
            .launch_worker(WorkerLaunch {
                id: worker_id,
                config: &self.config,
                executable_path: &self.executable_path,
                state: &self.state,
                listeners,
                paused_transfer: paused_listener_handoff.map(|(_, transfer_id)| transfer_id),
            })
            .map_err(ServerError::ForkMain)?;
        self.rollbacks.worker_started(worker_id);

        let token = self
            .register_worker(worker_id, pid, channel, scm_socket)?
            .token;

        self.start_worker_initialization(token, forwarding, make_task(worker_id))?;
        Ok((worker_id, token))
    }

    pub(super) fn next_worker_id(&mut self) -> WorkerId {
        let id = self.next_worker_id;
        self.next_worker_id += 1;
        debug_assert_eq!(
            self.next_worker_id,
            id + 1,
            "worker id counter must advance by exactly one"
        );
        id
    }

    /// register a worker session in the server, return the mutable worker session
    ///
    /// Takes ownership of the unreaped child PID and the SCM descriptor.
    /// The session takes over both on success. On failure this function
    /// closes the SCM descriptor and kills and reaps the child.
    /// A PID of zero represents a test session without a child.
    pub fn register_worker(
        &mut self,
        worker_id: WorkerId,
        pid: pid_t,
        mut channel: Channel<WorkerRequest, WorkerResponse>,
        scm_socket: ScmSocket,
    ) -> Result<&mut WorkerSession, ServerError> {
        let token = self.next_session_token();
        // `next_session_token` hands out a strictly increasing token, so the
        // slot we are about to fill must be empty — a collision would evict a
        // live worker session and orphan its channel.
        debug_assert!(
            !self.workers.contains_key(&token),
            "register_worker must use a fresh, unoccupied session token"
        );
        let workers_before = self.workers.len();
        if let Err(error) = self.register(token, &mut channel.sock) {
            // SAFETY: the session that would own this descriptor was never
            // made, and `scm_socket` is dropped right after without closing
            // it: this is the sole close. A worker forked by this main got it
            // from `fork_main_into_worker`, which handed it over open.
            if unsafe { libc::close(scm_socket.raw_fd()) } != 0 {
                error!(
                    "could not close the SCM socket of worker {}: {}",
                    worker_id,
                    IoError::last_os_error()
                );
            }
            if pid > 0 {
                self.system.kill_and_reap(pid, "unregistered worker");
            }
            return Err(error);
        }
        let mut worker = WorkerSession::new(channel, worker_id, pid, token, scm_socket);
        if pid > 0 {
            // Registration follows fork with SIGCHLD waitable. This main has
            // not waited on the child, so the PID still names that process.
            match self.system.open_exit_handle(pid) {
                Ok(handle) => worker.exit_handle = handle,
                Err(error) => warn!(
                    "could not open exit handle for worker {}: {}",
                    worker_id, error
                ),
            }
        }
        self.workers.insert(token, worker);
        // INVARIANT: exactly one worker session was added, and it is the one
        // keyed by `token` carrying the id/pid we just registered. This is the
        // bookkeeping anchor every later lookup (`scatter_on`, `close_worker`,
        // `handle_worker_response`) relies on.
        debug_assert_eq!(
            self.workers.len(),
            workers_before + 1,
            "register_worker must add exactly one worker session"
        );
        debug_assert!(
            self.workers
                .get(&token)
                .is_some_and(|w| w.token == token && w.id == worker_id && w.pid == pid),
            "registered worker must map back from its token with matching id/pid"
        );
        #[cfg(debug_assertions)]
        self.check_worker_invariants();
        self.workers
            .get_mut(&token)
            .ok_or(ServerError::WorkerNotFound)
    }

    pub(super) fn start_worker_initialization(
        &mut self,
        token: Token,
        forwarding: Option<(OwnedListeners, WorkerId, &str)>,
        job: Box<dyn GatheringTask>,
    ) -> Result<(), ServerError> {
        self.start_worker_initialization_with_shutdown(token, forwarding, job, |fd| {
            shutdown(fd, SocketShutdown::Write)
        })
    }

    pub(super) fn start_worker_initialization_with_shutdown(
        &mut self,
        token: Token,
        forwarding: Option<(OwnedListeners, WorkerId, &str)>,
        job: Box<dyn GatheringTask>,
        shutdown_write: impl FnOnce(i32) -> Result<(), Errno>,
    ) -> Result<(), ServerError> {
        let worker_id = self.workers[&token].id;
        let Some((listeners, source, transfer_id)) = forwarding else {
            self.begin_worker_initialization(worker_id, job);
            return Ok(());
        };

        let deadline =
            self.now() + Duration::from_secs(u64::from(self.config.worker_timeout.max(1)));
        let scm_token = self.next_session_token();
        let scm_fd = self.workers[&token]
            .scm_fd()
            .expect("a newly registered worker has an open SCM endpoint");
        let register_forward = || {
            let send = ListenerBatchSend::new(&listeners.0)
                .map_err(WorkerError::SendListeners)
                .map_err(ServerError::ForkMain)?;
            self.poll
                .registry()
                .register(&mut SourceFd(&scm_fd), scm_token, Interest::WRITABLE)
                .map_err(ServerError::RegisterChannel)?;
            Ok(send)
        };
        let send = match register_forward() {
            Ok(send) => send,
            Err(error) => {
                self.retain_listener_handoff_replacement(source, worker_id, transfer_id.to_owned());
                // EOF lets a child waiting for the first batch fail startup
                // even if SIGKILL was refused. The fence still requires waitpid.
                if !self.fence_worker(worker_id)
                    && let Err(shutdown_error) = shutdown_write(scm_fd)
                {
                    if shutdown_error != Errno::ENOTCONN {
                        warn!(
                            "worker {}: SCM write shutdown failed, closing the endpoint: {}",
                            worker_id, shutdown_error
                        );
                    }
                    let worker = self
                        .workers
                        .get_mut(&token)
                        .expect("the failed setup still owns its worker session");
                    if let Err(close_error) = worker.close_scm_socket() {
                        warn!(
                            "worker {}: could not close failed SCM endpoint: {}",
                            worker_id, close_error
                        );
                    }
                }
                return Err(error);
            }
        };
        // Queue startup now so later orders cannot overtake it or miss the
        // state snapshot. Arm its separate deadline after the terminal frame.
        let Some(initialization) = self.begin_worker_initialization(worker_id, job) else {
            if let Err(error) = self.poll.registry().deregister(&mut SourceFd(&scm_fd)) {
                warn!(
                    "worker {}: could not deregister SCM forwarding: {}",
                    worker_id, error
                );
            }
            return Ok(());
        };
        self.rearm_task_timeout(initialization, Timeout::None);
        let previous = self.listener_forwards.insert(
            token,
            ListenerForward {
                send,
                _listeners: listeners,
                scm_token,
                initialization,
                deadline,
                writable: true,
            },
        );
        debug_assert!(previous.is_none(), "a replacement has one listener stream");
        #[cfg(debug_assertions)]
        self.check_worker_invariants();
        Ok(())
    }

    /// The post-fork half of [`Self::launch_worker_awaiting_status`] for the
    /// registered `NotAnswering` worker `worker_id`, whose final `Status`
    /// `job` judges.
    ///
    /// With no confirmed protected value the `Status` is queued at once and the
    /// worker is admitted to untargeted fan-out, so every order scattered after
    /// it follows it in the worker's FIFO. Otherwise the confirmed values
    /// precede the `Status` (`protected::begin_worker_bootstrap`) and the
    /// worker takes no ordinary order until it is ready.
    pub(crate) fn begin_worker_initialization(
        &mut self,
        worker_id: WorkerId,
        job: Box<dyn GatheringTask>,
    ) -> Option<TaskId> {
        match self.protected.bootstrap_plan(&self.state) {
            Ok(None) => {
                self.startup_workers.insert(worker_id);
                Some(self.queue_initial_status(worker_id, job))
            }
            Ok(Some(plan)) => protected::begin_worker_bootstrap(self, worker_id, plan, job),
            Err(_) => Some(protected::refuse_worker_bootstrap(self, worker_id, job)),
        }
    }

    /// Queue the correlated headerless `Status` of the registered
    /// `NotAnswering` worker `worker_id`, whose answer `job` judges.
    pub(crate) fn queue_initial_status(
        &mut self,
        worker_id: WorkerId,
        job: Box<dyn GatheringTask>,
    ) -> TaskId {
        let task_id = self.new_task(job, Timeout::Default);
        // The only request an initializing worker is asked: a send failure is
        // accounted by `scatter_on_matching` as a synthetic `Failure` for the
        // task, never ignored.
        self.scatter_on_matching(
            RequestType::Status(Status {}).into(),
            task_id,
            0,
            &|worker| worker.id == worker_id && worker.run_state == RunState::NotAnswering,
        );
        task_id
    }

    /// Promote `worker_id` from `NotAnswering` to `Running`. `true` only when a
    /// session made that transition: a stopped or stopping one never returns.
    /// Its startup and bootstrap membership is dropped only after that
    /// transition: an answer for a session that did not make it clears
    /// nothing.
    pub(crate) fn mark_worker_ready(&mut self, worker_id: WorkerId) -> bool {
        let mut promoted = false;
        for worker in self
            .workers
            .values_mut()
            .filter(|worker| worker.id == worker_id && worker.run_state == RunState::NotAnswering)
        {
            worker.run_state = RunState::Running;
            promoted = true;
        }
        if promoted {
            self.startup_workers.remove(&worker_id);
            self.bootstrapping_workers.remove(&worker_id);
            // A worker can start: nothing holds the missing ones back any more.
            self.failed_starts = 0;
            self.spawn_retry_at = None;
            self.start_refusal = None;
        }
        #[cfg(debug_assertions)]
        self.check_worker_invariants();
        promoted
    }

    /// Whether a registered worker is still unresolved after its bootstrap
    /// began: being given the confirmed protected values, or `Stopped` without
    /// a proof that its process is gone. Until it is `Running` or proven
    /// stopped it takes no ordinary order, so none may be accepted; the run
    /// state alone does not say, since `Stopped` is routing state.
    pub(crate) fn worker_bootstrap_in_flight(&self) -> bool {
        self.workers
            .values()
            .any(|worker| self.bootstrapping_workers.contains(&worker.id))
    }

    /// `handle_process_affinity`: pin every live worker to one of the CPUs
    /// the main process may run on, shared out by `worker_affinity_plan`
    /// (`crates/bin/src/util.rs`), whenever the set of live workers differs from the
    /// one the last pinning was made for. The event loop calls it on every
    /// pass, so a worker started by a restart or an upgrade is pinned before
    /// it serves, and the CPU a stopped worker leaves is handed out again.
    /// Best effort: a worker the kernel refuses to pin keeps running where it
    /// can, with a warning.
    pub(crate) fn rebalance_worker_affinity(&mut self) {
        if !self.config.handle_process_affinity {
            return;
        }
        let mut live: Vec<(WorkerId, pid_t)> = self
            .workers
            .values()
            .filter(|worker| worker.pid > 0 && worker.is_active())
            .map(|worker| (worker.id, worker.pid))
            .collect();
        live.sort_unstable();
        if live == self.affinity_pinned_for {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            let allowed = match crate::util::allowed_cpus() {
                Ok(allowed) => allowed,
                Err(error) => {
                    warn!(
                        "handle_process_affinity: could not read the CPUs the main process may use: {}",
                        error
                    );
                    self.affinity_pinned_for = live;
                    return;
                }
            };
            if live.len() > allowed.len() {
                warn!(
                    "handle_process_affinity: {} workers for {} CPUs, some CPUs run more than one worker",
                    live.len(),
                    allowed.len()
                );
            }
            for (pid, cpu) in crate::util::worker_affinity_plan(&live, &allowed) {
                match crate::util::set_process_affinity(pid, cpu) {
                    Ok(()) => debug!("worker process {} pinned to CPU {}", pid, cpu),
                    Err(error) => warn!(
                        "handle_process_affinity: could not pin worker process {} to CPU {}: {}",
                        pid, cpu, error
                    ),
                }
            }
        }
        self.affinity_pinned_for = live;
    }
}

/// What the answer to the initial `Status` of a new worker proves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InitialStatusVerdict {
    /// Exact terminal `Ok` for the readiness request of the expected worker.
    Ready,
    /// Exact terminal `Failure` for that request.
    Rejected,
    /// Not an answer to that request (`Processing`, other sender, other id):
    /// it proves nothing, and the task deadline stays the only way out.
    Ignored,
}

/// Judge one response routed to a readiness task: only the worker the task was
/// created for, answering the request `scatter_on` numbered `0`, can make it
/// ready or rejected.
pub(crate) fn judge_initial_status(
    expected_worker: WorkerId,
    from_worker: WorkerId,
    response: &WorkerResponse,
) -> InitialStatusVerdict {
    let correlated = from_worker == expected_worker
        && parse_scatter_request_id(&response.id)
            .is_some_and(|(worker, _, request)| worker == expected_worker && request == 0);
    if !correlated {
        return InitialStatusVerdict::Ignored;
    }
    match ResponseStatus::try_from(response.status) {
        Ok(ResponseStatus::Ok) => InitialStatusVerdict::Ready,
        Ok(ResponseStatus::Failure) => InitialStatusVerdict::Rejected,
        _ => InitialStatusVerdict::Ignored,
    }
}

/// Readiness barrier of a worker nobody waits on a client for: cold start and
/// automatic restart. Only an exact `Ok` promotes the session to `Running`;
/// every other end (failure, deadline, closed channel) fences the child
/// through the existing worker lifecycle.
#[derive(Debug)]
pub(crate) struct WorkerReadinessTask {
    worker_id: WorkerId,
    ok: usize,
    errors: usize,
    expected_responses: usize,
}

impl WorkerReadinessTask {
    pub(crate) fn new(worker_id: WorkerId) -> Self {
        Self {
            worker_id,
            ok: 0,
            errors: 0,
            expected_responses: 0,
        }
    }
}

impl Gatherer for WorkerReadinessTask {
    fn inc_expected_responses(&mut self, count: usize) {
        self.expected_responses += count;
    }

    fn has_finished(&self) -> bool {
        self.ok + self.errors >= self.expected_responses
    }

    fn on_message(
        &mut self,
        server: &mut Server,
        _client: &mut OptionalClient,
        worker_id: WorkerId,
        message: WorkerResponse,
    ) {
        match judge_initial_status(self.worker_id, worker_id, &message) {
            InitialStatusVerdict::Ready => {
                // A session closed since the request left is no longer
                // `NotAnswering` and must not come back as `Running`.
                if server.mark_worker_ready(self.worker_id) {
                    self.ok += 1;
                } else {
                    self.errors += 1;
                }
            }
            InitialStatusVerdict::Rejected => {
                server.note_start_refusal(worker_id, message.message);
                self.errors += 1;
            }
            InitialStatusVerdict::Ignored => {
                debug!(
                    "worker {}: ignoring response {} to the initial status of worker {}",
                    worker_id, message.id, self.worker_id
                );
            }
        }
    }
}

impl GatheringTask for WorkerReadinessTask {
    fn client_token(&self) -> Option<Token> {
        None
    }

    /// A worker that never confirmed it was ready is fenced when the task
    /// ends.
    fn retained_worker_ids(&self) -> Vec<WorkerId> {
        vec![self.worker_id]
    }

    fn get_gatherer(&mut self) -> &mut dyn Gatherer {
        self
    }

    fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
        Err(TaskSnapshotError::WorkerReadinessInFlight)
    }

    fn on_finish(
        self: Box<Self>,
        server: &mut Server,
        _client: &mut OptionalClient,
        timed_out: bool,
    ) {
        server.startup_workers.remove(&self.worker_id);
        if self.ok > 0 {
            return;
        }
        if timed_out {
            let silence = "it did not answer in time".to_owned();
            server.note_start_refusal(self.worker_id, silence);
        }
        error!(
            "worker {} never confirmed it was ready ({}): fencing it",
            self.worker_id,
            server.why_not_ready(self.worker_id, timed_out)
        );
        if !server.fence_worker(self.worker_id) {
            error!(
                "worker {} could not be proven stopped after failing its readiness check",
                self.worker_id
            );
        }
        server.pace_failed_start();
    }
}

impl Server {
    /// returns None if the worker is not alive
    pub fn get_active_worker_by_id(&self, id: WorkerId) -> Option<&WorkerSession> {
        self.workers
            .values()
            .find(|worker| worker.id == id && worker.is_active())
    }

    /// Whether `worker_id` is registered and a request can still be queued on it.
    pub(crate) fn is_worker_reachable(&self, worker_id: WorkerId) -> bool {
        self.workers
            .values()
            .any(|worker| worker.id == worker_id && worker.takes_orders())
    }

    /// Stopped sessions whose processes may still be serving.
    pub(in crate::command) fn unresolved_stopped_workers(
        &self,
    ) -> impl Iterator<Item = &WorkerSession> {
        self.workers
            .values()
            .filter(|worker| worker.stop_is_unconfirmed())
    }

    /// Whether an `upgrade --worker` of worker `id` is in flight: the worker
    /// owns one pending shutdown id (`crates/proto/src/server.rs`, `shutting_down`), so a
    /// second upgrade would take its listen sockets again (it has none left to
    /// give), launch a second replacement for the same slot, and overwrite the
    /// id of the first `SoftStop`, which then never gets its answer.
    ///
    /// Two sources: a task created in this event-loop iteration is still in
    /// `TaskTable::queued_tasks`, and one that went through a sweep is in
    /// [`Self::upgrading_workers`].
    pub(crate) fn worker_upgrade_in_flight(&self, id: WorkerId) -> bool {
        self.upgrading_workers.contains(&id)
            || self
                .task_table
                .queued_tasks
                .values()
                .any(|task| task.job.upgrading_worker_id() == Some(id))
    }

    /// Have the upgrade of `worker` that `client` asks for go on from the recovery of its
    /// listening sockets, if the main process is at it on its own (`recover_listeners`,
    /// `crates/bin/src/command/upgrade.rs`).
    pub(crate) fn give_recovery_to(&mut self, client: Token, worker: WorkerId) -> bool {
        let deadline = self.deadline(Timeout::Default);
        self.task_table.give_recovery_to(client, worker, deadline)
    }

    /// Write down which workers hand their listening sockets over in several messages. A
    /// sweep takes the tasks out of the table while it ends some of them: it does this
    /// first, for what they do to the workers, and once more when it is over.
    pub(super) fn note_listener_handoffs(&mut self) {
        self.listener_handoffs = (self.task_table.live())
            .filter(|task| task.job.holds_listener_set())
            .filter_map(|task| task.job.upgrading_worker_id())
            .collect();
    }

    /// Close this end of the sockets by which the workers hand their listening sockets over,
    /// where no upgrade will read them any more. What waits there unread goes with it, and a
    /// worker that is yet to send keeps its own sockets, for its send fails.
    ///
    /// The kernel keeps a listening socket open for as long as a message holds it: it
    /// completes the connections of new clients, and nobody accepts them.
    ///
    /// A main process that stops upgrades no worker again, even if it has to stay
    /// ([`ServerState::WorkersStopping`]). Nobody asks a dead worker for what it sent after
    /// its upgrade was given up, and its session can outlive it.
    pub(super) fn close_abandoned_handoffs(&mut self) {
        let is_stopping = self.run_state != ServerState::Running;
        for (token, worker) in &mut self.workers {
            let is_dead = worker.run_state == RunState::Stopped
                && worker.listener_handoff_recovery.is_some()
                && !self.upgrading_workers.contains(&worker.id);
            // One that still gets its own sockets needs this end until that is over.
            if (is_stopping || is_dead)
                && !self.listener_forwards.contains_key(token)
                && let Err(error) = worker.close_scm_socket()
            {
                warn!(
                    "worker {}: could not close its SCM endpoint: {}",
                    worker.id, error
                );
            }
        }
    }

    /// Whether the worker `id` hands its listening sockets over in several messages. It
    /// gives up as soon as an order changes one of its listeners
    /// (`Server::cancel_listener_handoff`, `crates/proto/src/server.rs`). An unresolved
    /// recovery does not count, although the orders of clients wait for its end too
    /// ([`Self::listener_handoff_holds_listener_set`]): it can last, and the worker has no
    /// more sockets to give.
    pub(in crate::command) fn hands_listeners_over(&self, id: WorkerId) -> bool {
        self.listener_handoffs.contains(&id)
            || self.task_table.queued_tasks.values().any(|task| {
                task.job.holds_listener_set() && task.job.upgrading_worker_id() == Some(id)
            })
    }

    /// Whether an undo waits for the end of a handoff, and has a worker to go to.
    pub(super) fn owes_an_undo(&self) -> bool {
        let mut held = self.held_undos.iter();
        held.any(|undo| undo.workers().any(|id| self.is_worker_reachable(id)))
    }

    pub(crate) fn listener_handoff_holds_listener_set(&self) -> bool {
        !self.listener_handoffs.is_empty()
            || self
                .listener_handoff_replacements
                .values()
                .any(|replacement| replacement.transfer_id.is_some())
            || self
                .task_table
                .queued_tasks
                .values()
                .any(|task| task.job.holds_listener_set())
            || self.workers.values().any(|worker| {
                matches!(
                    worker.listener_handoff_recovery,
                    Some(ListenerHandoffRecovery::Resume(_))
                )
            })
    }

    /// Fleet-wide changes must reach every replacement that may be serving.
    /// Single-frame replacements start with ingress enabled. Batched ones
    /// can serve once their resume order is queued.
    pub(crate) fn listener_handoff_has_fanout_gap(&self) -> bool {
        self.listener_handoff_replacements
            .values()
            .filter(|replacement| replacement.may_be_serving())
            .any(|replacement| {
                !self.workers.values().any(|worker| {
                    worker.id == replacement.worker_id
                        && Self::receives_broadcast(worker, &self.startup_workers)
                        && Self::command_channel_open(worker)
                })
            })
    }

    pub(crate) fn retain_listener_handoff_replacement(
        &mut self,
        source: WorkerId,
        worker_id: WorkerId,
        transfer_id: impl Into<Option<String>>,
    ) {
        let previous = self.listener_handoff_replacements.insert(
            source,
            ListenerHandoffReplacement {
                worker_id,
                transfer_id: transfer_id.into(),
                activation_requested: false,
            },
        );
        debug_assert!(previous.is_none(), "one replacement per source worker");
    }

    pub(super) fn shutdown_replacement(
        &self,
        worker_id: WorkerId,
    ) -> Option<&ListenerHandoffReplacement> {
        if self.run_state != ServerState::WorkersStopping {
            return None;
        }
        self.listener_handoff_replacements
            .values()
            .find(|replacement| replacement.worker_id == worker_id)
    }

    pub(super) fn replacement_needs_exit_on_channel_close(&self, worker_id: WorkerId) -> bool {
        self.listener_handoff_replacements
            .values()
            .any(|replacement| {
                replacement.worker_id == worker_id
                    && (replacement.activation_may_have_run()
                        || (self.run_state == ServerState::WorkersStopping
                            && replacement.may_be_serving()))
            })
    }
}

impl Server {
    /// Stop `worker_id` through the existing worker lifecycle, so no later
    /// order can find it healthy. It is restarted from the main state when
    /// automatic restart is on.
    ///
    /// `true` only when the process of every session of `worker_id` is proven
    /// unable to act ([`WorkerTermination::is_proven`]); a worker that is not
    /// registered, or whose exit has yet to be observed, is not proven
    /// stopped. The sessions of
    /// dead workers are removed by
    /// [`CommandHub::collect_unreferenced_restored_stopped_workers`], never
    /// while a task that may call this keeps its worker
    /// (`GatheringTask::retained_worker_ids`).
    #[must_use]
    pub(crate) fn fence_worker(&mut self, worker_id: WorkerId) -> bool {
        if self
            .shutdown_replacement(worker_id)
            .is_some_and(ListenerHandoffReplacement::may_be_serving)
        {
            return false;
        }
        let tokens: Vec<Token> = self
            .workers
            .iter()
            .filter(|(_, worker)| worker.id == worker_id)
            .map(|(token, _)| *token)
            .collect();
        let mut fenced = !tokens.is_empty();
        for token in tokens {
            fenced &= self.close_worker(&token).is_proven();
        }
        fenced
    }

    /// A closed command channel normally fences its worker. A retained
    /// replacement that may be serving sees EOF and stays tracked until exit.
    ///
    /// Called again each time the poll reports the closed channel: a later call
    /// can be the one that observes the exit. Only the first one is logged at
    /// `info` and ends the main's side of the channel
    /// (`WorkerSession::channel_close_handled`,
    /// `crates/bin/src/command/sessions.rs`).
    pub fn handle_worker_close(&mut self, token: &Token) {
        let Some(worker) = self.workers.get_mut(token) else {
            error!("No worker exists with token {:?}", token);
            return;
        };
        let worker_id = worker.id;
        let first_report = !std::mem::replace(&mut worker.channel_close_handled, true);
        if first_report {
            info!("closing session of worker {}", worker_id);
        } else {
            trace!(
                "command channel of worker {} reported closed again",
                worker_id
            );
        }
        trace!("closing worker session {:?}", worker);

        if self.replacement_needs_exit_on_channel_close(worker_id) {
            self.startup_workers.remove(&worker_id);
            self.announce_dead_worker(token);
        } else if self.close_worker(token).is_proven() {
            return;
        }
        let worker = self
            .workers
            .get_mut(token)
            .expect("the stopped session is retained");
        // Main can see EOF after a peer half-close while the worker can still
        // read. End that direction too so the worker can exit on command EOF.
        // Once: a shutdown wakes the poll that watches this socket, so one per
        // report would keep the loop from sleeping until the worker has exited.
        if first_report && let Err(error) = worker.channel.sock.shutdown(Shutdown::Both) {
            debug!(
                "could not close the command link of worker {}: {}",
                worker.id, error
            );
        }
        worker.run_state = RunState::Stopped;
        worker.channel.interest = Ready::EMPTY;
        worker.channel.readiness = Ready::HUP;
        #[cfg(debug_assertions)]
        self.check_worker_invariants();
    }

    /// At the ordinary hard-stop deadline, sever unanswered command links
    /// even if the main must stay up to verify a retained child's exit.
    pub(crate) fn disconnect_unanswered_workers(
        &mut self,
        responses: &[(WorkerId, WorkerResponse)],
    ) {
        for worker in self
            .workers
            .values_mut()
            .filter(|worker| worker.run_state != RunState::Stopped)
        {
            let is_replacement = self
                .listener_handoff_replacements
                .values()
                .any(|replacement| replacement.worker_id == worker.id);
            let answered = responses.iter().any(|(id, response)| {
                *id == worker.id
                    && matches!(
                        ResponseStatus::try_from(response.status),
                        Ok(ResponseStatus::Ok | ResponseStatus::Failure)
                    )
            });
            if is_replacement || answered {
                continue;
            }
            if let Err(error) = worker.channel.sock.shutdown(Shutdown::Both) {
                warn!(
                    "could not close the command link of worker {}: {}",
                    worker.id, error
                );
            }
            worker.channel.readiness.insert(Ready::HUP);
        }
    }

    /// Tell the clients of `sozu events` that a worker died, or is about to be
    /// killed, without an order to stop. The caller then marks it `Stopped`, so
    /// that the event goes out once.
    fn announce_dead_worker(&mut self, token: &Token) {
        let Some(worker) = self.workers.get(token) else {
            return;
        };
        if self.run_state == ServerState::Running
            && worker.run_state != RunState::Stopped
            && !worker.stop_requested
        {
            self.push_worker_event(EventKind::WorkerKilled, worker.id);
        }
    }

    fn push_worker_event(&mut self, kind: EventKind, worker_id: WorkerId) {
        self.push_audit_event(Event {
            kind: kind as i32,
            worker_id: Some(worker_id),
            ..Event::default()
        });
    }

    /// kill the worker process
    ///
    /// The bootstrap membership of the worker survives a termination that is
    /// not proven ([`WorkerTermination::is_proven`]).
    pub fn close_worker(&mut self, token: &Token) -> WorkerTermination {
        let system = Rc::clone(&self.system);
        self.close_worker_with(token, |pid| system.kill_worker(pid))
    }

    pub(crate) fn close_worker_with(
        &mut self,
        token: &Token,
        mut terminate: impl FnMut(pid_t) -> Result<(), Errno>,
    ) -> WorkerTermination {
        self.announce_dead_worker(token);
        let worker = match self.workers.get_mut(token) {
            Some(w) => w,
            None => {
                error!("No worker exists with token {:?}", token);
                return WorkerTermination::NoSuchWorker;
            }
        };

        // A routing state change cannot undo process proof. The pidfd is the
        // only exit observation available for an inherited process.
        let termination = if worker.exit_is_confirmed() {
            WorkerTermination::AlreadyGone
        } else if self.restored_worker_tokens.contains(token) {
            if Self::observe_worker_pidfd_exit(worker) {
                WorkerTermination::AlreadyGone
            } else {
                if worker.run_state != RunState::Stopped && worker.exit_handle.is_none() {
                    warn!(
                        "worker {} was inherited without a process handle and its termination is unconfirmed; use a controlled restart",
                        worker.id
                    );
                }
                WorkerTermination::StoppedUnproven
            }
        } else if worker.kill_requested {
            WorkerTermination::KillRequested
        } else if worker.run_state == RunState::Stopped {
            WorkerTermination::StoppedUnproven
        } else {
            match terminate(worker.pid) {
                Ok(()) => {
                    info!("Sent SIGKILL to worker {}", worker.id);
                    worker.kill_requested = true;
                    WorkerTermination::KillRequested
                }
                Err(Errno::ESRCH)
                    if Self::observe_owned_worker_exit(&*self.system, worker, false) =>
                {
                    WorkerTermination::AlreadyGone
                }
                Err(errno) => {
                    error!(
                        "worker {} (pid {}) could not be killed: {}",
                        worker.id, worker.pid, errno
                    );
                    WorkerTermination::Unconfirmed(errno)
                }
            }
        };
        worker.run_state = RunState::Stopped;
        let closed_id = worker.id;
        self.startup_workers.remove(&closed_id);
        // `Stopped` is routing state, not a proof of death: only a proven
        // termination resolves the bootstrap barrier.
        if termination.is_proven() {
            self.release_worker_fences(closed_id);
        }
        // POST-CONDITION: a closed worker is terminal — `Stopped` excludes it
        // from `is_active`/`scatter_on` targeting, so no later
        // request can be fanned out to a killed process.
        debug_assert_eq!(
            self.workers.get(token).map(|w| w.run_state),
            Some(RunState::Stopped),
            "close_worker must leave the worker in the Stopped run state"
        );
        debug_assert!(
            !self
                .workers
                .get(token)
                .is_some_and(WorkerSession::is_active),
            "a closed worker must not report as active"
        );
        #[cfg(debug_assertions)]
        self.check_worker_invariants();
        termination
    }

    /// Retained handoff replacements are children of this main. Reap the
    /// exact child before reopening ingress or finishing shutdown. A fence or
    /// a hard stop may retry a kill only while the child is still waitable.
    pub(crate) fn replacement_has_exited(&mut self, worker_id: WorkerId, retry_kill: bool) -> bool {
        let shutdown_owns_worker = self.shutdown_replacement(worker_id).is_some();
        let Some(worker) = self
            .workers
            .values_mut()
            .find(|worker| worker.id == worker_id)
        else {
            return false;
        };
        if self.restored_worker_tokens.contains(&worker.token)
            || (worker.run_state != RunState::Stopped && !shutdown_owns_worker)
        {
            return false;
        }
        if !worker.exit_is_confirmed()
            && !Self::observe_owned_worker_exit(&*self.system, worker, retry_kill)
        {
            return false;
        }
        self.startup_workers.remove(&worker_id);
        self.release_worker_fences(worker_id);
        #[cfg(debug_assertions)]
        self.check_worker_invariants();
        true
    }

    /// Check unconfirmed stops. Reversible replacements keep exclusive
    /// ownership of their child's wait status.
    /// Return whether an exit observation still needs to be retried.
    pub(in crate::command) fn observe_unconfirmed_stopped_workers(&mut self) -> bool {
        let mut waiting = false;
        let mut exited_workers = Vec::new();
        for worker in self.workers.values_mut().filter(|worker| {
            worker.stop_is_unconfirmed()
                && !self
                    .listener_handoff_replacements
                    .values()
                    .any(|replacement| replacement.worker_id == worker.id)
        }) {
            let inherited = self.restored_worker_tokens.contains(&worker.token);
            let exited = if inherited {
                Self::observe_worker_pidfd_exit(worker)
            } else {
                Self::observe_owned_worker_exit(&*self.system, worker, false)
            };
            if exited {
                exited_workers.push(worker.id);
            } else {
                waiting |= worker.exit_handle.is_some() || (!inherited && worker.pid > 0);
            }
        }
        for worker_id in exited_workers {
            self.release_worker_fences(worker_id);
        }
        #[cfg(debug_assertions)]
        self.check_worker_invariants();
        waiting
    }

    /// What holds of the workers after each change, whatever happened to them.
    #[cfg(debug_assertions)]
    fn check_worker_invariants(&self) {
        let mut ids = HashSet::with_capacity(self.workers.len());
        for (token, worker) in &self.workers {
            debug_assert_eq!(
                *token, worker.token,
                "worker {} is filed under the token of another session",
                worker.id
            );
            debug_assert!(
                ids.insert(worker.id),
                "two sessions carry the id of worker {}",
                worker.id
            );
            debug_assert!(
                worker.stop_requested || !worker.stop_finished,
                "worker {} has finished a stop that nobody ordered",
                worker.id
            );
            // An order sent to a worker whose process is dead or dying would
            // wait for an answer that cannot come.
            debug_assert!(
                worker.run_state == RunState::Stopped
                    || !(worker.process_stop_proven || worker.kill_requested),
                "worker {} still takes orders after its end",
                worker.id
            );
        }
        // The cold-start `READY=1` waits until both sets are empty, a main
        // upgrade until the second is: an id that outlives its session would
        // hold them back for ever.
        for worker_id in self
            .startup_workers
            .iter()
            .chain(&self.bootstrapping_workers)
        {
            debug_assert!(
                ids.contains(worker_id),
                "worker {worker_id} is awaited but has no session"
            );
        }
        for token in self.listener_forwards.keys() {
            debug_assert!(
                self.workers
                    .get(token)
                    .is_some_and(|worker| worker.scm_socket.is_some()),
                "listeners are forwarded to a session that cannot receive them"
            );
        }
    }

    fn release_worker_fences(&mut self, worker_id: WorkerId) {
        self.bootstrapping_workers.remove(&worker_id);
        self.protected.reconcile_worker_exit(worker_id);
    }

    /// Observe local children through waitpid so exit proof also consumes the
    /// wait status. Fall back to the original pidfd if wait ownership was lost.
    fn observe_owned_worker_exit(
        system: &dyn System,
        worker: &mut WorkerSession,
        retry_kill: bool,
    ) -> bool {
        (worker.pid > 0 && Self::try_reap_worker(system, worker, retry_kill))
            || (worker.pid == 0 && Self::observe_worker_pidfd_exit(worker))
    }

    pub(super) fn observe_worker_pidfd_exit(worker: &mut WorkerSession) -> bool {
        let Some(handle) = worker.exit_handle.as_ref() else {
            return false;
        };
        let mut event = libc::pollfd {
            fd: handle.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll only borrows this one initialized entry and the
        // session-owned pidfd remains open throughout the zero-timeout call.
        let result = unsafe { libc::poll(&mut event, 1, 0) };
        if result == 1 && event.revents & libc::POLLIN != 0 {
            worker.process_stop_proven = true;
            worker.kill_requested = false;
            worker.exit_handle = None;
            worker.run_state = RunState::Stopped;
            true
        } else {
            false
        }
    }

    /// `worker` must be a child whose wait status this main alone owns.
    pub(super) fn try_reap_worker(
        system: &dyn System,
        worker: &mut WorkerSession,
        retry_kill: bool,
    ) -> bool {
        debug_assert!(worker.pid > 0);
        debug_assert!(!worker.process_stop_proven);
        let killed = match system.reap_worker(worker.pid) {
            Ok(WaitStatus::Exited(..)) => false,
            Ok(WaitStatus::Signaled(_, signal, _)) => signal == Signal::SIGKILL,
            Ok(WaitStatus::StillAlive) if retry_kill && !worker.kill_requested => {
                // The recovery record and the live task retain this session.
                // This single-threaded supervisor owns the wait status, so
                // even if the child exits now, its PID cannot be reused
                // between waitpid and kill.
                match system.kill_worker(worker.pid) {
                    Ok(()) => {
                        worker.kill_requested = true;
                        worker.run_state = RunState::Stopped;
                    }
                    Err(error) => debug!(
                        "could not terminate replacement worker {} (pid {}): {}",
                        worker.id, worker.pid, error
                    ),
                }
                return false;
            }
            Err(Errno::ECHILD) => {
                // There is no exit proof. Retire this PID so another check
                // cannot mistake a later child with the same PID for this one.
                warn!(
                    "lost waitable identity of worker {} (pid {})",
                    worker.id, worker.pid
                );
                worker.pid = 0;
                return false;
            }
            _ => return false,
        };
        // The terminal wait consumed the child status. The PID can now be
        // reassigned, so retire it before another task sees the session.
        worker.pid = 0;
        worker.process_stop_proven = true;
        worker.kill_requested = false;
        worker.exit_was_killed = killed;
        worker.exit_handle = None;
        worker.run_state = RunState::Stopped;
        true
    }
}

/// How `Server::close_worker` left the process of a worker. The session is
/// `Stopped` and receives no ordinary orders whatever the outcome. Only
/// `AlreadyGone` confirms process exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerTermination {
    /// `SIGKILL` was delivered and exit has yet to be observed.
    KillRequested,
    /// Exit was observed by waitpid or pidfd.
    AlreadyGone,
    /// `SIGKILL` could not be delivered: the process may still be running.
    Unconfirmed(Errno),
    /// The session is `Stopped` without a proof that its process is gone
    /// (an earlier kill failed, or it was restored by a main upgrade). Its
    /// saved pid is not signalled again, so nothing is proven.
    StoppedUnproven,
    /// No session is registered under that token.
    NoSuchWorker,
}

impl WorkerTermination {
    /// Whether the worker process is known to be unable to act any more.
    pub fn is_proven(self) -> bool {
        matches!(self, Self::AlreadyGone)
    }
}

impl Server {
    /// returns how many workers should be started to reach config count
    ///
    /// A `NotAnswering` child is alive for this count (`WorkerSession::is_active`):
    /// a worker still awaiting its readiness answer is not replaced a second
    /// time. A `Stopped` session with unconfirmed termination also occupies
    /// its slot, since its process can still act. A protected bootstrap
    /// occupies its slot until its own completion path releases it.
    pub fn workers_to_spawn(&self) -> u16 {
        if self.replaces_workers() {
            let occupied = self
                .workers
                .values()
                .filter(|worker| {
                    worker.is_active()
                        || worker.stop_is_unconfirmed()
                        || (worker.run_state == RunState::Stopped
                            && self.bootstrapping_workers.contains(&worker.id))
                })
                .count();
            let missing = self
                .config
                .worker_count
                .saturating_sub(u16::try_from(occupied).unwrap_or(u16::MAX));
            // A worker that cannot be given the confirmed protected values
            // (a change in flight, a fence, state that does not match them)
            // would diverge from main: none is forked until they can.
            if missing > 0 && self.protected.bootstrap_plan(&self.state).is_err() {
                return 0;
            }
            missing
        } else {
            0
        }
    }

    /// Keep what a worker answered in place of being ready, for the log, for the client
    /// that waits for it, and for `sozu status`.
    pub(crate) fn note_start_refusal(&mut self, worker_id: WorkerId, reason: String) {
        self.start_refusal = Some((worker_id, reason));
    }

    /// Why `worker_id` was not ready in time, for the log and for clients.
    pub(crate) fn why_not_ready(&self, worker_id: WorkerId, timed_out: bool) -> String {
        match &self.start_refusal {
            _ if timed_out => "timeout".to_owned(),
            Some((refused, reason)) if *refused == worker_id => format!("rejected: {reason}"),
            _ => "rejected".to_owned(),
        }
    }

    /// How many of the workers that the configuration asks for are not there. A worker
    /// that starts counts as there: during the upgrade of a worker, both it and its
    /// replacement do, and can hide that another one is missing until the upgrade ends.
    pub(crate) fn missing_workers(&self) -> u32 {
        if self.run_state != ServerState::Running {
            return 0;
        }
        let present = self.workers.values().filter(|worker| worker.is_active());
        usize::from(self.config.worker_count)
            .saturating_sub(present.count())
            .try_into()
            .unwrap_or(u32::MAX)
    }

    /// What `sozu status` says of the workers that are missing: how many, why the last
    /// one did not start, and when the next one is launched. `None` if there are none.
    pub(crate) fn explain_missing_workers(&self) -> Option<String> {
        let missing = self.missing_workers();
        if missing == 0 {
            return None;
        }
        let mut said = format!("{missing} of {} workers missing", self.config.worker_count);
        if self.failed_starts > 0
            && let Some((worker_id, reason)) = &self.start_refusal
        {
            said += &format!(". Worker {worker_id} did not start: {reason}");
        }
        if !self.replaces_workers() {
            said += ". No worker is launched in their place: worker_automatic_restart is off";
        } else if let Some(retry_at) = self.spawn_retry_at
            && let pause = retry_at.saturating_duration_since(self.now())
            && !pause.is_zero()
        {
            said += &format!(". Next try in {} s", pause.as_secs_f32().ceil());
        }
        Some(said)
    }

    /// Whether a worker that is missing is replaced.
    fn replaces_workers(&self) -> bool {
        self.config.worker_automatic_restart && self.run_state == ServerState::Running
    }

    /// [`Self::workers_to_spawn`] as the event loop acts on it at `now`, and
    /// how long `poll` may block when that is not at once.
    ///
    /// While the delay runs that follows a failed launch
    /// ([`SPAWN_RETRY_INTERVAL`]) or a failed start
    /// ([`Self::pace_failed_start`]) the count is `0`, so the loop neither spawns
    /// nor polls with a zero timeout, and the second value is the time left:
    /// the longest `poll` may block, since nothing else wakes the loop when the
    /// delay ends. It is `None` whenever no delay holds a spawn back.
    pub(super) fn paced_workers_to_spawn(&self, now: Instant) -> (u16, Option<Duration>) {
        let count = self.workers_to_spawn();
        match self.spawn_retry_at {
            Some(retry_at) if count > 0 && now < retry_at => (0, Some(retry_at - now)),
            _ => (count, None),
        }
    }

    /// spawn brand new workers
    pub fn automatic_worker_spawn(&mut self, count: u16) {
        self.automatic_worker_spawn_with(count, |server| {
            // A restarted worker is `NotAnswering`, hence occupies a slot
            // until its `Status` is answered. Its
            // initialization admits it to the orders queued after that
            // `Status`, or gives it the confirmed protected values first.
            let (id, _) = server.launch_worker_awaiting_status(None, None, |id| {
                Box::new(WorkerReadinessTask::new(id))
            })?;
            server.push_worker_event(EventKind::WorkerRelaunched, id);
            Ok(())
        });
    }

    /// [`Self::automatic_worker_spawn`] with the launch given, so a test can
    /// fail it without forking.
    ///
    /// The first launch that fails ends the round and starts the delay of
    /// [`SPAWN_RETRY_INTERVAL`]: the cause is shared by the launches still to
    /// come, and [`Self::paced_workers_to_spawn`] holds the next round back
    /// until it has run. A launch that succeeds ends the delay.
    pub(super) fn automatic_worker_spawn_with(
        &mut self,
        count: u16,
        mut launch: impl FnMut(&mut Self) -> Result<(), ServerError>,
    ) {
        if count == 0 {
            return;
        }

        info!("Automatically restarting {} workers", count);
        for _ in 0..count {
            if let Err(err) = launch(self) {
                error!(
                    "could not launch new worker: {}; retrying in {:?}",
                    err, SPAWN_RETRY_INTERVAL
                );
                self.spawn_retry_at = Some(self.now() + SPAWN_RETRY_INTERVAL);
                return;
            }
            self.spawn_retry_at = None;
        }
    }

    /// Hold the next automatic launch back, because a worker ended, or was fenced,
    /// before it was ready.
    ///
    /// What ended it most likely ends the next one too: too little memory for its
    /// buffers, a state that it cannot load. The pause is of
    /// [`SPAWN_RETRY_INTERVAL`], then twice as long each time, up to
    /// [`SPAWN_RETRY_MAX_INTERVAL`]. The first worker that is ready ends it
    /// ([`Self::mark_worker_ready`]).
    ///
    /// A worker that was ready is replaced at once when it ends: a request that
    /// crashes a worker must not keep the next one from serving.
    fn pace_failed_start(&mut self) {
        let now = self.now();
        if self.spawn_retry_at.is_some_and(|retry_at| now < retry_at) {
            // It started along with the worker that this pause is about.
            return;
        }
        let pause = 2u32
            .checked_pow(self.failed_starts)
            .and_then(|factor| SPAWN_RETRY_INTERVAL.checked_mul(factor))
            .map_or(SPAWN_RETRY_MAX_INTERVAL, |pause| {
                pause.min(SPAWN_RETRY_MAX_INTERVAL)
            });
        self.failed_starts = self.failed_starts.saturating_add(1);
        self.spawn_retry_at = Some(now + pause);
        if self.replaces_workers() {
            warn!("no worker is launched for {:?}", pause);
        }
    }
}

/// The cursor borrows raw FD numbers from `_listeners`, whose drop closes
/// the supervisor copies on every outcome.
pub(super) struct ListenerForward {
    send: ListenerBatchSend,
    _listeners: OwnedListeners,
    pub(super) scm_token: Token,
    pub(super) initialization: TaskId,
    pub(super) deadline: Instant,
    pub(super) writable: bool,
}

impl CommandHub {
    /// Run one bounded send per writable transfer, then return to command
    /// dispatch. A successful short write stays runnable; EAGAIN waits for mio.
    pub(super) fn advance_listener_forwards(&mut self) -> bool {
        let now = self.now();
        let running = self.server.run_state == ServerState::Running;
        let mut finished = Vec::new();
        let server = &mut self.server;
        server.listener_forwards.retain(|worker_token, forward| {
            // Session collection retains workers until this registration is gone.
            let worker = &server.workers[worker_token];
            let scm_socket = worker
                .scm_socket
                .as_ref()
                .expect("scheduled listener forwarding has an open SCM endpoint");
            let result = if now >= forward.deadline {
                Err(ScmSocketError::SendTimeout)
            } else if !running
                || worker.run_state != RunState::NotAnswering
                || worker.channel.readiness.is_hup()
                || worker.channel.readiness.is_error()
            {
                Err(ScmSocketError::Send(
                    "replacement stopped during startup".to_owned(),
                ))
            } else if forward.writable {
                forward.send.advance(scm_socket)
            } else {
                return true;
            };
            match result {
                Ok(ListenerBatchProgress::Pending) => return true,
                Ok(ListenerBatchProgress::Blocked) => {
                    forward.writable = false;
                    return true;
                }
                Ok(ListenerBatchProgress::Complete) => {}
                Err(ref error) => {
                    warn!(
                        "worker {}: could not forward listeners: {}",
                        worker.id, error
                    )
                }
            }
            if let Err(error) = server
                .poll
                .registry()
                .deregister(&mut SourceFd(&scm_socket.raw_fd()))
            {
                warn!(
                    "worker {}: could not deregister SCM forwarding: {}",
                    worker.id, error
                );
            }
            finished.push((*worker_token, worker.id, forward.initialization, result));
            false
        });

        let any_finished = !finished.is_empty();
        for (token, worker_id, task_id, result) in finished {
            match result {
                Ok(_) => {
                    let deadline = self.server.deadline(Timeout::Default);
                    if let Some(task) = self.server.task_table.get_mut(task_id) {
                        task.timeout = deadline;
                    }
                }
                Err(error) => {
                    // Let the initialization finalizer fence the replacement
                    // before failing the other orders queued on its FIFO.
                    if let Some(task) = self.server.task_table.take(task_id) {
                        self.handle_finishing_task(
                            task_id,
                            task.container,
                            matches!(error, ScmSocketError::SendTimeout),
                        );
                    }
                    self.on_worker_channel_closed(&token, worker_id);
                }
            }
        }
        any_finished
    }

    /// A worker channel reported `CloseSession`: retire the channel and answer
    /// every request still in flight on it with a synthetic failure. Shutdown
    /// waits for the exit of a retained replacement that may have activated.
    ///
    /// The failures are NOT gated on the worker's run state. A worker that is
    /// already `Stopped` when its channel closes is the usual case after a
    /// fence (`Server::fence_worker`, which can kill an owned child and marks the
    /// session `Stopped` without touching the routes it still owes): the
    /// readiness check of a `NotAnswering` worker that was also sent a
    /// `SoftStop` fences it, and only its close, which arrives afterwards,
    /// can fail that `Timeout::None` stop, or the `Timeout::Default` task
    /// waiting on it would end only at its deadline. A `Stopping` worker (the
    /// old worker of an `upgrade --worker`, whose `SoftStop` task has no
    /// deadline) that closes before answering is the same case.
    ///
    /// Repeating the call is harmless: the session stays registered after
    /// `close_worker` until `Self::collect_unreferenced_restored_stopped_workers`
    /// removes it, and while a task or a route keeps it, it can report
    /// `CloseSession` again on the next poll, but a synthetic `Failure` is a
    /// terminal answer, so
    /// `handle_worker_response` retires its route, and a `Stopped` worker is
    /// never sent another request after its channel closes. The second call
    /// finds no route and counts nothing.
    pub(crate) fn on_worker_channel_closed(&mut self, token: &Token, worker_id: WorkerId) {
        self.handle_worker_close(token);
        self.flush_pending_audit_events();
        self.fail_in_flight_requests_of_worker(worker_id);
    }

    /// sozu#1313: answer every request still in flight on a worker that just
    /// closed with a synthetic `Failure`.
    ///
    /// A closed worker never answers. Without this, `ok + errors` can never
    /// reach `expected_responses`, so `has_finished` never fires and the task
    /// only ends through its deadline — which, on the bulk replay paths that
    /// used to scatter with `Timeout::None`, meant never: the client waited
    /// forever. Routed through [`Self::handle_worker_response`] so the
    /// accounting and the per-entry attribution are the ones of a real rejection.
    /// So is the rollback decision, but for the files of a cold start: there a worker
    /// that is gone refused nothing (`Gatherer::on_worker_lost`, `Origin`).
    ///
    /// An order to stop is the exception, once the worker has answered another one with
    /// `Ok`: it did stop, and only left before it read this one.
    pub(super) fn fail_in_flight_requests_of_worker(&mut self, worker_id: WorkerId) {
        let orphaned = self.server.task_table.unanswered_by(worker_id);
        if orphaned.is_empty() {
            return;
        }
        info!(
            "Worker {} closed with {} requests in flight, answering them in its place",
            worker_id,
            orphaned.len()
        );
        let mut workers = self.server.workers.values();
        let obeyed = workers
            .find(|worker| worker.id == worker_id && worker.stop_finished)
            .map(|worker| worker.stop_orders.clone())
            .unwrap_or_default();
        for id in orphaned {
            let response = if obeyed.contains(&id) {
                WorkerResponse::ok(id)
            } else {
                self.server.task_table.worker_lost(&id);
                WorkerResponse::error(id, format!("worker {worker_id} closed before answering"))
            };
            self.handle_worker_response(worker_id, response);
        }
    }

    /// Remove unreferenced `Stopped` worker sessions with process proof,
    /// and close their descriptors.
    ///
    /// A session is collected once no task retains its token or its worker
    /// (`GatheringTask::retained_worker_token`, `retained_worker_ids`: a task
    /// that may still stop the worker by id proves it from the session, see
    /// [`Server::fence_worker`]), no live route names its worker, and
    /// `WorkerSession::exit_is_confirmed` proves process exit.
    /// A restored session's historical PID is only for reporting.
    ///
    /// Without this a worker death (a crash, an `upgrade --worker`, a fence)
    /// kept two descriptors, two command buffers, its parked queue and a
    /// zombie child for the life of the main process, and a crash loop under
    /// `worker_automatic_restart` added one more of each per restart.
    pub(crate) fn collect_unreferenced_restored_stopped_workers(&mut self) {
        self.collect_stopped_worker_sessions();
    }

    fn collect_stopped_worker_sessions(&mut self) {
        let any_stopped = self
            .server
            .workers
            .values()
            .any(|worker| worker.run_state == RunState::Stopped);
        if !any_stopped && self.restored_worker_tokens.is_empty() {
            return;
        }

        let task_table = &self.server.task_table;
        let retained_worker_tokens = task_table
            .live()
            .filter_map(|task| task.job.retained_worker_token())
            .collect::<HashSet<_>>();
        let workers_with_live_routes = task_table.workers_with_live_routes();
        let retained_worker_ids = task_table
            .live()
            .flat_map(|task| task.job.retained_worker_ids())
            .chain(
                self.server
                    .listener_handoff_replacements
                    .values()
                    .map(|replacement| replacement.worker_id),
            )
            .chain(
                self.server
                    .pending_stop
                    .iter()
                    .flat_map(|stop| stop.failed_workers.iter().copied()),
            )
            .collect::<HashSet<_>>();
        let collect = self
            .restored_worker_tokens
            .iter()
            .copied()
            .chain(
                self.server
                    .workers
                    .iter()
                    .filter(|(_, worker)| worker.run_state == RunState::Stopped)
                    .map(|(token, _)| *token),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|token| {
                self.server.workers.get(token).is_none_or(|worker| {
                    worker.exit_is_confirmed()
                        && !self.server.listener_forwards.contains_key(token)
                        && !retained_worker_tokens.contains(token)
                        && !workers_with_live_routes.contains(&worker.id)
                        && !retained_worker_ids.contains(&worker.id)
                })
            })
            .collect::<Vec<_>>();

        for token in collect {
            self.restored_worker_tokens.remove(&token);
            self.restored_session_ticks.remove(&token);
            let Some(mut worker) = self.server.workers.remove(&token) else {
                continue;
            };
            if let Err(error) = self.server.poll.registry().deregister(&mut worker.channel) {
                warn!(
                    "could not deregister stopped worker {}: {}",
                    worker.id, error
                );
            }
            let worker_id = worker.id;
            if let Err(error) = worker.close_descriptors() {
                warn!(
                    "could not close stopped worker {} SCM descriptor: {}",
                    worker_id, error
                );
            }
        }
        #[cfg(debug_assertions)]
        self.server.check_worker_invariants();
    }
}

#[cfg(test)]
mod tests {
    use std::net::Shutdown;

    use mio::net::UnixStream;
    use nix::unistd::Pid;
    use sozu_command_lib::{
        config::Config,
        proto::command::{
            Cluster, Request, Response, Status, request::RequestType, response_content::ContentType,
        },
    };

    use super::*;
    use crate::command::{
        server::REAP_POLL_INTERVAL,
        sessions::extract_messages,
        system::tests::{Scripted, WORKER_PID, scripted_hub},
        tasks::DefaultGatherer,
    };

    /// Counts the first answer of a worker and does nothing about it, so what
    /// becomes of the worker is the work of this module alone.
    #[derive(Debug, Default)]
    struct FirstAnswer {
        gatherer: DefaultGatherer,
    }

    impl GatheringTask for FirstAnswer {
        fn client_token(&self) -> Option<Token> {
            None
        }

        fn get_gatherer(&mut self) -> &mut dyn Gatherer {
            &mut self.gatherer
        }

        fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
            Err(TaskSnapshotError::UnsupportedTestTask("FirstAnswer"))
        }

        fn on_finish(
            self: Box<Self>,
            _server: &mut Server,
            _client: &mut OptionalClient,
            _timed_out: bool,
        ) {
        }
    }

    fn one_worker() -> Config {
        Config {
            worker_count: 1,
            worker_timeout: 10,
            worker_automatic_restart: true,
            command_buffer_size: 4096,
            max_command_buffer_size: 65536,
            ..Config::default()
        }
    }

    fn exited() -> WaitStatus {
        WaitStatus::Exited(Pid::from_raw(WORKER_PID), 0)
    }

    /// A worker that dies before its first answer is forgotten entirely: its
    /// order ends, nothing waits for it any more and its slot is free.
    ///
    /// TO SEE THIS RED: leave the worker in `startup_workers` in
    /// `Server::close_worker_with`. A main process that is starting would then
    /// never announce that it is ready (`CommandHub::announce_cold_ready`).
    #[test]
    fn a_worker_that_dies_before_its_first_answer_leaves_nothing_behind() {
        let (system, mut hub) = scripted_hub(one_worker());
        let (id, token) = hub
            .launch_worker_awaiting_status(None, None, |_| Box::new(FirstAnswer::default()))
            .expect("the system launches a worker");
        hub.finish_ready_tasks(system.now());
        assert!(hub.startup_workers.contains(&id));
        assert!(!hub.task_table.is_empty(), "its first answer is awaited");

        hub.on_worker_channel_closed(&token, id);
        assert_eq!(*system.killed.borrow(), [WORKER_PID]);
        hub.collect_unreferenced_restored_stopped_workers();
        assert_eq!(hub.workers.len(), 1, "its process may still run");
        assert_eq!(hub.workers_to_spawn(), 0, "and holds its slot");

        system.status.set(exited());
        assert!(!hub.observe_unconfirmed_stopped_workers());
        hub.finish_ready_tasks(system.now());
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(hub.workers.is_empty() && hub.task_table.is_empty());
        assert!(hub.startup_workers.is_empty());
        assert_eq!(hub.workers_to_spawn(), 1);
    }

    /// End the channel of a worker, as its exit does. A child forked by another test can
    /// hold a copy of the descriptor until it calls exec, so dropping the channel may not
    /// end the connection yet.
    fn hang_up(worker: &Channel<WorkerResponse, WorkerRequest>) {
        let is_open = worker.sock.shutdown(Shutdown::Both);
        is_open.expect("the channel is open");
    }

    /// A process can take a while to end after its command channel has closed. The
    /// main process looks at it ten times a second, and sleeps in between.
    ///
    /// TO SEE THIS RED: shut the channel down at each report in
    /// `Server::handle_worker_close`. Each shutdown is one more event, and ends the
    /// next wait of the loop at once.
    #[test]
    fn the_loop_sleeps_while_a_worker_that_closed_its_channel_exits() {
        const TURNS: u32 = 20;

        let (system, mut hub) = scripted_hub(one_worker());
        hub.launch_new_worker(None)
            .expect("the system launches a worker");
        let (worker, _) = system.launched.borrow_mut().pop().expect("the worker");
        hang_up(&worker);
        let closed_at = system.now();
        for _ in 0..TURNS {
            assert!(hub.turn().is_continue());
        }
        assert_eq!(*system.killed.borrow(), [WORKER_PID]);
        // The first turns read the end of the channel, then the event of the
        // shutdown that answers it.
        let slept = system.now() - closed_at;
        assert!(slept >= (TURNS - 3) * REAP_POLL_INTERVAL, "{slept:?}");

        system.status.set(exited());
        assert!(hub.turn().is_continue());
        assert!(hub.turn().is_continue());
        assert_eq!(system.launched.borrow().len(), 1, "it is replaced");
    }

    /// Run the loop until the main process has launched `count` workers and sent them
    /// their first order, and take them.
    fn launched(
        (system, hub): &mut (Rc<Scripted>, CommandHub),
        count: usize,
    ) -> Vec<Channel<WorkerResponse, WorkerRequest>> {
        while system.launched.borrow().len() < count {
            assert!(hub.turn().is_continue());
        }
        assert!(hub.turn().is_continue());
        let workers = system.launched.take().into_iter();
        workers.map(|(channel, _)| channel).collect()
    }

    /// Have a worker say that it is ready.
    fn say_ready(worker: &mut Channel<WorkerResponse, WorkerRequest>) {
        worker.handle_events(Ready::READABLE | Ready::WRITABLE);
        let first_order = extract_messages(worker).remove(0);
        worker
            .write_message(&WorkerResponse::ok(first_order.id))
            .expect("the answer fits");
        worker.run().expect("the answer leaves");
    }

    /// What ended a worker before it was ready most likely ends the next one too. The
    /// main process waits longer and longer before it launches one, where it launched
    /// hundreds of them in ten seconds. The workers that it launches together make it
    /// wait once.
    ///
    /// TO SEE THIS RED: in `WorkerReadinessTask::on_finish`, delete the call of
    /// `Server::pace_failed_start`. For the workers launched together, have that
    /// function ignore the pause that runs.
    #[test]
    fn workers_that_cannot_start_are_replaced_later_and_later() {
        let mut main_process = scripted_hub(Config {
            worker_count: 2,
            ..one_worker()
        });
        let system = Rc::clone(&main_process.0);
        system.status.set(exited());
        let mut pauses = Vec::new();
        for _ in 0..8 {
            let since = system.now();
            launched(&mut main_process, 2).iter().for_each(hang_up);
            pauses.push((system.now() - since).as_secs());
        }
        assert_eq!(pauses, [0, 1, 2, 4, 8, 16, 30, 30]);
    }

    /// Have a worker say why it does not start, then exit.
    fn refuse_to_start(worker: &mut Channel<WorkerResponse, WorkerRequest>, reason: &str) {
        worker.handle_events(Ready::READABLE | Ready::WRITABLE);
        let first_order = extract_messages(worker).remove(0);
        worker
            .write_message(&WorkerResponse::error(first_order.id, reason))
            .expect("the answer fits");
        worker.run().expect("the answer leaves");
        hang_up(worker);
    }

    /// Ask for `sozu status`, as a client does.
    fn ask_for_status(hub: &mut CommandHub) -> (String, Option<u32>) {
        let (peer, accepted) = UnixStream::pair().expect("a client");
        hub.register_client(accepted);
        let mut client: Channel<Request, Response> = Channel::new(peer, 4096, 65536);
        client.handle_events(Ready::READABLE | Ready::WRITABLE);
        client
            .write_message(&RequestType::Status(Status {}).into())
            .expect("the request fits");
        client.run().expect("the request leaves");
        for _ in 0..10 {
            assert!(hub.turn().is_continue());
            client.handle_events(Ready::READABLE);
            for answer in extract_messages(&mut client) {
                if let Some(ContentType::Workers(workers)) =
                    answer.content.and_then(|content| content.content_type)
                {
                    return (answer.message, workers.missing);
                }
            }
        }
        panic!("no answer to the client");
    }

    /// `sozu status` says that a worker is missing, why the last one did not start, and
    /// when the main process launches the next one. It said nothing: the list was one line
    /// short.
    ///
    /// TO SEE THIS RED: in `WorkerReadinessTask`, delete the call of
    /// `Server::note_start_refusal` in `on_message`, or the one in `on_finish`: the reason
    /// is gone, or that of the worker before. In `StatusTask::on_finish`
    /// (`crates/bin/src/command/requests.rs`), leave `explain_missing_workers` or
    /// `missing_workers` out. In `Server::mark_worker_ready`, delete the reset of
    /// `start_refusal`.
    #[test]
    fn the_status_says_why_a_worker_is_missing() {
        let mut main_process = scripted_hub(one_worker());
        main_process.0.status.set(exited());
        assert_eq!(main_process.1.missing_workers(), 1, "none is launched yet");
        let mut worker = launched(&mut main_process, 1).remove(0);
        assert_eq!(main_process.1.missing_workers(), 0, "it starts");

        let (_, hub) = &mut main_process;
        refuse_to_start(&mut worker, "no way to bind tcp 0.0.0.0:7777");
        while hub.failed_starts == 0 {
            assert!(hub.turn().is_continue());
        }
        let id = hub.next_worker_id - 1;
        assert_eq!(
            hub.why_not_ready(id, false),
            "rejected: no way to bind tcp 0.0.0.0:7777"
        );
        hub.spawn_retry_at = Some(hub.now() + Duration::from_millis(1500));
        let (said, missing) = ask_for_status(hub);
        assert_eq!(missing, Some(1));
        assert_eq!(
            said,
            format!(
                "Collected the status of workers. 1 of 1 workers missing. Worker {id} did not \
                 start: no way to bind tcp 0.0.0.0:7777. Next try in 2 s"
            )
        );

        let _silent = launched(&mut main_process, 1);
        let (system, hub) = &mut main_process;
        while hub.failed_starts == 1 {
            assert!(hub.turn().is_continue());
            // An order ends once the clock is past its deadline.
            system.advance(Duration::from_nanos(1));
        }
        hub.spawn_retry_at = Some(hub.now());
        let said = hub.explain_missing_workers().expect("a worker is missing");
        let expected = format!("Worker {} did not start: it did not answer in time", id + 1);
        assert!(said.ends_with(&expected), "{said}");

        say_ready(&mut launched(&mut main_process, 1)[0]);
        let (_, hub) = &mut main_process;
        assert!(hub.turn().is_continue());
        assert_eq!(hub.explain_missing_workers(), None);
        assert_eq!(hub.start_refusal, None);
    }

    /// Once a worker is ready, the main process knows that they can start: it launches
    /// at once the one that it held back, and the next failure starts with the shortest
    /// pause again. It replaces at once a worker that ends after it was ready.
    ///
    /// TO SEE THIS RED: in `Server::mark_worker_ready`, delete the reset of
    /// `spawn_retry_at`, or that of `failed_starts`.
    #[test]
    fn a_worker_that_is_ready_ends_the_pause_between_two_launches() {
        let mut main_process = scripted_hub(Config {
            worker_count: 2,
            ..one_worker()
        });
        let system = Rc::clone(&main_process.0);
        system.status.set(exited());
        let since = system.now();
        let waited = || (system.now() - since).as_secs();

        let mut workers = launched(&mut main_process, 2);
        hang_up(&workers.pop().expect("the second worker"));
        assert!(main_process.1.turn().is_continue());
        say_ready(&mut workers[0]);
        let held_back = launched(&mut main_process, 1);
        assert_eq!(waited(), 0, "a worker is ready");

        held_back.iter().for_each(hang_up);
        workers.extend(launched(&mut main_process, 1));
        assert_eq!(waited(), 1, "one more could not start");

        say_ready(&mut workers[1]);
        assert!(main_process.1.turn().is_continue());
        workers.iter().for_each(hang_up);
        launched(&mut main_process, 2);
        assert_eq!(waited(), 1, "both had been ready");
    }

    /// A worker that starts and fails is fenced on its first answer, which can come
    /// with the end of its channel. The orders that it has not answered fail then,
    /// and their clients do not wait for a deadline.
    ///
    /// TO SEE THIS RED: in `CommandHub::turn`
    /// (`crates/bin/src/command/server.rs`), leave `owes_its_close` out of the
    /// sessions to tick. The poll has reported the end of the channel once, before
    /// the fence, and does not report it again: the order ends ten seconds later.
    #[test]
    fn the_orders_of_a_worker_fenced_before_its_close_is_read_fail_at_once() {
        let (system, mut hub) = scripted_hub(one_worker());
        let (_peer, accepted) = UnixStream::pair().expect("a client");
        hub.register_client(accepted);
        let client = hub.only_client_token();
        hub.launch_new_worker(None)
            .expect("the system launches a worker");
        let (server, client) = hub.get_client_mut(&client).expect("the client");
        let cluster = RequestType::AddCluster(Cluster::default());
        server.handle_client_request(client, cluster.into());
        assert!(hub.turn().is_continue());

        let (mut worker, _) = system.launched.borrow_mut().pop().expect("the worker");
        worker.handle_events(Ready::READABLE | Ready::WRITABLE);
        let orders = extract_messages(&mut worker);
        assert_eq!(orders.len(), 2, "its first order, and that of the client");
        let refusal = WorkerResponse::error(orders[0].id.to_owned(), "cannot start");
        worker.write_message(&refusal).expect("the answer fits");
        worker.run().expect("the answer leaves");
        hang_up(&worker);

        let failed_at = system.now();
        while !hub.task_table.is_empty() {
            assert!(hub.turn().is_continue());
            // An order ends once the clock is past its deadline.
            system.advance(Duration::from_nanos(1));
        }
        let waited = system.now() - failed_at;
        assert!(waited < Duration::from_secs(1), "{waited:?}");
    }

    /// A worker can exit while the loop sleeps. The next order is judged on what is
    /// true when it is read: it is refused only as long as the process may run.
    ///
    /// TO SEE THIS RED: in `Server::handle_client_request`
    /// (`crates/bin/src/command/requests.rs`), delete the call of
    /// `Server::observe_unconfirmed_stopped_workers`.
    #[test]
    fn an_order_is_not_refused_for_a_worker_that_has_just_exited() {
        let (system, mut hub) = scripted_hub(one_worker());
        let (_peer, accepted) = UnixStream::pair().expect("a client");
        hub.register_client(accepted);
        let client = hub.only_client_token();
        let worker = hub
            .launch_new_worker(None)
            .expect("the system launches a worker");
        let (id, token) = (worker.id, worker.token);
        hub.on_worker_channel_closed(&token, id);

        let mut order = |cluster_id: &str| {
            let cluster = Cluster {
                cluster_id: cluster_id.to_owned(),
                ..Cluster::default()
            };
            let (server, client) = hub.get_client_mut(&client).expect("the client");
            server.handle_client_request(client, RequestType::AddCluster(cluster).into());
            hub.state.clusters.len()
        };
        assert_eq!(order("refused"), 0, "the worker may still run");
        system.status.set(exited());
        assert_eq!(order("accepted"), 1);
    }

    /// The session of a dead worker stays until the transfer of its listeners
    /// has ended, because the next step of the transfer reads it.
    ///
    /// TO SEE THIS RED: forget `listener_forwards` in
    /// `CommandHub::collect_stopped_worker_sessions`. The session goes first,
    /// and `CommandHub::advance_listener_forwards` panics on its absence.
    #[test]
    fn a_session_outlives_the_transfer_of_its_listeners() {
        let (system, mut hub) = scripted_hub(one_worker());
        let (id, token) = hub
            .launch_worker_awaiting_status(
                Some(Listeners::default()),
                Some((7, "a transfer")),
                |_| Box::new(FirstAnswer::default()),
            )
            .expect("the system launches a worker");
        assert!(hub.listener_forwards.contains_key(&token));

        hub.on_worker_channel_closed(&token, id);
        system.status.set(exited());
        assert!(!hub.observe_unconfirmed_stopped_workers());
        hub.finish_ready_tasks(system.now());
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(hub.workers[&token].exit_is_confirmed());

        assert!(hub.advance_listener_forwards(), "the transfer ends");
        assert!(hub.listener_forwards.is_empty());
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(hub.workers.is_empty());
    }

    /// A replacement that was told to serve may hold connections when its
    /// command channel closes: it is sent nothing more, it is not killed, and
    /// its slot stays taken until its process has exited.
    ///
    /// TO SEE THIS RED: leave `run_state` as it is at the end of
    /// `Server::handle_worker_close`. Later orders are then queued on a channel
    /// that nobody reads.
    #[test]
    fn a_replacement_that_may_serve_is_not_killed_when_its_channel_closes() {
        let (system, mut hub) = scripted_hub(one_worker());
        let (id, token) = hub
            .launch_worker_awaiting_status(None, None, |_| Box::new(FirstAnswer::default()))
            .expect("the system launches a worker");
        hub.retain_listener_handoff_replacement(7, id, "a transfer".to_owned());
        hub.listener_handoff_replacements
            .get_mut(&7)
            .expect("the replacement of worker 7")
            .activation_requested = true;

        hub.on_worker_channel_closed(&token, id);
        assert!(system.killed.borrow().is_empty(), "it may be serving");
        assert_eq!(hub.workers[&token].run_state, RunState::Stopped);
        assert!(hub.startup_workers.is_empty());
        assert!(!hub.replacement_has_exited(id, false), "it still runs");
        assert_eq!(hub.workers_to_spawn(), 0);

        system.status.set(exited());
        assert!(hub.replacement_has_exited(id, false));
        assert_eq!(hub.workers_to_spawn(), 1);
    }
}
