//! Master command-server event loop.
//!
//! Drives the mio loop on the unix command socket: accepts CLI clients,
//! forwards verbs to workers via per-worker `Channel`s, replays the
//! configuration state on (re)connection, and consumes worker responses.
//! Holds the worker registry, accepts hot-upgrade FDs, and surfaces
//! supervisor metrics. Long-form lifecycle: `crates/bin/src/command/LIFECYCLE.md`.

mod workers;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fmt::{self, Debug},
    fs::{DirBuilder, File, OpenOptions, Permissions},
    io::{Error as IoError, ErrorKind, Read, Write},
    ops::{ControlFlow, Deref, DerefMut},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    },
    path::Path,
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use libc::pid_t;
use mio::{
    Interest, Poll, Token,
    net::{UnixListener, UnixStream},
};
use nix::errno::Errno;
use sozu_command_lib::{
    channel::Channel,
    config::Config,
    proto::command::{
        BackendEvent, BackendEventTagValues, Event, EventKind, Request, Response, ResponseContent,
        ResponseStatus, RunState, WorkerRequest, WorkerResponse, request::RequestType,
        response_content::ContentType,
    },
    ready::Ready,
    secret::ProtectedTransfer,
    state::{ConfigState, Undo},
    tags::ClusterTags,
};

use sozu_lib::metrics::{METRICS, names};

use self::workers::ListenerForward;
#[cfg(test)]
pub(crate) use self::workers::WorkerReadinessTask;
pub(crate) use self::workers::{InitialStatusVerdict, judge_initial_status};
pub(super) use self::workers::{REAP_POLL_INTERVAL, UNCONFIRMED_WORKER_EXIT};
// Public paths of the library. The binary compiles these modules as its own and
// does not use them all.
#[allow(unused_imports)]
pub use self::workers::WorkerTermination;
#[allow(unused_imports)]
pub use super::tasks::{
    DefaultGatherer, Gatherer, RequestId, TaskId, TaskSnapshotError, Timeout,
    parse_scatter_request_id,
};
use super::upgrade::{
    LegacyUpgradeData, ListenerHandoffReplacement, UpgradeDataError, UpgradeServerState,
    UpgradeSnapshot,
};
use crate::{
    command::{
        ListenError, listen_with_mode,
        protected::ProtectedRuntime,
        refusals::RefusalLedger,
        requests::{
            AuditExtras, AuditResult, ClientRequestOutcome, audit_emit_inline, begin_stop,
            load_state, load_static_config, undo_what_waited,
        },
        rollback::{RollbackLedger, RollbackTicket, Unwind},
        sessions::{
            ClientResult, ClientSession, EventSession, EventSessionResult, PausedClientSession,
            PausedWorkerSession, SessionSnapshotError, WorkerResult, WorkerSession,
            display_or_unknown, display_sanitized_kv_or_unknown, wants_to_tick,
        },
        state_save::StateSave,
        system::{Kernel, System},
        tasks::{
            GatheringTask, Route, TaskContainer, TaskContainerSnapshot, TaskRestoreTiming,
            TaskSnapshotTiming, TaskTable, TaskVerdict, scatter_request_id,
        },
        upgrade::{UpgradeData, recover_listeners, upgrade_main},
    },
    util::{UtilError, disable_close_on_exec, enable_close_on_exec, get_executable_path},
    worker::WorkerError,
};

/// How long the event loop may wait when a metric of the main process is still to
/// be sent to the statsd collector: a little more than the second that
/// `Aggregator::send_and_flush` (`crates/proto/src/metrics/mod.rs`) leaves between
/// two sendings of one metric.
const METRICS_SEND_INTERVAL: Duration = Duration::from_millis(1010);

/// How long the main process waits before it accepts again on a socket where it could not,
/// when no other event wakes it.
const ACCEPT_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Token of the read end of the `SIGTERM` self-pipe. `Token(0)` is the
/// command socket and sessions count up from 1 (`next_session_token`), so the
/// top of the range never collides with a session.
const SIGTERM_TOKEN: Token = Token(usize::MAX);

/// Token of the dedicated events listener.
///
/// Taken from the top of the range, not from the low end: `Token(0)` is the
/// command listener and `next_session_token` counts up from 1, but
/// `UpgradeSnapshot.next_session_id` is carried verbatim from an older main, so
/// a low token could already belong to a live client of the process we are
/// replacing.
const EVENTS_LISTENER_TOKEN: Token = Token(usize::MAX - 1);

/// The only `EventKind`s the events socket publishes.
///
/// An explicit allow-list, never a range test: `REMOVED_BACKEND_HAS_NO_CONNECTIONS`
/// is tag 3, which sits *inside* the historical 0..3 backend block, and it is
/// emitted from `impl Drop for Backend` with no cluster at all. The
/// control-plane audit kinds (4..26, 30, 31) belong to the `SubscribeEvents` bus
/// and must never reach a consumer that asked only for backend health.
const EVENTS_SOCKET_KINDS: [EventKind; 6] = [
    EventKind::BackendDown,
    EventKind::BackendUp,
    EventKind::HealthCheckHealthy,
    EventKind::HealthCheckUnhealthy,
    EventKind::NoAvailableBackends,
    EventKind::ClusterRecovered,
];

fn descriptor_has_pending_byte(fd: i32) -> Result<bool, IoError> {
    let mut byte = 0u8;
    loop {
        // SAFETY: `byte` is a valid one-byte output buffer and MSG_PEEK keeps
        // the stop intention available for the normal event-loop handler.
        let read = unsafe {
            libc::recv(
                fd,
                (&raw mut byte).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if read > 0 {
            return Ok(true);
        }
        if read == 0 {
            return Ok(false);
        }
        let error = IoError::last_os_error();
        match error.kind() {
            ErrorKind::Interrupted => continue,
            ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(error),
        }
    }
}

pub type ClientId = u32;
pub type SessionId = usize;
pub type WorkerId = u32;

/// Per-client capacity both buffers of every command-socket client channel are
/// allocated at, deliberately NOT the global `command_buffer_size`. The one
/// exception is structural, not configurable: `Channel::new` clamps any
/// initial capacity above `max_buffer_size` down to it (sozu-proxy/sozu#1416),
/// so an operator who sets `max_command_buffer_size` below 4096 gets a client
/// channel starting AT that ceiling, with a warning, never above it.
///
/// `command_buffer_size` sizes the one-or-few channel kinds: the
/// supervisor↔worker channels (`crate::worker`, `crate::upgrade`,
/// `CommandHub::prepare_with_system`) and the CLI's own end of this very
/// connection (`crate::ctl::create_channel`). This is the many-per-process
/// kind: `CommandHub::turn`'s accept loop registers one client per `accept()`
/// with no connection cap, so whatever goes here is multiplied by the number
/// of simultaneously connected same-UID processes.
///
/// It is an ADDRESS-SPACE floor, and a RESIDENT one for every page a client
/// has touched. `Channel::new` allocates both buffers eagerly and
/// `Buffer::with_capacity` is `vec![0; capacity]`, which the allocator serves
/// from fresh zero pages that do not fault until written; but
/// `Channel::try_shrink_front_buf` / `try_shrink_back_buf` shrink a grown
/// buffer back to this value and NEVER below. Growth ABOVE the floor is
/// released — `Buffer::shrink` truncates and `shrink_to_fit`s, so a client
/// that grew to 1 MB and drained gets that megabyte back; the floor itself is
/// what is never released while a client stays connected. Keep the two costs
/// apart — the difference between them is large, and mixing them up is how
/// this value gets sized wrong.
///
/// Measured at 2000 clients holding two buffers each, under the jemalloc this
/// binary actually links (`crates/bin/src/main.rs`'s `#[global_allocator]`): feeding
/// `command_buffer_size` in at its 1 MB built-in default costs 4737 MiB of
/// address space and 9 MiB RSS while untouched, rising to 3837 MiB RSS once
/// every page is written — about 2.4 MiB of address space per client, and up
/// to 1.9 MiB resident per client. Today's value costs 18 MiB of address space
/// and 17 MiB RSS across the same 2000 clients, faulted or not: about 9 KiB
/// per client either way.
///
/// So the cheapest attack — connect and send nothing — buys address space, not
/// RSS: a client that never writes faults neither buffer. That is still worth
/// refusing under `RLIMIT_AS` or strict overcommit. The resident cost does not
/// arrive with the first byte either: it arrives page by page, as a client
/// FILLS its buffers. A 200-byte `status` request faults one page, and the
/// same 2000 clients with 1 KiB touched in each buffer cost 28 MiB RSS at the
/// 1 MB size, not the 3837 MiB above. Both multiply against
/// `CommandHub::turn`'s uncapped accept loop, and a client that never writes
/// never reaches `command_allowed_uids` (`crate::command::requests`), which
/// rejects at the REQUEST layer, after registration. Capping connections is
/// the fix for that and is a separate change; raising this floor before the
/// cap exists is the wrong order.
///
/// No rationale was ever recorded for the value, and that is checked rather
/// than assumed: `f0ecc544` introduced it as the only commit of PR #1060,
/// which carries zero inline review comments, zero issue comments, and a body
/// that mentions neither `4096` nor a buffer nor a capacity. In that same
/// commit `from_upgrade_data` (now `CommandHub::prepare_with_system`)
/// already passed `command_buffer_size` — so the author had the configured
/// values in hand and diverged here, plausibly for one page per connection.
/// The `usize::MAX` ceiling it was paired with rules out a CEILING defence,
/// not a sizing intent, and the CWE-770 comment that later appeared at the
/// call site argues that ceiling only. The argument above is why the value is
/// kept now, written down so the next reader does not have to guess.
///
/// What keeping it small costs is reallocation, and only on the READ side.
/// `Channel::grow_size` has exactly two call sites, `Channel::readable` and
/// `try_read_delimited_message`, and both grow `front_buf`: a REQUEST that
/// fills the 2 MB default ceiling takes nine doublings from here and one from
/// 1 MB — eight saved, amortised against the socket reads of that same
/// request. A response saves none: `write_delimited_message` doubles in a
/// local variable and calls `back_buf.grow` once, one reallocation from either
/// floor. That is noise. Sizing this channel kind is a memory-per-client
/// decision, not a throughput one, which is why it does not follow the
/// global. Raise `max_command_buffer_size` to carry a larger payload; there is
/// no knob for this floor, and `doc/configure.md` says so.
///
/// Pinned by
/// `client_channel_initial_capacity_is_independent_of_command_buffer_size`.
const CLIENT_CHANNEL_INITIAL_BUFFER_SIZE: u64 = 4096;

/// Implemented by all objects that can behave like a client (for instance: notify of processing request)
pub trait MessageClient {
    /// return an OK to the client
    fn finish_ok<T: Into<String>>(&mut self, message: T);

    /// return response content to the client
    fn finish_ok_with_content<T: Into<String>>(&mut self, content: ResponseContent, message: T);

    /// return failure to the client
    fn finish_failure<T: Into<String>>(&mut self, message: T);

    /// return failure to the client, with what a part of the workers did all the same
    fn finish_failure_with_content<T: Into<String>>(
        &mut self,
        content: ResponseContent,
        message: T,
    );

    /// notify the client about an ongoing task
    fn return_processing<T: Into<String>>(&mut self, message: T);

    /// transmit response content to the client, even though a task is not finished
    fn return_processing_with_content<S: Into<String>>(
        &mut self,
        message: S,
        content: ResponseContent,
    );
}

#[derive(thiserror::Error, Debug)]
pub enum HubError {
    #[error("could not create main server: {0}")]
    CreateServer(ServerError),
    #[error("could not get executable path")]
    GetExecutablePath(UtilError),
    #[error("invalid main-upgrade data: {0}")]
    InvalidUpgradeData(#[from] UpgradeDataError),
    #[error("invalid main-upgrade snapshot: {0}")]
    InvalidUpgradeSnapshot(String),
    #[error(
        "main upgrade requires Linux worker exit handles for workers without confirmed exit; arrange a controlled service restart"
    )]
    MissingWorkerExitHandles,
    #[error("could not bind the events socket: {0}")]
    BindEventsListener(String),
    #[error("could not restore a command session: {0}")]
    RestoreSession(#[from] SessionSnapshotError),
    #[error("could not snapshot or restore a command task: {0}")]
    RestoreTask(#[from] TaskSnapshotError),
    #[error("could not register restored {kind} session {id}: {error}")]
    RegisterRestoredSession {
        kind: &'static str,
        id: u32,
        #[source]
        error: IoError,
    },
}

/// Bind the dedicated events listener described by `config`, if any.
///
/// The same steps as the command socket's bind in `begin_main_process`: unlink
/// a stale socket, then `listen_with_mode`. Shared so the two cannot drift, and
/// so an upgraded main produces a socket with exactly the permissions a cold
/// start would.
///
/// Called on a cold start, and on an upgrade **only** when the snapshot
/// carries no `events_socket_fd` — that is, when the replacement is taking
/// over from a main that predates the feature. A normal upgrade inherits the
/// descriptor instead (`CommandHub::prepare_with_system`), which is what keeps a
/// rollback safe: a failed upgrade leaves the OLD main running, and a path
/// this function had already unlinked would strand that main's listener on a
/// deleted inode with no way to re-bind it. Binding fresh is safe in the
/// pre-feature direction precisely because there is no old listener to strand.
pub(crate) fn bind_events_listener(config: &Config) -> Result<Option<UnixListener>, HubError> {
    let Some(path) = config
        .events_socket_path()
        .map_err(|error| HubError::BindEventsListener(error.to_string()))?
    else {
        return Ok(None);
    };
    let path = Path::new(&path);

    if std::fs::metadata(path).is_ok() {
        std::fs::remove_file(path).map_err(|error| {
            HubError::BindEventsListener(format!("could not delete {path:?}: {error}"))
        })?;
    }
    let listener = listen_with_mode(path, config.events_socket_mode).map_err(|error| {
        HubError::BindEventsListener(match error {
            ListenError::Bind(error) => format!("bind {path:?}: {error}"),
            ListenError::SetMode(error) => format!("set permissions on {path:?}: {error}"),
        })
    })?;

    Ok(Some(listener))
}

/// A platform to receive client connections, pass orders to workers,
/// gather data, etc.
#[derive(Debug)]
pub struct CommandHub {
    /// contains workers and the event loop
    pub server: Server,
    /// keeps track of agents that contacted Sōzu on the UNIX socket, in the
    /// order they were accepted
    clients: BTreeMap<Token, ClientSession>,
    /// Path of the command socket we're accepting on, stamped into every
    /// accepted [`ClientIdentity::socket_path`]. Stored as `Arc<str>` so it
    /// clones cheaply per-session.
    command_socket_path: std::sync::Arc<str>,
    /// read end of the `SIGTERM` self-pipe, set by [`CommandHub::handle_sigterm`]
    sigterm_receiver: Option<UnixStream>,
    /// Sessions whose userspace buffers or worker pending queue already held
    /// work at the snapshot boundary. Mio cannot rediscover userspace bytes,
    /// so each token is ticked once immediately after COMMIT.
    restored_session_ticks: BTreeSet<Token>,
    /// Cold start only: the systemd `READY=1` is still owed. Armed by
    /// [`CommandHub::arm_cold_ready`] once the initial workers and the static
    /// and saved configuration are queued, disarmed by the one announcement.
    cold_ready_pending: bool,
    /// The dedicated read-only events listener, when `events_socket` is
    /// configured. `None` keeps every event path below inert.
    events_listener: Option<UnixListener>,
    /// Readers connected to the events socket. Kept apart from `clients`
    /// because they are owed nothing: they never dispatch a request, never
    /// hold up a main upgrade, and never delay shutdown.
    event_readers: BTreeMap<Token, EventSession>,
    /// Path of the events socket, stamped into every accepted reader.
    events_socket_path: std::sync::Arc<str>,
    /// The instant clients that still hold unflushed bytes stop being waited
    /// for once the main is `Stopping`; set when the loop first sees that state.
    stopping_flush_deadline: Option<Instant>,
    /// The listening sockets where a client waits that could not be accepted, for want
    /// of a descriptor for example. Mio reported it once: each turn tries again.
    unaccepted: BTreeSet<Token>,
}

/// The tests of the supervisor name the tasks and their routes as fields of the
/// `Server`: `hub.tasks`, `server.queued_tasks`, `server.in_flight`.
#[cfg(test)]
impl Deref for Server {
    type Target = TaskTable;

    fn deref(&self) -> &Self::Target {
        &self.task_table
    }
}
#[cfg(test)]
impl DerefMut for Server {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.task_table
    }
}

/// Fully validated and registered replacement Hub that cannot touch any
/// command or worker data descriptor until the handoff commits.
pub struct PausedCommandHub {
    server: Server,
    clients: Vec<PausedClientSession>,
    workers: Vec<PausedWorkerSession>,
    command_socket_path: std::sync::Arc<str>,
    /// The events listener the committed hub will own. Bound during PREPARED
    /// like every other resource, so a failure to bind rolls back to the old
    /// main instead of leaving a half-built one.
    events_listener: Option<UnixListener>,
    events_socket_path: std::sync::Arc<str>,
    restored_session_ticks: BTreeSet<Token>,
    restored_worker_tokens: HashSet<Token>,
    /// Read end of the SIGTERM self-pipe, installed during PREPARED so a
    /// failure to create it still rolls back to the old main.
    sigterm_receiver: Option<UnixStream>,
}

impl Deref for CommandHub {
    type Target = Server;

    fn deref(&self) -> &Self::Target {
        &self.server
    }
}
impl DerefMut for CommandHub {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.server
    }
}

/// Set CLOEXEC on every descriptor, trying them all and reporting the first
/// failure.
fn enable_cloexec_on(fds: impl IntoIterator<Item = i32>) -> Result<(), ServerError> {
    let mut first_error = None;
    for fd in fds {
        if let Err(error) = enable_close_on_exec(fd) {
            error!(
                "could not enable close-on-exec on inherited fd {}: {}",
                fd, error
            );
            first_error.get_or_insert(error);
        }
    }
    match first_error {
        Some(error) => Err(ServerError::EnableCloexec(error)),
        None => Ok(()),
    }
}

impl PausedCommandHub {
    /// Install the replacement main's SIGTERM handler before PREPARED.
    ///
    /// Nothing here touches a descriptor shared with the old main: the
    /// self-pipe is private to this process and joins this Hub's own poll. A
    /// SIGTERM received before COMMIT is held in the pipe; the old main aborts
    /// the upgrade on its own pending SIGTERM and kills this process, and one
    /// that arrives after its check is honoured by this Hub's event loop. The
    /// blocking wait for COMMIT retries the read the signal interrupts (a read
    /// with `SO_RCVTIMEO` is never restarted, even under `SA_RESTART`), so the
    /// signal cannot fail the handoff. See [`CommandHub::handle_sigterm`].
    pub fn handle_sigterm(&mut self) -> Result<(), ServerError> {
        self.sigterm_receiver = Some(
            self.server
                .system
                .watch_sigterm(&self.server.poll, SIGTERM_TOKEN)?,
        );
        Ok(())
    }

    /// Observe a queued stop without consuming it before a legacy ACK.
    pub(crate) fn sigterm_pending(&self) -> Result<bool, IoError> {
        self.sigterm_receiver
            .as_ref()
            .map_or(Ok(false), |receiver| {
                descriptor_has_pending_byte(receiver.as_raw_fd())
            })
    }

    /// Restore CLOEXEC on every inherited descriptor before PREPARED.
    ///
    /// `FD_CLOEXEC` is a flag of this process's descriptor table entry, not of
    /// the open file description shared with the old main, so setting it
    /// before COMMIT changes nothing the old main can observe.
    pub fn enable_cloexec_after_upgrade(&self) -> Result<(), ServerError> {
        let fds = std::iter::once(self.server.unix_listener.as_raw_fd())
            .chain(self.events_listener.iter().map(AsRawFd::as_raw_fd))
            .chain(self.clients.iter().map(PausedClientSession::channel_fd))
            .chain(
                self.workers
                    .iter()
                    .flat_map(|worker| [worker.channel_fd(), worker.scm_fd()]),
            );
        enable_cloexec_on(fds)
    }

    /// Cross the COMMIT boundary. This is the first point at which restored
    /// client and worker channels can perform data I/O.
    pub fn activate(mut self) -> Result<CommandHub, HubError> {
        let mut clients = BTreeMap::new();
        for client in self.clients.drain(..) {
            clients.insert(client.token(), client.resume());
        }
        for worker in self.workers.drain(..) {
            self.server.workers.insert(worker.token(), worker.resume()?);
        }
        self.server.restored_worker_tokens = self.restored_worker_tokens;
        self.server.update_counts();
        // The old main process may have held a change that its file did not.
        self.server.mark_state_changed(true);
        let mut hub = CommandHub {
            server: self.server,
            clients,
            command_socket_path: self.command_socket_path,
            sigterm_receiver: self.sigterm_receiver,
            restored_session_ticks: self.restored_session_ticks,
            cold_ready_pending: false,
            events_listener: self.events_listener,
            // Readers are NOT carried across a handoff. Their queues are
            // unbounded operator-controlled data, and making
            // `generate_upgrade_data` wait for them — as it does for clients
            // with deferred responses — would hand a slow consumer a veto over
            // `sozu upgrade`. They observe EOF and reconnect to the listener
            // the new main now owns, within one event-loop iteration.
            event_readers: BTreeMap::new(),
            events_socket_path: self.events_socket_path,
            stopping_flush_deadline: None,
            unaccepted: BTreeSet::new(),
        };
        hub.register_events_listener()?;
        Ok(hub)
    }
}

impl CommandHub {
    /// Observe, without consuming, a SIGTERM already queued for the old main.
    /// A pending stop wins over a not-yet-committed upgrade.
    pub(crate) fn sigterm_pending(&self) -> Result<bool, IoError> {
        self.sigterm_receiver
            .as_ref()
            .map_or(Ok(false), |receiver| {
                descriptor_has_pending_byte(receiver.as_raw_fd())
            })
    }

    /// Record the successful handoff and durably retain its terminal response
    /// until the inherited client buffer can accept it.
    pub fn complete_main_upgrade(
        &mut self,
        token: Token,
        new_main_pid: u32,
    ) -> Result<(), HubError> {
        let audit_target = format!(
            "executable:{} boot_generation:{}",
            self.server.executable_path.as_str(),
            self.server.boot_generation
        );
        {
            let client = self.clients.get_mut(&token).ok_or_else(|| {
                HubError::InvalidUpgradeSnapshot(format!(
                    "upgrade client token {} disappeared before activation",
                    token.0
                ))
            })?;
            audit_emit_inline(
                &mut self.server,
                client,
                EventKind::MainUpgraded,
                "main_upgraded",
                "config.main_upgraded",
                audit_target,
                AuditResult::Ok,
                AuditExtras::default(),
            );
        }
        self.flush_pending_audit_events();

        let response = Response {
            status: ResponseStatus::Ok.into(),
            message: format!(
                "Upgrade successful, closing main process. New main process has pid {new_main_pid}"
            ),
            content: None,
        };
        let client = self.clients.get_mut(&token).ok_or_else(|| {
            HubError::InvalidUpgradeSnapshot(format!(
                "upgrade client token {} disconnected during activation",
                token.0
            ))
        })?;
        if client.queue_response(response, 1) {
            Ok(())
        } else {
            Err(HubError::InvalidUpgradeSnapshot(
                "could not queue the terminal main-upgrade response".to_owned(),
            ))
        }
    }

    /// Promote queued tasks into the active map and finish every task whose
    /// gatherer or absolute deadline is already terminal. This is the first
    /// task sweep the replacement Hub runs after COMMIT, so restored queued
    /// tasks pass through the same callback path as pre-upgrade active tasks
    /// without replaying their original request.
    pub(crate) fn finish_ready_tasks(&mut self, now: Instant) {
        if let Some(task_id) = self
            .server
            .pending_stop
            .as_mut()
            .and_then(|stop| stop.superseded.take())
        {
            self.server.task_table.tasks.remove(&task_id);
            self.server.cancel_task(task_id);
        }
        let stopping_workers = self.server.run_state == ServerState::WorkersStopping;
        self.server.note_listener_handoffs();
        let mut waiting = BTreeMap::new();
        for (task_id, mut task) in self.server.task_table.begin_sweep() {
            match task.verdict(now, stopping_workers) {
                TaskVerdict::Interrupted(worker_id) => {
                    self.server.cancel_task(task_id);
                    let message =
                        format!("Upgrade of worker {worker_id} interrupted by supervisor shutdown");
                    error!("{}", message);
                    if let Some(client) = task
                        .job
                        .client_token()
                        .and_then(|token| self.clients.get_mut(&token))
                    {
                        client.queue_response(
                            Response {
                                status: ResponseStatus::Failure.into(),
                                message,
                                content: None,
                            },
                            1,
                        );
                    }
                }
                TaskVerdict::Finished => self.handle_finishing_task(task_id, task, false),
                TaskVerdict::TimedOut => self.handle_finishing_task(task_id, task, true),
                TaskVerdict::Waiting => {
                    waiting.insert(task_id, task);
                }
            }
        }
        self.server.task_table.end_sweep(waiting);
        #[cfg(debug_assertions)]
        self.server.rollbacks.check_invariants();
        self.finish_stop();
        if self.server.run_state == ServerState::Stopping {
            self.end_orders_in_flight();
        }
        // The one place the tasks that stay alive are all in sight, the ones
        // that just chained included: a worker is upgrading exactly while one
        // of them names it, so a task that ended however it ended frees it.
        self.server.upgrading_workers = self
            .server
            .task_table
            .live()
            .filter_map(|task| task.job.upgrading_worker_id())
            .collect();
        self.server.note_listener_handoffs();
        self.server.close_abandoned_handoffs();
        undo_what_waited(&mut self.server);
    }

    fn finish_stop(&mut self) {
        let Some(mut stop) = self
            .server
            .pending_stop
            .take_if(|stop| stop.outcome.is_some())
        else {
            return;
        };
        let mut outcome = stop.outcome.expect("finished stop has an outcome");
        if outcome.stop_main {
            // Decide after the whole task sweep, which can fence more workers
            // even after the stop task has proposed its outcome.
            self.server.observe_unconfirmed_stopped_workers();
            let mut unconfirmed: Vec<_> = self
                .server
                .unresolved_stopped_workers()
                .map(|worker| worker.id)
                .collect();
            if !unconfirmed.is_empty() {
                unconfirmed.sort_unstable();
                outcome = StopOutcome {
                    stop_main: false,
                    result: Err(format!(
                        "Shutdown could not confirm exit of workers {unconfirmed:?}. The main process remains up. Retry a hard stop after exit is confirmed or arrange a controlled service restart"
                    )),
                };
            }
        }
        let StopOutcome { stop_main, result } = outcome;
        stop.forced_exits.extend(
            self.server
                .workers
                .values()
                .filter(|worker| worker.exit_was_killed && stop.failed_workers.contains(&worker.id))
                .map(|worker| worker.id),
        );
        let (status, mut message, fallback) = match result {
            Ok(message) => (ResponseStatus::Ok, message, "Main is stopping."),
            Err(message) if stop_main => (
                ResponseStatus::Failure,
                message,
                "Stop failed. Main is stopping. See logs.",
            ),
            Err(message) => (
                ResponseStatus::Failure,
                message,
                "Stop failed. Main remains up. See logs.",
            ),
        };
        if !stop.forced_exits.is_empty() {
            message.push_str(&format!(
                " Confirmed exit after SIGKILL for worker(s) {:?}.",
                stop.forced_exits
            ));
        }
        match status {
            ResponseStatus::Failure if !stop.failed_workers.is_empty() => {
                error!("{} Failed worker IDs: {:?}.", message, stop.failed_workers);
            }
            ResponseStatus::Failure => error!("{}", message),
            _ if !stop.forced_exits.is_empty() => warn!("{}", message),
            _ => info!("{}", message),
        }
        for (token, count) in stop.clients {
            if let Some(client) = self.clients.get_mut(&token) {
                client.queue_stop_response(status, &message, fallback, count);
            }
        }
        if stop_main {
            self.server.run_state = ServerState::Stopping;
        }
    }

    /// The main process ends, and no longer reads what the workers say of the orders
    /// that are still in flight. Tell the clients that wait for one, and end it as if its
    /// time were over: the audit trail is owed its last line. An order left in the table
    /// could reach its deadline while the clients read, and answer its own again.
    fn end_orders_in_flight(&mut self) {
        for (task_id, task) in self.server.task_table.take_orders() {
            let waiting = task.job.client_token();
            if let Some(client) = waiting.and_then(|token| self.clients.get_mut(&token)) {
                let response = Response {
                    status: ResponseStatus::Failure.into(),
                    message: "The main process stops before every worker answered".to_owned(),
                    content: None,
                };
                client.queue_response(response, 1);
            }
            task.job.on_finish(&mut self.server, &mut None, true);
            self.server.task_table.retire_routes_of(task_id);
        }
        debug_assert!(
            self.server
                .task_table
                .live()
                .all(|task| task.job.client_token().is_none()),
            "an order that ends with the main process must not start another one"
        );
    }

    /// Launch the workers, then load the configuration and the saved state:
    /// what a main process does before its event loop, unless it takes over
    /// from another one.
    pub fn boot(&mut self) -> Result<(), ServerError> {
        info!("Launching workers");
        for _ in 0..self.server.config.worker_count {
            self.server.launch_new_worker(None)?;
        }

        info!("Load static configuration");
        load_static_config(&mut self.server, None, None);

        if let Some(path) = self.server.config.saved_state.clone() {
            load_state(&mut self.server, None, &path);
        }

        // #228: systemd is told the master is ready (Type=notify) by the event
        // loop, once the workers and the queued startup tasks have settled.
        self.arm_cold_ready();
        Ok(())
    }

    /// Owe systemd the cold-start `READY=1`, to be announced by
    /// [`Self::announce_cold_ready`] once startup has settled.
    pub(crate) fn arm_cold_ready(&mut self) {
        self.cold_ready_pending = true;
    }

    /// Announce the cold-start `READY=1`, once, when startup has settled: no
    /// task is queued or active, every configured worker answered its initial
    /// `Status`, and no worker bootstrap or protected change is unresolved,
    /// the file-backed health check headers of the configuration included.
    /// Anything else leaves the gate armed for a later sweep; an automatic
    /// restart can resolve a missing or fenced worker.
    pub(crate) fn announce_cold_ready(&mut self) {
        if !self.cold_ready_pending {
            return;
        }
        let running = self
            .server
            .workers
            .values()
            .filter(|worker| worker.run_state == RunState::Running)
            .count();
        let quiet = self.server.task_table.is_empty()
            && running >= usize::from(self.server.config.worker_count)
            && self.server.startup_workers.is_empty()
            && self.server.bootstrapping_workers.is_empty();
        // The generic startup tasks are over: the file-backed headers follow,
        // and the gate stays closed until they are decided.
        if quiet {
            super::protected::maybe_begin_cold_start(&mut self.server);
        }
        let settled = quiet
            && self.server.task_table.is_empty()
            && self.server.protected.is_snapshot_safe(&self.server.state);
        if settled {
            self.cold_ready_pending = false;
            super::requests::notify_ready();
        }
    }

    pub fn new(
        unix_listener: UnixListener,
        events_listener: Option<UnixListener>,
        config: Config,
        executable_path: String,
    ) -> Result<Self, HubError> {
        Self::with_system(
            Rc::new(Kernel::default()),
            unix_listener,
            events_listener,
            config,
            executable_path,
        )
    }

    /// [`Self::new`] on the operating system `system`.
    pub fn with_system(
        system: Rc<dyn System>,
        unix_listener: UnixListener,
        events_listener: Option<UnixListener>,
        config: Config,
        executable_path: String,
    ) -> Result<Self, HubError> {
        let command_socket_path: std::sync::Arc<str> = config
            .command_socket_path()
            .unwrap_or_else(|_| "unknown".to_owned())
            .into();
        let events_socket_path: std::sync::Arc<str> = config
            .events_socket_path()
            .ok()
            .flatten()
            .unwrap_or_else(|| "unknown".to_owned())
            .into();
        let mut hub = Self {
            server: Server::with_system(system, unix_listener, config, executable_path)
                .map_err(HubError::CreateServer)?,
            clients: BTreeMap::new(),
            command_socket_path,
            sigterm_receiver: None,
            restored_session_ticks: BTreeSet::new(),
            cold_ready_pending: false,
            events_listener,
            event_readers: BTreeMap::new(),
            events_socket_path,
            stopping_flush_deadline: None,
            unaccepted: BTreeSet::new(),
        };
        hub.register_events_listener()?;
        Ok(hub)
    }

    /// Put the events listener, if there is one, into the event loop.
    fn register_events_listener(&mut self) -> Result<(), HubError> {
        let Some(listener) = self.events_listener.as_mut() else {
            return Ok(());
        };
        self.server
            .poll
            .registry()
            .register(listener, EVENTS_LISTENER_TOKEN, Interest::READABLE)
            .map_err(|io_error| HubError::CreateServer(ServerError::RegisterChannel(io_error)))
    }

    /// Accept one reader on the dedicated events socket.
    ///
    /// There is no request layer here, so `command_allowed_uids` — which is
    /// checked when a request is dispatched, well after accept — has no
    /// analogue. Authorization is therefore entirely accept-time: the socket's
    /// file mode (stricter than the command socket's, see
    /// `parse_events_socket_mode`), an optional `SO_PEERCRED` allow-list, and
    /// a cap on concurrent readers.
    pub(crate) fn register_event_reader(&mut self, mut stream: UnixStream) {
        let peer_cred = peer_cred_from_stream(&stream);

        // Over the cap we accept and then drop, rather than refusing to
        // accept: the level-triggered readable edge has to be consumed or the
        // loop spins on a listener it never drains. The peer sees EOF.
        if self.event_readers.len() >= self.server.config.events_socket_max_readers {
            incr!(names::events_socket::REFUSED);
            warn!(
                "events socket: refusing a reader, {} already connected (events_socket_max_readers)",
                self.event_readers.len()
            );
            return;
        }

        if !self.event_reader_is_allowed(&peer_cred) {
            incr!(names::events_socket::REFUSED);
            let comm = peer_cred.pid.and_then(peer_comm);
            warn!("{}", refused_event_reader_line(&peer_cred, comm.as_deref()));
            return;
        }

        let token = self.next_session_token();
        if let Err(err) = self.register(token, &mut stream) {
            error!(
                "Could not register events reader (token={:?}): {} — dropping connection",
                token, err
            );
            return;
        }

        let actor_comm = peer_cred.pid.and_then(peer_comm);
        let actor_user = peer_cred.uid.and_then(peer_user);
        // Same CWE-770 reasoning as `register_client`: the ceiling is
        // `max_command_buffer_size`, never unbounded. The initial capacity
        // matches the command socket's because this is also a
        // many-readers-per-process channel kind.
        let channel = Channel::new(
            stream,
            CLIENT_CHANNEL_INITIAL_BUFFER_SIZE,
            self.server.config.max_command_buffer_size,
        );
        let id = self.next_client_id();
        let session = EventSession::new(
            channel,
            id,
            token,
            peer_cred,
            actor_comm,
            actor_user,
            self.events_socket_path.clone(),
            self.server.config.events_socket_queue_size,
        );
        info!("Register new events reader: {}", session.audit_context());
        debug_assert!(
            !self.event_readers.contains_key(&token),
            "register_event_reader must use a fresh session token"
        );
        self.event_readers.insert(token, session);
        gauge!(names::events_socket::READERS, self.event_readers.len());
    }

    /// Is this peer allowed on the events socket?
    ///
    /// Absent allow-lists admit whatever the socket mode admits. A peer whose
    /// credentials could not be read is refused when a list is configured: the
    /// operator asked for a specific set, and "unknown" is not in it.
    fn event_reader_is_allowed(&self, peer_cred: &PeerCred) -> bool {
        if let Some(allowed) = self.server.config.events_socket_allowed_uids.as_ref()
            && !peer_cred.uid.is_some_and(|uid| allowed.contains(&uid))
        {
            return false;
        }
        if let Some(allowed) = self.server.config.events_socket_allowed_gids.as_ref()
            && !peer_cred.gid.is_some_and(|gid| allowed.contains(&gid))
        {
            return false;
        }
        true
    }

    /// Drive one events reader and drop it when it closes.
    fn drive_event_reader(&mut self, token: Token, ready: Ready) {
        let Some(reader) = self.event_readers.get_mut(&token) else {
            return;
        };
        reader.update_readiness(ready);
        if matches!(reader.ready(), EventSessionResult::CloseSession) {
            let mut reader = self
                .event_readers
                .remove(&token)
                .expect("the reader was just looked up");
            // `Channel` implements `mio::event::Source`, so it deregisters
            // itself; dropping the stream without this would leave a stale
            // registration for a token we may hand out again.
            let _ = self.server.poll.registry().deregister(&mut reader.channel);
            info!(
                "events reader disconnected: {}, {} event(s) dropped for it",
                reader.audit_context(),
                reader.dropped()
            );
            gauge!(names::events_socket::READERS, self.event_readers.len());
        }
    }

    /// Publish one worker transition on the events socket, if it is one of the
    /// six backend-health kinds.
    ///
    /// It gets its number even when nobody is there to read it, or the next
    /// reader would take the events that it missed for none at all.
    fn publish_backend_event(&mut self, worker_id: WorkerId, event: &Event) {
        // The feature is off, which is the default.
        if self.events_listener.is_none() {
            return;
        }
        let Ok(kind) = EventKind::try_from(event.kind) else {
            return;
        };
        if !EVENTS_SOCKET_KINDS.contains(&kind) {
            return;
        }
        self.server.events_sequence = self.server.events_sequence.saturating_add(1);
        // No fold, no allocation and no clock read for nobody.
        if self.event_readers.is_empty() {
            return;
        }

        // Folded per publication rather than memoised. `NO_AVAILABLE_BACKENDS`
        // and `CLUSTER_RECOVERED` are worker-local, so they arrive once per
        // worker, and a cluster losing N backends emits N transitions per
        // worker: with very many frontends this fold is worth caching per
        // state epoch. That is deliberately left out here, because the cache
        // is only as correct as its invalidation and `Server::state` has ~144
        // read sites and 10 mutation sites — a stale tag map would be
        // invisible. Measure first, then cache as its own change.
        let folded = match event.cluster_id.as_deref() {
            Some(cluster_id) => self.server.state.fold_cluster_tags(cluster_id),
            // Passive detection can raise BACKEND_DOWN/UP for a backend with
            // no cluster. The transition happened, so publish it, with no
            // tags rather than not at all.
            None => ClusterTags::empty(String::new()),
        };

        let backend_event = BackendEvent {
            kind: event.kind,
            worker_id,
            cluster_id: event.cluster_id.clone(),
            backend_id: event.backend_id.clone(),
            address: event.address,
            tags: folded
                .tags
                .into_iter()
                .map(|(key, values)| {
                    (
                        key,
                        BackendEventTagValues {
                            values: values.into_iter().collect(),
                        },
                    )
                })
                .collect(),
            frontend_count: folded.frontend_count as u64, // usize -> u64
            sequence: self.server.events_sequence,
            timestamp: unix_millis(),
            counted_since: Some(self.server.events_counted_since),
        };

        let response = Response {
            status: ResponseStatus::Processing.into(),
            message: String::new(),
            content: Some(ContentType::BackendEvent(backend_event).into()),
        };

        for reader in self.event_readers.values_mut() {
            reader.publish(&response);
        }
        incr!(names::events_socket::PUBLISHED);
    }

    /// Turn `SIGTERM` into a stop of the workers instead of an immediate death.
    ///
    /// A unit without `ExecStop=` stops with `SIGTERM` to every process of its
    /// control group. Workers ignore it (`begin_worker_process`); the main
    /// process catches it here and stops them the way `sozu shutdown` does:
    /// the first `SIGTERM` is a soft stop, a second one while the workers still
    /// drain is a hard stop. Each worker then leaves its event loop and flushes
    /// its log buffers. Bounding the drain is left to the supervisor: systemd
    /// sends `SIGKILL` once `TimeoutStopSec` expires. The flush of the command
    /// clients that follows the drain is bounded by [`Self::turn`] itself, at
    /// one `worker_timeout`.
    ///
    /// The handler writes to a socket pair whose read end joins the event loop
    /// under `SIGTERM_TOKEN`; the loop does the actual work
    /// (`CommandHub::on_sigterm`). Call it once per process, from the two entry
    /// points that run the loop: `begin_main_process` here, and
    /// `PreparedMain::prepare` through [`PausedCommandHub::handle_sigterm`]
    /// before PREPARED.
    pub fn handle_sigterm(&mut self) -> Result<(), ServerError> {
        self.sigterm_receiver = Some(
            self.server
                .system
                .watch_sigterm(&self.server.poll, SIGTERM_TOKEN)?,
        );
        Ok(())
    }

    /// Drain the `SIGTERM` self-pipe, then stop once per signal received: soft
    /// while running, hard while the workers still drain, nothing once the
    /// main process itself is stopping.
    fn on_sigterm(&mut self) {
        let Some(receiver) = self.sigterm_receiver.as_mut() else {
            return;
        };
        let mut signals = 0;
        let mut buffer = [0u8; 16];
        loop {
            match receiver.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => signals += read,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => {
                    error!("could not read the SIGTERM self-pipe: {}", error);
                    break;
                }
            }
        }
        for _ in 0..signals {
            match self.server.run_state {
                ServerState::Running => {
                    info!("received SIGTERM, soft stopping the workers");
                    begin_stop(&mut self.server, None, false);
                }
                ServerState::WorkersStopping => {
                    info!("received SIGTERM while the workers stop, hard stopping them");
                    begin_stop(&mut self.server, None, true);
                }
                ServerState::Stopping => {}
            }
        }
    }

    pub(crate) fn register_client(&mut self, mut stream: UnixStream) {
        let token = self.next_session_token();
        // Previously the registration error was logged and we continued
        // anyway, inserting a session whose underlying stream
        // had no mio readiness wired up. The session sat in
        // `self.clients` until manual cleanup. Treat registration failure
        // as terminal — drop the stream and return. The OS sends RST/EOF
        // to the peer when `stream` is dropped at the end of this scope.
        if let Err(err) = self.register(token, &mut stream) {
            error!(
                "Could not register client (token={:?}): {} — dropping connection",
                token, err
            );
            return;
        }
        let peer_cred = peer_cred_from_stream(&stream);
        let actor_comm = peer_cred.pid.and_then(peer_comm);
        let actor_user = peer_cred.uid.and_then(peer_user);
        // SECURITY (CWE-770): the client channel must NOT grow without
        // bound. The previous `u64::MAX` ceiling combined with
        // the doubling growth in `Channel::readable()` and the absence of
        // `Vec::try_reserve` in `Buffer::grow` meant any same-UID local
        // process could send a single oversized length-prefixed message and
        // OOM the main process. Bind to `max_command_buffer_size` (default
        // 2 MB, configurable) — same ceiling worker channels at the
        // fork_main_into_worker site already use. Operators who legitimately
        // need a larger ceiling can raise `max_command_buffer_size` in the
        // global config. That paragraph is about the CEILING only; the
        // initial capacity next to it is `CLIENT_CHANNEL_INITIAL_BUFFER_SIZE`
        // and its own rationale is recorded there.
        let channel = Channel::new(
            stream,
            CLIENT_CHANNEL_INITIAL_BUFFER_SIZE,
            self.config.max_command_buffer_size,
        );
        let id = self.next_client_id();
        let session = ClientSession::new(
            channel,
            id,
            token,
            peer_cred,
            actor_comm,
            actor_user,
            self.command_socket_path.clone(),
        );
        info!(
            "Register new client: {} (actor_uid={} actor_pid={} actor_user={} actor_comm={})",
            id,
            session.actor_uid_display(),
            session.actor_pid_display(),
            session.actor_user_display(),
            session.actor_comm_display()
        );
        debug!("registering client {:?}", session);
        // `token` came from the monotonic `next_session_token`, so it must not
        // already key a live client; a collision would evict an existing
        // client session and leak its channel/fd.
        debug_assert!(
            !self.clients.contains_key(&token),
            "register_client must use a fresh session token"
        );
        let clients_before = self.clients.len();
        self.clients.insert(token, session);
        // INVARIANT: exactly one client was registered, and it maps back from
        // its token carrying the id/token we stamped. Every later lookup
        // (`get_client_mut`, the event-loop dispatch) keys on this token.
        debug_assert_eq!(
            self.clients.len(),
            clients_before + 1,
            "register_client must add exactly one client session"
        );
        debug_assert!(
            self.clients
                .get(&token)
                .is_some_and(|c| c.token == token && c.id == id),
            "registered client must map back from its token with matching id"
        );
    }

    /// Drain audit events queued by the [Server] and fan them out to every
    /// subscribed client (same path as worker-emitted backend events). Called
    /// from the event loop after handling a request or the end of a worker, and at
    /// the top of every iteration right after [`Self::finish_ready_tasks`]: the
    /// events a task raises when it completes come from no request handler.
    fn flush_pending_audit_events(&mut self) {
        let events: Vec<Event> = self.server.pending_audit_events.drain(..).collect();
        if events.is_empty() {
            return;
        }
        for event in events {
            for client_token in &self.server.event_subscribers {
                if let Some(client) = self.clients.get_mut(client_token) {
                    client.return_processing_with_content(
                        String::from("main"),
                        ContentType::Event(event.clone()).into(),
                    );
                }
            }
        }
    }

    pub(crate) fn get_client_mut(
        &mut self,
        token: &Token,
    ) -> Option<(&mut Server, &mut ClientSession)> {
        self.clients
            .get_mut(token)
            .map(|client| (&mut self.server, client))
    }

    /// What every task, active or queued, answers when asked to snapshot.
    #[cfg(test)]
    pub(crate) fn task_snapshot_results(
        &self,
    ) -> Vec<Result<TaskContainerSnapshot, TaskSnapshotError>> {
        let timing = TaskSnapshotTiming::now();
        self.server
            .task_table
            .live()
            .map(|task| task.snapshot(timing))
            .collect()
    }

    /// How many tasks are alive, active or queued.
    #[cfg(test)]
    pub(crate) fn live_task_count(&self) -> usize {
        self.server.task_table.live().count()
    }

    #[cfg(test)]
    pub(super) fn wait_for_test_replacement_fence(&mut self, source: WorkerId) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while self
            .server
            .listener_handoff_replacements
            .contains_key(&source)
        {
            let now = Instant::now();
            assert!(now < deadline, "the replacement fence did not finish");
            let delay = self.next_poll_timeout(now).expect("fence deadline");
            std::thread::sleep(delay.max(Duration::from_millis(1)));
            self.finish_ready_tasks(Instant::now());
        }
    }

    /// The token of the only registered client, for tests that drive one.
    #[cfg(test)]
    pub(crate) fn only_client_token(&self) -> Token {
        let mut tokens = self.clients.keys();
        let token = *tokens.next().expect("a registered client");
        assert!(tokens.next().is_none(), "exactly one registered client");
        token
    }

    /// Drop a client as [`CommandHub::run`] does once its connection closed.
    #[cfg(test)]
    pub(crate) fn forget_client(&mut self, token: &Token) {
        assert!(self.clients.remove(token).is_some(), "a registered client");
    }

    /// Recreate the descriptor-only Hub exported by Sōzu 2.2.1 without
    /// consuming command or worker data before the old main exits.
    pub(crate) fn prepare_from_legacy_upgrade_data(
        upgrade_data: LegacyUpgradeData,
    ) -> Result<PausedCommandHub, HubError> {
        let LegacyUpgradeData {
            command_socket_fd,
            config,
            next_client_id,
            next_session_id,
            next_task_id,
            next_worker_id,
            workers,
            mut state,
            boot_generation,
        } = upgrade_data;
        keep_certificates_of(&mut state);

        usize::try_from(config.command_buffer_size).map_err(|_| {
            HubError::InvalidUpgradeSnapshot("command buffer size exceeds usize".to_owned())
        })?;
        usize::try_from(config.max_command_buffer_size).map_err(|_| {
            HubError::InvalidUpgradeSnapshot("maximum command buffer size exceeds usize".to_owned())
        })?;

        let mut inherited_fds = HashSet::new();
        let mut add_fd = |kind: &str, fd: i32| -> Result<(), HubError> {
            if fd < 0 {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "{kind} descriptor is negative: {fd}"
                )));
            }
            if !inherited_fds.insert(fd) {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "descriptor {fd} is assigned more than once"
                )));
            }
            // SAFETY: F_GETFD only validates this process's inherited
            // descriptor and does not mutate the shared open file description.
            if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "could not validate {kind} descriptor {fd}: {}",
                    IoError::last_os_error()
                )));
            }
            Ok(())
        };
        add_fd("command listener", command_socket_fd)?;
        for worker in &workers {
            add_fd("worker channel", worker.channel_fd)?;
            add_fd("worker SCM socket", worker.scm_fd)?;
        }

        let mut worker_ids = HashSet::new();
        for worker in &workers {
            if !worker_ids.insert(worker.id) {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "duplicate worker id {}",
                    worker.id
                )));
            }
        }
        let live_worker_count = workers
            .iter()
            .filter(|worker| worker.run_state != RunState::Stopped)
            .count();
        let next_session_after_restore = next_session_id
            .checked_add(live_worker_count)
            .filter(|next| *next != SIGTERM_TOKEN.0)
            .ok_or_else(|| {
                HubError::InvalidUpgradeSnapshot(
                    "legacy worker tokens collide with the reserved SIGTERM token".to_owned(),
                )
            })?;
        if next_session_id == 0
            || next_session_id == SIGTERM_TOKEN.0
            || next_client_id == ClientId::MAX
            || next_worker_id == WorkerId::MAX
            || next_task_id == TaskId::MAX
            || workers
                .iter()
                .map(|worker| worker.id)
                .max()
                .is_some_and(|id| next_worker_id <= id)
        {
            return Err(HubError::InvalidUpgradeSnapshot(
                "one or more legacy next-id counters collide with restored state".to_owned(),
            ));
        }

        // SAFETY: `get_executable_path` is process-local observation; see the
        // corresponding V2 restoration path below.
        let executable_path =
            unsafe { get_executable_path().map_err(HubError::GetExecutablePath)? };
        // SAFETY: the descriptor was inherited from the old main, validated
        // above, and has one owner in this freshly execed process.
        let unix_listener = unsafe { UnixListener::from_raw_fd(command_socket_fd) };
        let command_socket_path: std::sync::Arc<str> = config
            .command_socket_path()
            .unwrap_or_else(|_| "unknown".to_owned())
            .into();
        let events_socket_path: std::sync::Arc<str> = config
            .events_socket_path()
            .ok()
            .flatten()
            .unwrap_or_else(|| "unknown".to_owned())
            .into();
        let events_listener = bind_events_listener(&config)?;
        let command_buffer_size = config.command_buffer_size;
        let max_command_buffer_size = config.max_command_buffer_size;
        let mut server =
            Server::new(unix_listener, config, executable_path).map_err(HubError::CreateServer)?;
        server.state = state;
        server.run_state = ServerState::Running;
        server.next_client_id = next_client_id;
        server.next_session_id = next_session_id;
        server.task_table.next_task_id = next_task_id;
        server.next_worker_id = next_worker_id;
        server.boot_generation = boot_generation;
        server.update_counts();

        let mut paused_workers = Vec::with_capacity(live_worker_count);
        for worker in workers {
            if worker.run_state == RunState::Stopped {
                // SAFETY: both validated descriptors have unique ownership in
                // this child. Dropping the child copies cannot affect the old
                // main's descriptor table or shared open file descriptions.
                drop(unsafe { OwnedFd::from_raw_fd(worker.channel_fd) });
                drop(unsafe { OwnedFd::from_raw_fd(worker.scm_fd) });
                continue;
            }
            let token = server.next_session_token();
            // SAFETY: both inherited descriptors passed the live/uniqueness
            // validation and ownership transfers to the paused session.
            let stream = unsafe { UnixStream::from_raw_fd(worker.channel_fd) };
            let scm_fd = unsafe { OwnedFd::from_raw_fd(worker.scm_fd) };
            let mut session = WorkerSession::restore_legacy_paused(
                stream,
                scm_fd,
                worker,
                token,
                command_buffer_size,
                max_command_buffer_size,
            )?;
            session.register(server.poll.registry()).map_err(|error| {
                HubError::RegisterRestoredSession {
                    kind: "worker",
                    id: session.id(),
                    error,
                }
            })?;
            paused_workers.push(session);
        }
        debug_assert_eq!(paused_workers.len(), live_worker_count);
        debug_assert_eq!(server.next_session_id, next_session_after_restore);

        let restored_session_ticks = paused_workers
            .iter()
            .map(PausedWorkerSession::token)
            .collect();
        let restored_worker_tokens = paused_workers
            .iter()
            .map(PausedWorkerSession::token)
            .collect();

        Ok(PausedCommandHub {
            server,
            clients: Vec::new(),
            workers: paused_workers,
            command_socket_path,
            events_listener,
            events_socket_path,
            restored_session_ticks,
            restored_worker_tokens,
            sigterm_receiver: None,
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn validate_worker_exit_handle(handle: &OwnedFd) -> Result<(), HubError> {
        // Linux checks the descriptor type before checking for a waitable
        // child. ECHILD is expected for an inherited worker or a reaped child.
        // SAFETY: `handle` keeps the fd open. The Linux syscall accepts null
        // output pointers. WNOHANG avoids blocking and WNOWAIT preserves status.
        let result = unsafe {
            libc::syscall(
                libc::SYS_waitid,
                libc::P_PIDFD,
                handle.as_raw_fd(),
                std::ptr::null_mut::<libc::siginfo_t>(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                std::ptr::null_mut::<libc::rusage>(),
            )
        };
        match Errno::result(result) {
            Ok(_) | Err(Errno::ECHILD) => Ok(()),
            Err(error) => Err(HubError::InvalidUpgradeSnapshot(format!(
                "could not validate received worker exit descriptor with waitid(P_PIDFD): {error}"
            ))),
        }
    }

    /// Recreate and register the command Hub, on the operating system `system`,
    /// without consuming any data.
    ///
    /// The returned wrapper deliberately exposes no event loop or sessions.
    /// Registration validates descriptors during PREPARED; only `activate`
    /// crosses the COMMIT boundary and makes data I/O possible.
    ///
    /// `protected` is the confirmed protected health check state a protocol-3
    /// hand-over carries; it is imported only once the snapshot's own
    /// configuration names exactly what it holds. Protocol 2 and the legacy
    /// reader carry none and start from an empty runtime.
    pub fn prepare_with_system(
        system: Rc<dyn System>,
        upgrade_data: UpgradeData,
        protected: Option<ProtectedTransfer>,
        exit_handles: Vec<OwnedFd>,
    ) -> Result<PausedCommandHub, HubError> {
        let UpgradeSnapshot {
            command_socket_fd,
            config,
            captured_monotonic_nanos,
            server_state: UpgradeServerState::Running,
            next_client_id,
            next_session_id,
            next_task_id,
            next_worker_id,
            upgrade_client_token,
            clients,
            workers,
            event_subscribers,
            in_flight,
            tasks,
            queued_tasks,
            pending_audit_events,
            mut state,
            boot_generation,
            events_socket_fd,
            events_sequence,
            events_counted_since,
            rollbacks,
            loaded_state_file,
        } = upgrade_data.into_snapshot()?;
        keep_certificates_of(&mut state);

        if workers.iter().any(|worker| {
            worker.needs_exit_handle() && (!cfg!(target_os = "linux") || !worker.has_exit_handle())
        }) {
            return Err(HubError::MissingWorkerExitHandles);
        }
        if workers
            .iter()
            .any(|worker| !worker.needs_exit_handle() && worker.has_exit_handle())
        {
            return Err(HubError::InvalidUpgradeSnapshot(
                "a stopped worker with confirmed exit must omit its exit handle".to_owned(),
            ));
        }
        let expected_exit_handles = workers
            .iter()
            .filter(|worker| worker.has_exit_handle())
            .count();
        if exit_handles.len() != expected_exit_handles {
            return Err(HubError::InvalidUpgradeSnapshot(format!(
                "expected {expected_exit_handles} worker exit handles, received {}",
                exit_handles.len()
            )));
        }
        for handle in &exit_handles {
            system.check_exit_handle(handle)?;
        }
        let restored_monotonic_nanos = system.monotonic_nanos()?;
        let handoff_nanos = restored_monotonic_nanos
            .checked_sub(captured_monotonic_nanos)
            .ok_or(UpgradeDataError::MonotonicClockWentBackwards)?;
        let restore_timing = TaskRestoreTiming {
            now: system.now(),
            handoff_elapsed: Duration::from_nanos(handoff_nanos),
        };

        let command_buffer_size = usize::try_from(config.command_buffer_size).map_err(|_| {
            HubError::InvalidUpgradeSnapshot("command buffer size exceeds usize".to_owned())
        })?;
        let max_command_buffer_size =
            usize::try_from(config.max_command_buffer_size).map_err(|_| {
                HubError::InvalidUpgradeSnapshot(
                    "maximum command buffer size exceeds usize".to_owned(),
                )
            })?;
        // `register_client` hands `Channel::new` this constant, which clamps
        // it to the ceiling (sozu-proxy/sozu#1416): expect the same value.
        let client_initial_buffer_size =
            usize::try_from(CLIENT_CHANNEL_INITIAL_BUFFER_SIZE.min(config.max_command_buffer_size))
                .map_err(|_| {
                    HubError::InvalidUpgradeSnapshot(
                        "client command buffer size exceeds usize".to_owned(),
                    )
                })?;
        let worker_initial_buffer_size = command_buffer_size;

        let mut inherited_fds: HashSet<_> = exit_handles.iter().map(AsRawFd::as_raw_fd).collect();
        let mut add_fd = |kind: &str, fd: i32| -> Result<(), HubError> {
            if fd < 0 {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "{kind} descriptor is negative: {fd}"
                )));
            }
            if !inherited_fds.insert(fd) {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "descriptor {fd} is assigned more than once"
                )));
            }
            Ok(())
        };
        add_fd("command listener", command_socket_fd)?;
        if let Some(fd) = events_socket_fd {
            add_fd("events listener", fd)?;
        }
        for client in &clients {
            add_fd("client channel", client.channel_fd())?;
        }
        for worker in &workers {
            add_fd("worker channel", worker.channel_fd())?;
            add_fd("worker SCM socket", worker.scm_fd())?;
        }

        // SAFETY: `get_executable_path` is marked unsafe to keep its FFI
        // signature consistent across platforms (see `crates/bin/src/util.rs`).
        // On Linux it just reads `/proc/self/exe`; on FreeBSD it issues a
        // `sysctl` call with stack-allocated MIB. This runs only inside
        // the supervisor's single-threaded reload path.
        let executable_path =
            unsafe { get_executable_path().map_err(HubError::GetExecutablePath)? };

        // SAFETY: `command_socket_fd` was inherited via the upgrade hand-off
        // (see `UpgradeData`) and is not owned elsewhere in this freshly
        // re-execed supervisor. Ownership transfers to the `UnixListener`,
        // whose `Drop` closes the descriptor.
        let unix_listener = unsafe { UnixListener::from_raw_fd(command_socket_fd) };

        let command_socket_path: std::sync::Arc<str> = config
            .command_socket_path()
            .unwrap_or_else(|_| "unknown".to_owned())
            .into();

        let events_socket_path: std::sync::Arc<str> = config
            .events_socket_path()
            .ok()
            .flatten()
            .unwrap_or_else(|| "unknown".to_owned())
            .into();
        // Inherit the descriptor the old main bound, rather than re-binding:
        // a rollback leaves that main running, and a path this process had
        // already unlinked would orphan its listener on a deleted inode.
        // `None` while `events_socket` is set means the snapshot came from a
        // main predating the feature, and binding fresh is safe in that
        // direction because there is no old listener to orphan.
        //
        // SAFETY: the descriptor was inherited through the upgrade hand-off
        // and is not owned elsewhere in this freshly re-execed supervisor;
        // ownership transfers to the `UnixListener`, whose `Drop` closes it.
        let events_listener = match events_socket_fd {
            Some(fd) => Some(unsafe { UnixListener::from_raw_fd(fd) }),
            None => bind_events_listener(&config)?,
        };

        let mut server = Server::with_system(system, unix_listener, config, executable_path)
            .map_err(HubError::CreateServer)?;

        if let Some(transfer) = protected {
            server.protected = ProtectedRuntime::import_from_upgrade(transfer, &state)
                .map_err(|error| HubError::InvalidUpgradeSnapshot(error.to_string()))?;
        }
        server.state = state;
        server.run_state = ServerState::Running;
        server.next_client_id = next_client_id;
        server.next_session_id = next_session_id;
        server.task_table.next_task_id = next_task_id;
        server.next_worker_id = next_worker_id;
        server.boot_generation = boot_generation;
        // Carried, so a reader sees an upgrade as a gap in `sequence` rather
        // than as a publisher restart.
        server.events_sequence = events_sequence;
        if let Some(since) = events_counted_since {
            server.events_counted_since = since;
        }
        server.state_save.loaded = loaded_state_file;
        server.rollbacks = RollbackLedger::restore(rollbacks).ok_or_else(|| {
            HubError::InvalidUpgradeSnapshot("two orders hold one rollback ticket".to_owned())
        })?;
        server.event_subscribers = event_subscribers.into_iter().map(Token).collect();
        server.task_table.in_flight = in_flight;
        server.pending_audit_events = pending_audit_events;

        let task_ids = tasks.keys().copied().collect::<HashSet<_>>();
        if let Some(duplicate) = queued_tasks.keys().find(|id| task_ids.contains(id)) {
            return Err(HubError::InvalidUpgradeSnapshot(format!(
                "task {duplicate} appears in both active and queued maps"
            )));
        }
        if tasks
            .values()
            .chain(queued_tasks.values())
            .any(TaskContainerSnapshot::is_stop)
        {
            return Err(HubError::InvalidUpgradeSnapshot(
                "a dispatched stop task cannot be transferred while Running".to_owned(),
            ));
        }
        let max_task_id = tasks
            .keys()
            .chain(queued_tasks.keys())
            .chain(server.task_table.in_flight.values())
            .copied()
            .max();
        if max_task_id.is_some_and(|id| next_task_id <= id) {
            return Err(HubError::InvalidUpgradeSnapshot(format!(
                "next task id {next_task_id} is not newer than live id {}",
                max_task_id.unwrap_or_default()
            )));
        }

        server.task_table.tasks = tasks
            .into_iter()
            .map(|(id, task)| task.restore(restore_timing).map(|task| (id, task)))
            .collect::<Result<_, _>>()?;
        server.task_table.queued_tasks = queued_tasks
            .into_iter()
            .map(|(id, task)| task.restore(restore_timing).map(|task| (id, task)))
            .collect::<Result<_, _>>()?;

        let mut paused_clients = Vec::with_capacity(clients.len());
        for snapshot in clients {
            let fd = snapshot.channel_fd();
            // SAFETY: descriptor ownership in this process is transferred to
            // the paused session after the all-FD uniqueness check above.
            let stream = unsafe { UnixStream::from_raw_fd(fd) };
            let mut session = ClientSession::restore_paused(
                stream,
                snapshot,
                client_initial_buffer_size,
                max_command_buffer_size,
            )?;
            session.register(server.poll.registry()).map_err(|error| {
                HubError::RegisterRestoredSession {
                    kind: "client",
                    id: session.id(),
                    error,
                }
            })?;
            paused_clients.push(session);
        }

        let mut paused_workers = Vec::with_capacity(workers.len());
        let mut exit_handles = exit_handles.into_iter();
        for snapshot in workers {
            let channel_fd = snapshot.channel_fd();
            let scm_fd = snapshot.scm_fd();
            let exit_handle = snapshot.has_exit_handle().then(|| {
                exit_handles
                    .next()
                    .expect("exit handle count was validated before restoration")
            });
            // SAFETY: both inherited descriptors passed the uniqueness check
            // and become owned by the paused wrapper until activation/drop.
            let stream = unsafe { UnixStream::from_raw_fd(channel_fd) };
            let scm_fd = unsafe { OwnedFd::from_raw_fd(scm_fd) };
            let mut session = WorkerSession::restore_paused(
                stream,
                scm_fd,
                snapshot,
                worker_initial_buffer_size,
                max_command_buffer_size,
            )?;
            session.exit_handle = exit_handle;
            session.register(server.poll.registry()).map_err(|error| {
                HubError::RegisterRestoredSession {
                    kind: "worker",
                    id: session.id(),
                    error,
                }
            })?;
            paused_workers.push(session);
        }

        let mut tokens = HashSet::new();
        let mut client_ids = HashSet::new();
        for client in &paused_clients {
            if client.token() == Token(0) || client.token() == SIGTERM_TOKEN {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "client {} uses reserved token {}",
                    client.id(),
                    client.token().0
                )));
            }
            if !tokens.insert(client.token()) || !client_ids.insert(client.id()) {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "duplicate client id or token for client {}",
                    client.id()
                )));
            }
        }
        let mut worker_ids = HashSet::new();
        for worker in &paused_workers {
            if worker.token() == Token(0) || worker.token() == SIGTERM_TOKEN {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "worker {} uses reserved token {}",
                    worker.id(),
                    worker.token().0
                )));
            }
            if !tokens.insert(worker.token()) || !worker_ids.insert(worker.id()) {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "duplicate worker id or token for worker {}",
                    worker.id()
                )));
            }
        }
        if !tokens.contains(&Token(upgrade_client_token)) {
            return Err(HubError::InvalidUpgradeSnapshot(format!(
                "upgrade client token {upgrade_client_token} is not live"
            )));
        }
        if next_session_id == 0
            || next_session_id == SIGTERM_TOKEN.0
            || next_client_id == ClientId::MAX
            || next_worker_id == WorkerId::MAX
            || next_task_id == TaskId::MAX
            || paused_clients
                .iter()
                .map(PausedClientSession::id)
                .max()
                .is_some_and(|id| next_client_id <= id)
            || paused_workers
                .iter()
                .map(PausedWorkerSession::id)
                .max()
                .is_some_and(|id| next_worker_id <= id)
            || tokens
                .iter()
                .map(|token| token.0)
                .max()
                .is_some_and(|token| next_session_id <= token || next_session_id == SIGTERM_TOKEN.0)
        {
            return Err(HubError::InvalidUpgradeSnapshot(
                "one or more next-id counters collide with restored state".to_owned(),
            ));
        }

        let wire_tick_hints = paused_clients
            .iter()
            .filter(|session| session.requires_post_commit_tick())
            .count()
            + paused_workers
                .iter()
                .filter(|session| session.requires_post_commit_tick())
                .count();
        debug!(
            "restored {} sessions; {} carried a post-commit tick hint",
            paused_clients.len() + paused_workers.len(),
            wire_tick_hints
        );
        // Schedule one unconditional post-COMMIT tick for every restored
        // session. This is derived from the actual restored graph rather than
        // trusting a wire boolean, and it covers userspace-only frames that
        // kernel readiness cannot rediscover after mio registration.
        let restored_session_ticks = paused_clients
            .iter()
            .map(PausedClientSession::token)
            .chain(paused_workers.iter().map(PausedWorkerSession::token))
            .collect();
        let restored_worker_tokens = paused_workers
            .iter()
            .map(PausedWorkerSession::token)
            .collect();

        Ok(PausedCommandHub {
            server,
            clients: paused_clients,
            workers: paused_workers,
            command_socket_path,
            events_listener,
            events_socket_path,
            restored_session_ticks,
            restored_worker_tokens,
            sigterm_receiver: None,
        })
    }

    /// [`Self::prepare_with_system`] on the kernel.
    #[cfg(test)]
    pub(crate) fn prepare_from_upgrade_data(
        upgrade_data: UpgradeData,
        protected: Option<ProtectedTransfer>,
        exit_handles: Vec<OwnedFd>,
    ) -> Result<PausedCommandHub, HubError> {
        Self::prepare_with_system(
            Rc::new(Kernel::default()),
            upgrade_data,
            protected,
            exit_handles,
        )
    }

    /// contains the main event loop
    /// - accept clients
    /// - receive requests from clients and responses from workers
    /// - dispatch these message to the [Server]
    /// - manage timeouts of tasks
    ///
    /// Returns `true` when the loop exited because `upgrade_main`
    /// flipped `Server.upgrading` (binary hand-off to a forked child
    /// master), `false` on a regular graceful shutdown
    /// (`SoftStop` / `HardStop`). The bin entry-point uses the
    /// distinction to decide whether to emit `STOPPING=1` to systemd.
    pub fn run(&mut self) -> bool {
        debug!("running the command hub: {:?}", self);
        loop {
            if let ControlFlow::Break(upgrading) = self.turn() {
                METRICS.with(|metrics| metrics.borrow_mut().send_and_flush_last());
                return upgrading;
            }
        }
    }

    /// One turn of the event loop: end the tasks that are over, wait once
    /// through [`System::wait`], then serve what is ready. `Break` when the
    /// loop is over, with what [`Self::run`] returns.
    pub fn turn(&mut self) -> ControlFlow<bool> {
        let now = self.now();

        self.finish_ready_tasks(now);
        let run_state = self.run_state;
        let forward_finished = self.advance_listener_forwards();
        // The completion of a task raises its audit event here, outside
        // any request handler (`GatheringTask::on_finish` runs only from
        // this sweep): serve the subscribers now, since no later client
        // request is owed.
        self.flush_pending_audit_events();
        self.announce_cold_ready();
        self.server.rebalance_worker_affinity();

        // Confirm exit of stopped workers via child wait status or a
        // transferred pidfd. The collector also waits for tasks and
        // response routes to release a session before removing it.
        let waiting_for_exit = self.server.observe_unconfirmed_stopped_workers();
        self.collect_unreferenced_restored_stopped_workers();

        let mut poll_timeout = self.next_poll_timeout(now);
        if let Some(wait) = self.server.save_state_when_due(now) {
            poll_timeout = Some(poll_timeout.map_or(wait, |timeout| timeout.min(wait)));
        }
        // No event tells that a metric that changed again within a second of its
        // last sending is due.
        if METRICS.with(|metrics| metrics.borrow_mut().send_and_flush()) {
            poll_timeout = Some(poll_timeout.map_or(METRICS_SEND_INTERVAL, |timeout| {
                timeout.min(METRICS_SEND_INTERVAL)
            }));
        }
        // Process exit does not raise a mio event. Check again soon
        // while a wait status or pidfd readiness is pending.
        if waiting_for_exit {
            poll_timeout = Some(poll_timeout.map_or(REAP_POLL_INTERVAL, |timeout| {
                timeout.min(REAP_POLL_INTERVAL)
            }));
        }

        if !self.unaccepted.is_empty() {
            poll_timeout = Some(poll_timeout.map_or(ACCEPT_RETRY_INTERVAL, |timeout| {
                timeout.min(ACCEPT_RETRY_INTERVAL)
            }));
        }

        if self.run_state == ServerState::Stopping {
            debug_assert!(self.server.listener_handoff_replacements.is_empty());
            debug_assert!(self.server.pending_stop.is_none());
            // The flush of a client that holds unflushed responses ends at a
            // deadline dated when this loop first sees `Stopping`: a peer
            // that stopped reading with a full socket buffer raises no
            // event and no retry, and the workers are gone, so nothing
            // else would end the wait before the service manager does.
            // Event readers are owed nothing — no request of theirs is in
            // flight and no reply is pending — so they must not extend the
            // drain. Dropped on the first `Stopping` pass; they see EOF
            // and reconnect to whatever main comes next.
            if !self.event_readers.is_empty() {
                let dropped: u64 = self.event_readers.values().map(EventSession::dropped).sum();
                info!(
                    "stopping: closing {} events reader(s), {} event(s) dropped in total",
                    self.event_readers.len(),
                    dropped
                );
                for mut reader in std::mem::take(&mut self.event_readers).into_values() {
                    let _ = self.server.poll.registry().deregister(&mut reader.channel);
                }
                gauge!(names::events_socket::READERS, 0);
            }

            let flush_deadline = *self.stopping_flush_deadline.get_or_insert_with(|| {
                now + Duration::from_secs(u64::from(self.server.config.worker_timeout.max(1)))
            });
            let flush_expired = now >= flush_deadline;
            if flush_expired {
                let stuck = self
                    .clients
                    .values()
                    .filter(|s| s.has_unflushed_responses())
                    .count();
                if stuck > 0 {
                    warn!(
                        "stopping: closing {} client(s) still holding unflushed responses \
                             after the flush deadline",
                        stuck
                    );
                }
            }
            // Close idle clients and all remaining clients at the deadline.
            self.clients
                .retain(|_, s| !flush_expired && s.has_unflushed_responses());
            // when all ClientSession are closed, the CommandServer stops
            if self.clients.is_empty() {
                self.server.save_state_before_exit();
                return ControlFlow::Break(self.server.upgrading);
            }
            // Nothing wakes the loop for a stuck client: wake it when the
            // flush deadline passes.
            let remaining = flush_deadline.saturating_duration_since(now);
            poll_timeout = Some(poll_timeout.map_or(remaining, |timeout| timeout.min(remaining)));
        }

        let mut tick_tokens = std::mem::take(&mut self.restored_session_ticks);
        tick_tokens.extend(
            self.clients
                .iter()
                .filter_map(|(token, session)| session.wants_to_tick().then_some(*token)),
        );
        // Not optional: mio reports once that a socket has room again. A reader
        // that fell behind and then catches up gets the rest of its backlog
        // from this sweep.
        tick_tokens.extend(
            self.event_readers
                .iter()
                .filter_map(|(token, reader)| reader.wants_to_tick().then_some(*token)),
        );
        // A worker can be fenced with the end of its channel already reported,
        // and mio does not report it twice: the orders that this worker still
        // owes an answer to fail only once its close is handled.
        tick_tokens.extend(self.workers.iter().filter_map(|(token, session)| {
            let channel_open = Server::command_channel_open(session);
            let has_working_shutdown_channel =
                self.server.shutdown_replacement(session.id).is_some() && channel_open;
            let owes_its_close = !channel_open && !session.channel_close_handled;
            ((session.run_state != RunState::Stopped
                || has_working_shutdown_channel
                || owes_its_close)
                && !self.server.listener_forwards.contains_key(token)
                && wants_to_tick(&session.channel))
            .then_some(*token)
        }));
        let sessions_to_tick = tick_tokens
            .into_iter()
            .map(|token| (token, Ready::EMPTY))
            .collect::<Vec<_>>();

        let (workers_to_spawn, spawn_retry_wait) = self.paced_workers_to_spawn(now);
        // The delay after a failed launch holds the spawn back, and with it
        // the zero timeout below: wake up when it ends, since no event
        // announces that.
        if let Some(wait) = spawn_retry_wait {
            poll_timeout = Some(poll_timeout.map_or(wait, |timeout| timeout.min(wait)));
        }

        // if we have sessions to tick, workers to spawn or tasks to end, we don't want to block on poll
        if !sessions_to_tick.is_empty()
            || workers_to_spawn > 0
            || forward_finished
            || self.server.task_table.has_finished_task()
        {
            poll_timeout = Some(Duration::default());
        }

        trace!("Tasks: count={}", self.server.task_table.tasks.len());
        trace!("Sessions to tick: {:?}", sessions_to_tick);
        trace!("Polling timeout: {:?}", poll_timeout);
        let server = &mut self.server;
        let events = match server.system.wait(&mut server.poll, poll_timeout) {
            Ok(events) => events,
            // a signal, `SIGTERM` included, interrupts the wait
            Err(error) if error.kind() == ErrorKind::Interrupted => Vec::new(),
            Err(error) => {
                error!("Error while polling: {:?}", error);
                Vec::new()
            }
        };

        self.automatic_worker_spawn(workers_to_spawn);

        let unaccepted: Vec<_> = self
            .unaccepted
            .iter()
            .map(|token| (*token, Ready::READABLE))
            .collect();
        for (token, ready) in unaccepted.into_iter().chain(sessions_to_tick).chain(events) {
            match token {
                Token(0) => {
                    if run_state == ServerState::Stopping {
                        // do not accept new clients when stopping
                        continue;
                    }
                    if ready.is_readable() {
                        for stream in self.accept_all(token, "command") {
                            self.register_client(stream);
                        }
                    }
                }
                EVENTS_LISTENER_TOKEN => {
                    if run_state == ServerState::Stopping {
                        continue;
                    }
                    if ready.is_readable() {
                        for stream in self.accept_all(token, "events") {
                            self.register_event_reader(stream);
                        }
                    }
                }
                SIGTERM_TOKEN => self.on_sigterm(),
                token => {
                    trace!("{:?} is ready: {:?}", token, ready);
                    let mut upgrade_requested = false;
                    let mut handled_request = false;
                    if let Some((server, client)) = self.get_client_mut(&token) {
                        client.update_readiness(ready);
                        match client.ready() {
                            ClientResult::NothingToDo => {}
                            ClientResult::NewRequest(request) => {
                                debug!("Received new request: {:?}", request);
                                handled_request = true;
                                upgrade_requested = server.handle_client_request(client, request)
                                    == ClientRequestOutcome::UpgradeMain;
                            }
                            ClientResult::CloseSession => {
                                info!("Closing client {}", client.id);
                                debug!("closing client {:?}", client);
                                self.event_subscribers.remove(&token);
                                self.clients.remove(&token);
                                if let Some(stop) = self.server.pending_stop.as_mut() {
                                    stop.clients.remove(&token);
                                }
                            }
                        }
                    } else if let Some(worker) = self.server.workers.get_mut(&token) {
                        if run_state == ServerState::Stopping {
                            // do not read responses from workers when stopping
                            continue;
                        }
                        worker.update_readiness(ready);
                        if self.server.listener_forwards.contains_key(&token) {
                            // Save the readiness edge while the FIFO is parked.
                            continue;
                        }
                        let worker_id = worker.id;
                        let result = worker.ready();
                        let channel_closed = !Server::command_channel_open(worker);
                        match result {
                            WorkerResult::NothingToDo => {}
                            WorkerResult::NewResponses(responses) => {
                                for response in responses {
                                    self.handle_worker_response(worker_id, response);
                                }
                                // Process EOF before a task sweep can act on an
                                // activation reply drained in the same event.
                                if channel_closed
                                    && (self.server.shutdown_replacement(worker_id).is_some()
                                        || self
                                            .server
                                            .replacement_needs_exit_on_channel_close(worker_id))
                                {
                                    self.on_worker_channel_closed(&token, worker_id);
                                }
                            }
                            WorkerResult::CloseSession => {
                                self.on_worker_channel_closed(&token, worker_id);
                            }
                        }
                    } else if self.event_readers.contains_key(&token) {
                        // After the client and worker branches on purpose:
                        // the control plane's hot paths must not pay a
                        // lookup for a socket that is usually empty.
                        self.drive_event_reader(token, ready);
                    } else if let Some(forward) = self
                        .server
                        .listener_forwards
                        .values_mut()
                        .find(|forward| forward.scm_token == token)
                    {
                        // A peer close also wakes sendmsg to report its error.
                        forward.writable = true;
                    }
                    if upgrade_requested {
                        upgrade_main(self, token);
                        if self.server.upgrading {
                            return ControlFlow::Break(true);
                        }
                    } else if handled_request {
                        self.flush_pending_audit_events();
                    }
                }
            }
        }

        ControlFlow::Continue(())
    }

    /// Accept every client that waits on the listening socket of `token`. One that stays
    /// there, because the process has no descriptor left for example, is noted in
    /// [`Self::unaccepted`].
    fn accept_all(&mut self, token: Token, name: &str) -> Vec<UnixStream> {
        let listener = if token == EVENTS_LISTENER_TOKEN {
            self.events_listener.as_ref()
        } else {
            Some(&self.server.unix_listener)
        };
        let mut accepted = Vec::new();
        let Some(listener) = listener else {
            return accepted;
        };
        loop {
            match listener.accept() {
                Ok((stream, _addr)) => accepted.push(stream),
                Err(error) => match error.kind() {
                    ErrorKind::WouldBlock => {
                        self.unaccepted.remove(&token);
                        break;
                    }
                    ErrorKind::Interrupted | ErrorKind::ConnectionAborted => {}
                    _ => {
                        // Said once, and not at each turn that tries again.
                        if self.unaccepted.insert(token) {
                            warn!(
                                "Could not accept a client on the {} socket, trying again: {}",
                                name, error
                            );
                        }
                        break;
                    }
                },
            }
        }
        accepted
    }

    /// How long the event loop may block in `poll` before a task deadline
    /// must be revisited: until the EARLIEST outstanding deadline
    /// (`TaskTable::next_deadline`), `None` when no task has one.
    fn next_poll_timeout(&self, now: Instant) -> Option<Duration> {
        self.server
            .task_table
            .next_deadline()
            .into_iter()
            .chain(self.server.listener_forwards.values().map(|forward| {
                if forward.writable {
                    now
                } else {
                    forward.deadline
                }
            }))
            .min()
            .map(|deadline| deadline.saturating_duration_since(now))
    }

    pub(crate) fn handle_worker_response(&mut self, worker_id: WorkerId, response: WorkerResponse) {
        // transmit backend events to subscribing clients
        if let Some(ResponseContent {
            content_type: Some(ContentType::Event(event)),
        }) = response.content
        {
            // Worker-local METRIC_DETAIL_CHANGED transitions (lease tick
            // expiry, worker arm apply/clear) are emitted by the worker
            // via the same `Event` channel that carries backend health
            // signals; the master folds them into the audit log here
            // alongside operator-initiated transitions audited from
            // `requests.rs::worker_request`. Without this, the worker's
            // polled janitor expiring a lease would leave no audit
            // trail, masking implicit cardinality changes from SOC tools.
            if event.kind == EventKind::MetricDetailChanged as i32
                && let Some(transition) = event.metric_detail.as_ref()
            {
                crate::command::requests::audit_worker_metric_detail_transition(
                    &mut self.server,
                    worker_id,
                    transition,
                );
            }
            for client_token in &self.server.event_subscribers {
                if let Some(client) = self.clients.get_mut(client_token) {
                    client.return_processing_with_content(
                        format!("{worker_id}"),
                        ContentType::Event(event.clone()).into(),
                    );
                }
            }
            // The dedicated socket gets the backend-health subset only, as a
            // richer `BackendEvent`. The `SubscribeEvents` fan-out above is
            // untouched and still carries the plain `Event`.
            self.publish_backend_event(worker_id, &event);
            return;
        }

        // Before the route: the answer can come after the end of the task that waited for
        // it, and nothing may be sent to this worker from now on.
        let mut workers = self.server.workers.values_mut();
        if let Some(worker) = workers.find(|worker| worker.id == worker_id) {
            worker.heed_stop_answer(&response);
        }
        recover_listeners(&mut self.server, worker_id);
        let task_id = match self.server.task_table.route(worker_id, &response.id) {
            Route::Task(task_id) => task_id,
            Route::Unknown => {
                // this will appear on startup, when requesting status. It is inconsequential.
                warn!("Got a response for an unknown task: {}", response);
                return;
            }
            Route::OtherWorker => {
                warn!(
                    "Ignoring response for route {} from unexpected worker {}",
                    response.id, worker_id
                );
                return;
            }
        };

        // The task is taken OUT of the table because `on_message` needs
        // `&mut self.server`, which the table is part of; it is put back
        // verbatim below.
        let Some(mut task) = self.server.task_table.take(task_id) else {
            warn!("Got a response for an unknown task");
            return;
        };

        // sozu#1313: a TERMINAL answer retires its in-flight entry right away.
        // `Processing` is not terminal: the real answer is still owed.
        // `handle_finishing_task` stays the safety net for entries nobody ever
        // answered.
        let terminal = matches!(
            ResponseStatus::try_from(response.status),
            Ok(ResponseStatus::Ok | ResponseStatus::Failure)
        );
        if terminal {
            self.server.task_table.retire_route(&response.id);
        }

        let job = &mut task.container.job;
        let client = &mut job
            .client_token()
            .and_then(|token| self.clients.get_mut(&token));
        job.get_gatherer()
            .on_message(&mut self.server, client, worker_id, response);
        self.server.task_table.put_back(task);
    }

    fn handle_finishing_task(&mut self, task_id: TaskId, mut task: TaskContainer, timed_out: bool) {
        debug!(
            "Task {}: {:?}",
            if timed_out { "timeout" } else { "finish" },
            task
        );
        if timed_out {
            let gatherer = task.job.get_gatherer();
            self.server.task_table.workers_silent(task_id, gatherer);
        }
        let client = &mut task
            .job
            .client_token()
            .and_then(|token| self.clients.get_mut(&token));
        // Forward the real `timed_out` the two call sites pass (has_finished →
        // false, timeout expiry → true). A previous hard-coded `false` made
        // `timed_out` always false in every `on_finish`: it left the audit
        // `FanoutStatus::Timeout`/`result` branches unreachable (a timed-out
        // command reported success) and neutralised `WorkerTask`'s rollback
        // decision, which reads this flag (sozu#1301, sozu#1314 — a panicking
        // worker never answers, so the timeout path is the ONLY way its
        // rejection is ever observed). Pinned by
        // `handle_finishing_task_forwards_timed_out_flag`.
        task.job.on_finish(&mut self.server, client, timed_out);
        self.server.task_table.retire_routes_of(task_id);
    }
}

#[derive(thiserror::Error, Debug)]
pub enum ServerError {
    #[error("Could not create Poll with MIO: {0:?}")]
    CreatePoll(IoError),
    #[error("could not set up the SIGTERM self-pipe: {0}")]
    SigtermPipe(IoError),
    #[error("could not install the SIGTERM handler: {0}")]
    SigtermHandler(nix::Error),
    #[error("Could not register channel in MIO registry: {0:?}")]
    RegisterChannel(IoError),
    #[error("Could not fork the main into a new worker: {0}")]
    ForkMain(WorkerError),
    #[error("Did not find worker. This should NOT happen.")]
    WorkerNotFound,
    #[error("could not enable cloexec: {0}")]
    EnableCloexec(UtilError),
    #[error("could not disable cloexec: {0}")]
    DisableCloexec(UtilError),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ServerState {
    Running,
    WorkersStopping,
    Stopping,
}

/// One shutdown attempt owns requests and failure evidence across escalation.
pub(super) struct PendingStop {
    pub(super) task_id: TaskId,
    pub(super) hard: bool,
    pub(super) clients: BTreeMap<Token, usize>,
    /// Failed worker stops retain their exit evidence until the shared attempt
    /// settles, even if the soft stop task is superseded.
    pub(super) failed_workers: BTreeSet<WorkerId>,
    pub(super) forced_exits: BTreeSet<WorkerId>,
    pub(super) superseded: Option<TaskId>,
    pub(super) outcome: Option<StopOutcome>,
}

pub(super) struct StopOutcome {
    pub(super) stop_main: bool,
    pub(super) result: Result<String, String>,
}

/// Manages workers
/// Functions as an executer for tasks that have two steps:
/// - scatter to workers
/// - gather worker responses
/// - trigger a finishing function when all responses are gathered
pub struct Server {
    pub config: Config,
    /// Sōzu clients that subscribed to events
    pub event_subscribers: BTreeSet<Token>,
    /// How many backend transitions the events socket told, or had nobody to
    /// tell to. Stamped into every `BackendEvent`, so that a reader finds out how
    /// many it missed.
    pub(super) events_sequence: u64,
    /// When that count began, in milliseconds since the unix epoch, so that a
    /// reader tells a restart from a gap once the new count is past the old one.
    events_counted_since: u64,
    /// path to the executable binary of Sōzu (for upgrading)
    pub executable_path: String,
    /// gives the time, waits for the sockets, starts and ends the other
    /// processes
    pub(super) system: Rc<dyn System>,
    /// keep track of the tasks, and of the answers the workers owe them
    task_table: TaskTable,
    next_client_id: ClientId,
    next_session_id: SessionId,
    next_worker_id: WorkerId,
    /// audit events emitted by the main process for control-plane mutations,
    /// drained by the [CommandHub] after each request and after each task
    /// sweep, and fanned out to the subscribed clients (same channel as
    /// worker-emitted backend events).
    pub pending_audit_events: VecDeque<Event>,
    /// Dedicated file handle for the control-plane audit log, opened once
    /// at boot if `Config::audit_logs_target` is set. Every audit line is
    /// appended here in addition to the standard `info!` sink. `RefCell`
    /// because the event loop is single-threaded and `audit_emit` borrows
    /// `&Server` only, not `&mut Server`, for the whole `Event` fan-out.
    /// `None` when no dedicated sink is configured (fallback to `log_target`).
    pub audit_log_writer: Option<RefCell<File>>,
    /// Dedicated JSON-structured audit sink. Same lifecycle as
    /// `audit_log_writer`, but writes one JSON object per line so SIEM
    /// pipelines (Wazuh, Elastic, Loki) can ingest without bespoke parser
    /// code. `None` when `Config::audit_logs_json_target` is unset.
    pub audit_log_json_writer: Option<RefCell<File>>,
    /// Boot-generation counter, incremented each time the main process
    /// re-execs via `MAIN_UPGRADED`. Stamped into every audit line so
    /// SOC tooling can disambiguate post-upgrade sessions from pre-upgrade
    /// ones — `(boot_generation, session_ulid)` is the durable correlation
    /// pair across PID reuse. Persisted across upgrades via [`UpgradeData`];
    /// resets only on full process restart (not re-exec).
    pub boot_generation: u32,
    /// the MIO structure that registers sockets and polls them all
    poll: Poll,
    listener_forwards: BTreeMap<Token, ListenerForward>,
    /// contains all business logic of Sōzu (frontends, backends, routing, etc.)
    pub state: ConfigState,
    /// used to shut down gracefully
    pub run_state: ServerState,
    /// Shutdown is local to this main and is never handed over by an upgrade.
    pub(super) pending_stop: Option<PendingStop>,
    /// `true` when the run_state transitioned through `upgrade_main`
    /// (binary hand-off to a forked child master) instead of a
    /// graceful `SoftStop` / `HardStop`. The bin entry-point reads
    /// this after `command_hub.run()` returns to decide whether to
    /// emit `STOPPING=1` to systemd: on the upgrade path we already
    /// sent `RELOADING=1` and the new master will signal its own
    /// `READY=1`, so an old-master `STOPPING=1` would race the new
    /// master's `MAINPID=` notify.
    pub upgrading: bool,
    /// the UNIX socket on which to receive clients
    unix_listener: UnixListener,
    /// the Sōzu processes running parallel to the main process.
    /// The workers perform the whole business of proxying and must be
    /// synchronized at all times.
    /// In the order of their registration, so every pass over them, the fan-out
    /// of an order included, is the same from one run to the next.
    pub workers: BTreeMap<Token, WorkerSession>,
    /// Inherited sessions cannot be signalled or reaped by their historical PID.
    restored_worker_tokens: HashSet<Token>,
    /// Protected health-check values and the change in flight per cluster. Not
    /// part of `state`, of any task snapshot or of the upgrade data.
    pub(crate) protected: super::protected::ProtectedRuntime,
    /// Workers (cold start, automatic restart, `upgrade --worker`) with no
    /// protected value to receive, whose readiness task is still pending. They
    /// are `NotAnswering`, yet admitted to untargeted fan-out: their headerless
    /// `Status` is queued on the ordered worker channel ahead of every order
    /// scattered after it, the static configuration and the saved state of a
    /// cold start included. Empty once every readiness task has concluded;
    /// never part of a snapshot, since a pending readiness task refuses one.
    startup_workers: HashSet<WorkerId>,
    /// The changes committed to `state` that no worker has answered yet, per
    /// object, so a revert of an unacknowledged order never runs ahead of a
    /// newer order on the same object (`crates/bin/src/command/rollback.rs`). The
    /// upgrade of the main process hands it over with the tasks
    /// (`RollbackLedger::snapshot`).
    pub(crate) rollbacks: RollbackLedger,
    /// Which requests that `command_allowed_uids` refuses write a line of the
    /// audit trail (`crates/bin/src/command/refusals.rs`). Not part of a
    /// snapshot.
    pub(crate) refusals: RefusalLedger,
    /// Workers an `upgrade --worker` is in flight for, as the last task sweep
    /// ([`CommandHub::finish_ready_tasks`]) found them: a sweep takes the
    /// tasks out of the table while it ends some of them, so their callbacks
    /// cannot look for an upgrade there. Derived, never
    /// maintained: each sweep replaces it with what the live tasks name
    /// ([`GatheringTask::upgrading_worker_id`]), so no way for a task to end
    /// can leave a worker marked, and a main process that took over a handoff
    /// has it after its first sweep. Read through
    /// [`Self::worker_upgrade_in_flight`], which adds the tasks queued since.
    /// Never part of a snapshot.
    upgrading_workers: HashSet<WorkerId>,
    /// `handle_process_affinity`: the live workers, `(id, pid)` sorted by id,
    /// that [`Self::rebalance_worker_affinity`] last pinned. Never part of a
    /// snapshot: a main started by an upgrade pins its workers on its first
    /// pass.
    affinity_pinned_for: Vec<(WorkerId, pid_t)>,
    /// The workers that hand their listening sockets over in several messages, as
    /// `CommandHub::finish_ready_tasks` finds them in the live tasks before and after a
    /// sweep. The tasks queued since, and an unresolved rollback, are looked at when an
    /// order comes. Never part of a snapshot, which such a task refuses.
    listener_handoffs: HashSet<WorkerId>,
    /// What these workers have to undo on their listeners once they are done
    /// (`requests::undo_what_waited`), oldest first. Never part of a snapshot either.
    pub(crate) held_undos: Vec<Unwind>,
    /// Replacement awaiting readiness, activation ACK or confirmed
    /// exit, by source worker ID. Retains the replacement even after the source
    /// and the fencing task are collected. During shutdown the stop task owns
    /// exit reconciliation. Never part of an upgrade snapshot.
    pub(crate) listener_handoff_replacements: BTreeMap<WorkerId, ListenerHandoffReplacement>,
    /// Workers being given the confirmed protected health check values
    /// (`protected::begin_worker_bootstrap`), and those whose fence did not
    /// prove their process gone. A worker listed here accepts the exact
    /// pre-run handshake only, so every mutating command waits until it is
    /// `Running` or its process is proven stopped. Removed only by a
    /// successful `NotAnswering` -> `Running` promotion
    /// ([`Self::mark_worker_ready`]) or by a proven termination
    /// ([`Self::release_worker_fences`]): a `Stopped` routing state, an unconfirmed
    /// kill or the end of the bootstrap task leave it held, and a main upgrade
    /// is refused while it is not empty. Never part of a snapshot.
    pub(crate) bootstrapping_workers: HashSet<WorkerId>,
    /// When automatic restart may launch a worker again after a launch failed
    /// ([`Self::automatic_worker_spawn_with`]) or a worker ended before it was
    /// ready ([`Self::pace_failed_start`]); cleared by the next launch that
    /// succeeds, and by a worker that is ready. Past its instant it holds nothing
    /// back. Never part of a snapshot: a new main process starts without a delay.
    spawn_retry_at: Option<Instant>,
    /// How many pauses in a row followed a worker that was not ready when it ended:
    /// each one is longer. Never part of a snapshot either.
    failed_starts: u32,
    /// The last worker that did not become ready, and what it answered
    /// ([`Self::note_start_refusal`]). Never part of a snapshot either.
    start_refusal: Option<(WorkerId, String)>,
    /// The changes that `automatic_state_save` still has to write
    /// (`crates/bin/src/command/state_save.rs`).
    pub(super) state_save: StateSave,
}

/// What a main process still has to see through ([`Server::unsettled`]): the
/// default value when it has nothing to do before the next request.
#[allow(dead_code)]
#[derive(Debug, Default, PartialEq)]
pub struct Unsettled {
    /// The kind of each task that is not over.
    pub tasks: BTreeMap<TaskId, &'static str>,
    /// The orders sent to a worker that has not answered them.
    pub unanswered: BTreeSet<RequestId>,
    /// How many orders may still be undone, or hold back the undo of another.
    pub undecided_orders: usize,
    /// How many undos wait for a worker that hands its listening sockets over.
    pub held_undos: usize,
    /// The workers that have not said that they are ready.
    pub unready_workers: BTreeSet<WorkerId>,
    /// The workers that stopped, without a proof that their process has exited.
    pub unproven_exits: BTreeSet<WorkerId>,
    /// The workers whose last upgrade failed before the main process knew where
    /// their listening sockets are, or whether the replacement still runs. Another
    /// upgrade of the same worker finds out.
    pub upgrades_to_retry: BTreeSet<WorkerId>,
    /// Those of them that may listen on nothing, and are asked to listen again as
    /// soon as they answer.
    pub deaf_workers: BTreeSet<WorkerId>,
    /// Among `upgrades_to_retry`, the workers whose replacement may still run, with this replacement.
    pub unfenced_replacements: BTreeMap<WorkerId, WorkerId>,
    /// The orders that change a listener are turned away: a worker hands its listening
    /// sockets over in several messages, or a replacement may still hold them.
    pub holds_listener_set: bool,
    pub is_stopping: bool,
    /// The file of `automatic_state_save` does not hold the last changes.
    pub state_to_save: bool,
}

impl Server {
    fn new(
        unix_listener: UnixListener,
        config: Config,
        executable_path: String,
    ) -> Result<Self, ServerError> {
        Self::with_system(
            Rc::new(Kernel::default()),
            unix_listener,
            config,
            executable_path,
        )
    }

    fn with_system(
        system: Rc<dyn System>,
        mut unix_listener: UnixListener,
        config: Config,
        executable_path: String,
    ) -> Result<Self, ServerError> {
        let poll = mio::Poll::new().map_err(ServerError::CreatePoll)?;
        poll.registry()
            .register(
                &mut unix_listener,
                Token(0),
                Interest::READABLE | Interest::WRITABLE,
            )
            .map_err(ServerError::RegisterChannel)?;

        let audit_log_writer = match config.audit_logs_target.as_deref() {
            Some(path) => match open_audit_log_file(path) {
                Ok(file) => Some(RefCell::new(file)),
                Err(err) => {
                    error!(
                        "Could not open audit log file {:?}: {}. Audit lines will be routed only through the standard logger.",
                        path, err
                    );
                    None
                }
            },
            None => None,
        };
        let audit_log_json_writer = match config.audit_logs_json_target.as_deref() {
            Some(path) => match open_audit_log_file(path) {
                Ok(file) => Some(RefCell::new(file)),
                Err(err) => {
                    error!(
                        "Could not open audit JSON log file {:?}: {}. JSON audit sink disabled.",
                        path, err
                    );
                    None
                }
            },
            None => None,
        };

        Ok(Self {
            config,
            event_subscribers: BTreeSet::new(),
            events_sequence: 0,
            events_counted_since: unix_millis(),
            executable_path,
            system,
            task_table: TaskTable::default(),
            next_client_id: 0,
            next_session_id: 1, // 0 is reserved for the UnixListener
            next_worker_id: 0,
            pending_audit_events: VecDeque::new(),
            audit_log_writer,
            audit_log_json_writer,
            boot_generation: 0,
            poll,
            listener_forwards: BTreeMap::new(),
            state: ConfigState::new(),
            run_state: ServerState::Running,
            pending_stop: None,
            upgrading: false,
            unix_listener,
            workers: BTreeMap::new(),
            restored_worker_tokens: HashSet::new(),
            protected: Default::default(),
            rollbacks: RollbackLedger::default(),
            refusals: RefusalLedger::default(),
            startup_workers: HashSet::new(),
            upgrading_workers: HashSet::new(),
            affinity_pinned_for: Vec::new(),
            listener_handoffs: HashSet::new(),
            held_undos: Vec::new(),
            listener_handoff_replacements: BTreeMap::new(),
            bootstrapping_workers: HashSet::new(),
            spawn_retry_at: None,
            failed_starts: 0,
            start_refusal: None,
            state_save: StateSave::default(),
        })
    }

    /// The current time, from the clock of the main process.
    pub(crate) fn now(&self) -> Instant {
        self.system.now()
    }

    /// What the main process still has to see through.
    ///
    /// The simulator asks (`crates/testing/sim/tests/main_process_simulation.rs`).
    /// The binary compiles this module as its own, where nobody does.
    #[allow(dead_code)]
    pub fn unsettled(&self) -> Unsettled {
        let sources_in_doubt = self
            .workers
            .values()
            .filter(|worker| worker.is_active() && worker.listener_handoff_recovery.is_some())
            .map(|worker| worker.id);
        let unfenced_replacements: BTreeMap<_, _> = self
            .listener_handoff_replacements
            .iter()
            .filter(|(worker_id, _)| !self.worker_upgrade_in_flight(**worker_id))
            .map(|(worker_id, replacement)| (*worker_id, replacement.worker_id))
            .collect();
        let deaf_workers = self
            .workers
            .values()
            .filter(|worker| worker.may_be_deaf() && !self.worker_upgrade_in_flight(worker.id))
            .map(|worker| worker.id)
            .collect();
        Unsettled {
            tasks: self
                .task_table
                .tasks
                .iter()
                .chain(&self.task_table.queued_tasks)
                .map(|(task_id, task)| (*task_id, task.job.kind()))
                .collect(),
            unanswered: self.task_table.in_flight.keys().cloned().collect(),
            undecided_orders: self.rollbacks.live_tickets(),
            held_undos: self.held_undos.len(),
            unready_workers: self
                .startup_workers
                .union(&self.bootstrapping_workers)
                .copied()
                .collect(),
            unproven_exits: self
                .unresolved_stopped_workers()
                .map(|worker| worker.id)
                .collect(),
            upgrades_to_retry: sources_in_doubt
                .filter(|worker_id| !self.worker_upgrade_in_flight(*worker_id))
                .chain(unfenced_replacements.keys().copied())
                .collect(),
            unfenced_replacements,
            deaf_workers,
            holds_listener_set: self.listener_handoff_holds_listener_set(),
            is_stopping: self.pending_stop.is_some(),
            state_to_save: self.state_save.is_pending(),
        }
    }

    /// Append a fully rendered audit line to the dedicated sink if one is
    /// configured. Best-effort: failures are logged but never propagated —
    /// the audit trail degrades gracefully to the standard logger instead
    /// of failing the mutation.
    pub fn append_audit_line(&self, line: &str) {
        let Some(writer) = self.audit_log_writer.as_ref() else {
            return;
        };
        let mut writer = writer.borrow_mut();
        if let Err(err) = writeln!(writer, "{line}") {
            error!("Could not append to audit log file: {}", err);
        }
    }

    /// Append a JSON-encoded audit record to the dedicated JSON sink, if
    /// one is configured. One line per record so SIEM parsers can stream
    /// `tail -F`. Same best-effort behaviour as [`Self::append_audit_line`].
    pub fn append_audit_json(&self, json: &str) {
        let Some(writer) = self.audit_log_json_writer.as_ref() else {
            return;
        };
        let mut writer = writer.borrow_mut();
        if let Err(err) = writeln!(writer, "{json}") {
            error!("Could not append to audit JSON file: {}", err);
        }
    }
}

/// The rights that an audit log file can have.
const AUDIT_FILE_MODE: u32 = 0o640;

/// Leave only certificates in the chains of the state of the main process that this one
/// replaces. An older release kept a private key found there, showed it, saved it, and
/// its workers sent it to the clients. The workers that replace them start from this state.
fn keep_certificates_of(state: &mut ConfigState) {
    for (place, ignored) in state.keep_certificates() {
        warn!("{} of the previous main process: {}", place, ignored);
    }
}

/// What the clock of the host says, in milliseconds since the unix epoch.
fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}

/// Open the dedicated audit log file with `O_APPEND | O_CREAT` semantics
/// and owner/group-only mode `0o640`. Group-readable lets an `audit` group
/// tail the file via ACL without granting full write access. The file is
/// never truncated on open — every sozu restart continues the same audit
/// stream (use logrotate to manage size).
///
/// PCI-DSS 10.5 hardening notes:
/// 1. `OpenOptions::mode(0o640)` is honoured by Linux only when the file is
///    *created* by this open. Pre-existing files keep their previous mode.
///    We therefore take the rights beyond `0o640` away after open so an
///    existing `chmod 0644` from a sloppy install or a non-mode-preserving
///    logrotate is corrected at boot. No right is ever added: an operator
///    who created the file `0o600` keeps its group out.
/// 2. `create_dir_all` runs under the inherited worker umask (default
///    `0o022` → directory `0o755`), which leaves the audit directory
///    world-traversable. `DirBuilderExt::mode(0o750)` is applied so newly
///    created parents are owner+group only. Pre-existing parents are not
///    re-permissioned (operators may have a deliberate ACL).
/// 3. When the existing file's mode is wider than `0o640`, a `warn!` is
///    emitted alongside the corrective `chmod` so SOC tooling sees the
///    transition rather than discovering it via a file-system audit.
/// 4. Only a regular file is corrected. The mode of a device such as
///    `/dev/null` belongs to the whole machine.
fn open_audit_log_file(path: &str) -> Result<File, IoError> {
    let path = Path::new(path);
    if let Some(parent) = path.parent() {
        // Create parent dirs best-effort; failure falls through to the open.
        // Only newly created parents get 0o750; existing dirs are untouched.
        let _ = DirBuilder::new().recursive(true).mode(0o750).create(parent);
    }
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(AUDIT_FILE_MODE)
        .open(path)?;
    let metadata = file.metadata()?;
    let mode = metadata.permissions().mode() & 0o777;
    let narrowed = mode & AUDIT_FILE_MODE;
    if metadata.is_file() && narrowed != mode {
        warn!(
            "audit log file {} pre-existed with mode 0o{:o} — narrowing to 0o{:o}",
            path.display(),
            mode,
            narrowed
        );
        if let Err(e) = file.set_permissions(Permissions::from_mode(narrowed)) {
            warn!(
                "could not narrow audit log file {} permissions to 0o{:o}: {:?}",
                path.display(),
                narrowed,
                e
            );
        }
    }
    Ok(file)
}

impl Server {
    /// count backends and frontends in the cache, update gauge metrics
    pub fn update_counts(&mut self) {
        gauge!(names::configuration::CLUSTERS, self.state.clusters.len());
        gauge!(names::configuration::BACKENDS, self.state.count_backends());
        gauge!(
            names::configuration::FRONTENDS,
            self.state.count_frontends()
        );
    }

    /// Queue an audit event for fan-out to subscribed clients. Drained by
    /// `CommandHub::flush_pending_audit_events` after every request handler,
    /// after the end of a worker and after every task sweep of the event loop.
    pub fn push_audit_event(&mut self, event: Event) {
        self.pending_audit_events.push_back(event);
    }

    fn next_session_token(&mut self) -> Token {
        // Token(0) is permanently reserved for the UnixListener; every handed
        // out session token must therefore be strictly positive.
        debug_assert!(
            self.next_session_id >= 1,
            "session ids start at 1; Token(0) is reserved for the listener"
        );
        let before = self.next_session_id;
        let token = Token(self.next_session_id);
        self.next_session_id += 1;
        debug_assert_eq!(
            self.next_session_id,
            before + 1,
            "session id counter must advance by exactly one"
        );
        token
    }
    fn next_client_id(&mut self) -> ClientId {
        let id = self.next_client_id;
        self.next_client_id += 1;
        // Monotonic, gap-free allocation: the next id is exactly one past the
        // one we just handed out, so no two clients ever share an id.
        debug_assert_eq!(
            self.next_client_id,
            id + 1,
            "client id counter must advance by exactly one"
        );
        id
    }

    /// The id the next task will receive.
    pub(crate) fn peek_next_task_id(&self) -> TaskId {
        self.task_table.next_task_id
    }

    fn register(&mut self, token: Token, stream: &mut UnixStream) -> Result<(), ServerError> {
        self.poll
            .registry()
            .register(stream, token, Interest::READABLE | Interest::WRITABLE)
            .map_err(ServerError::RegisterChannel)
    }

    /// Resolve a [`Timeout`] into the absolute instant the event loop compares
    /// against. Shared by [`Self::new_task`] and [`Self::rearm_task_timeout`]
    /// so both express the same policy once.
    fn deadline(&self, timeout: Timeout) -> Option<Instant> {
        match timeout {
            Timeout::None => None,
            Timeout::Default => Some(Duration::from_secs(self.config.worker_timeout as u64)),
            Timeout::Custom(duration) => Some(duration),
        }
        .map(|duration| self.now() + duration)
    }

    /// sozu#1313: re-arm the deadline of a task that is still queued.
    ///
    /// A bulk replay only learns how many entries it scattered once the state
    /// file is fully parsed, and its deadline must start counting from the END
    /// of the fan-out: a long parse would otherwise eat the whole budget
    /// before the first worker was even asked.
    pub fn rearm_task_timeout(&mut self, task_id: TaskId, timeout: Timeout) {
        let deadline = self.deadline(timeout);
        if !self.task_table.rearm(task_id, deadline) {
            error!("no queued task found with id {}", task_id);
        }
    }

    /// Add a task in a queue to make it accessible until the next tick
    pub(crate) fn new_task(&mut self, job: Box<dyn GatheringTask>, timeout: Timeout) -> TaskId {
        let deadline = self.deadline(timeout);
        self.task_table.queue(job, deadline)
    }

    pub(crate) fn scatter(
        &mut self,
        request: Request,
        job: Box<dyn GatheringTask>,
        timeout: Timeout,
        target: Option<WorkerId>, // if None, scatter to all workers
    ) {
        let task_id = self.new_task(job, timeout);

        self.scatter_on(request, task_id, 0, target);
    }

    /// Scatter `request` to `target`, or to every worker that may take an
    /// ordinary order.
    ///
    /// Stop orders and cold-start broadcasts (`startup_workers`) can reach
    /// `NotAnswering` workers. A fleet stop includes
    /// stopped replacements with usable command channels if they may still
    /// serve. Stopped, never-activated batched replacements go straight to
    /// the process exit check in `StopTask::on_finish`
    /// (`crates/bin/src/command/requests.rs`). Any other order, one to stop that names its
    /// worker included, needs a worker that still takes orders
    /// (`WorkerSession::takes_orders`, `crates/bin/src/command/sessions.rs`).
    pub fn scatter_on(
        &mut self,
        request: Request,
        task_id: TaskId,
        request_id: usize,
        target: Option<WorkerId>,
    ) {
        let is_stop = matches!(
            request.request_type,
            Some(RequestType::SoftStop(_) | RequestType::HardStop(_))
        );
        let startup_workers = self.startup_workers.clone();
        let shutdown_replacements =
            if is_stop && target.is_none() && self.run_state == ServerState::WorkersStopping {
                self.listener_handoff_replacements
                    .values()
                    .map(|replacement| (replacement.worker_id, replacement.may_be_serving()))
                    .collect::<HashMap<_, _>>()
            } else {
                HashMap::new()
            };
        // A worker that leaves has closed its listening sockets and refuses these orders. Its
        // refusal would fail an order that the workers which go on serving apply, so it is
        // asked only when nobody else is.
        let spares_leaving_workers = matches!(
            request.request_type,
            Some(RequestType::ActivateListener(_) | RequestType::DeactivateListener(_))
        ) && self
            .workers
            .values()
            .any(|worker| worker.is_active() && Self::receives_broadcast(worker, &startup_workers));
        self.scatter_on_matching(request, task_id, request_id, &|worker| match target {
            Some(id) => id == worker.id && worker.takes_orders(),
            None if is_stop => match shutdown_replacements.get(&worker.id) {
                Some(&may_be_serving) => {
                    (may_be_serving || worker.run_state != RunState::Stopped)
                        && !worker.exit_is_confirmed()
                        && Self::command_channel_open(worker)
                }
                // One that has finished is asked too, though it is asked nothing else:
                // its process may be there. The end of its channel is its answer
                // (`CommandHub::fail_in_flight_requests_of_worker`).
                None => worker.run_state != RunState::Stopped,
            },
            None => {
                Self::receives_broadcast(worker, &startup_workers)
                    && (worker.is_active() || !spares_leaving_workers)
            }
        });
    }

    fn receives_broadcast(worker: &WorkerSession, startup_workers: &HashSet<WorkerId>) -> bool {
        let is_starting = worker.run_state == RunState::NotAnswering;
        worker.takes_orders() && (!is_starting || startup_workers.contains(&worker.id))
    }

    pub(super) fn command_channel_open(worker: &WorkerSession) -> bool {
        let readiness = worker.channel.readiness;
        !readiness.is_hup() && !readiness.is_error()
    }

    /// Scatter a multi-phase order to those of its fixed set of workers that still take
    /// orders.
    pub(crate) fn scatter_to(
        &mut self,
        request: Request,
        job: Box<dyn GatheringTask>,
        timeout: Timeout,
        workers: &[WorkerId],
    ) -> TaskId {
        let task_id = self.new_task(job, timeout);
        self.scatter_on_workers(request, task_id, 0, workers);
        task_id
    }

    /// Scatter `request` to those of `workers` that still take orders, as the entry
    /// `request_id` of the queued task `task_id`.
    pub(crate) fn scatter_on_workers(
        &mut self,
        request: Request,
        task_id: TaskId,
        request_id: usize,
        workers: &[WorkerId],
    ) {
        self.scatter_on_matching(request, task_id, request_id, &|worker| {
            workers.contains(&worker.id) && worker.takes_orders()
        });
    }

    /// Have the worker `worker_id` listen on what `requests` activates
    /// (`ConfigState::generate_activate_requests`), as the entries of the queued
    /// task `task_id` from `first_request_id` on.
    pub(crate) fn have_worker_listen(
        &mut self,
        worker_id: WorkerId,
        requests: Vec<Request>,
        task_id: TaskId,
        first_request_id: usize,
    ) {
        self.rollbacks.worker_listens(worker_id);
        for (count, request) in requests.into_iter().enumerate() {
            self.scatter_on(request, task_id, first_request_id + count, Some(worker_id));
        }
    }

    fn scatter_on_matching(
        &mut self,
        request: Request,
        task_id: TaskId,
        request_id: usize,
        matches: &dyn Fn(&WorkerSession) -> bool,
    ) {
        if !self.task_table.queued_tasks.contains_key(&task_id) {
            error!("no task found with id {}", task_id);
            return;
        }

        let mut worker_count = 0;
        // sozu#1313: every (entry, worker) pair whose request could not even be
        // queued on the worker channel. It is still counted in `worker_count`
        // — and therefore in the expected-response budget — then answered with
        // a synthetic `Failure` below, so `has_finished` can fire and the
        // rollback attribution sees the rejection. Dropping it silently, as
        // before, made `ok + errors` unreachable and hung the task.
        let mut write_failures: Vec<(WorkerId, RequestId)> = Vec::new();
        // A worker that predates mutual TLS skips the client authentication
        // fields of an `AddHttpsListener` or `UpdateHttpsListener` and applies
        // the rest. Whatever verb the client used, a request that carries
        // client authentication leaves here on its `*WithClientAuth` verb,
        // which such a worker cannot decode and therefore never applies.
        let request = request.into_canonical();
        let mut worker_request = WorkerRequest {
            id: String::new(),
            content: request,
        };

        // Snapshot the in-flight map size before the fan-out so the
        // post-condition can assert the per-call delta. Note the in-flight
        // map and `expected_responses` both accumulate across repeated
        // `scatter_on` calls on the same task (see `requests.rs::load_state`,
        // `upgrade.rs`), so only the increment of THIS call is assertable,
        // never an absolute total.
        let in_flight_before = self.task_table.in_flight.len();

        let is_stop = matches!(
            worker_request.content.request_type,
            Some(RequestType::SoftStop(_) | RequestType::HardStop(_))
        );
        for worker in self.workers.values_mut().filter(|w| matches(w)) {
            worker_count += 1;
            worker.stop_requested |= is_stop;
            worker_request.id = scatter_request_id(worker.id, task_id, request_id);
            debug!("scattering to worker {}: {:?}", worker.id, worker_request);
            match worker.send(&worker_request) {
                Ok(()) => {
                    if is_stop {
                        worker.stop_orders.push(worker_request.id.clone());
                    }
                    self.task_table
                        .expect_answer(worker_request.id.clone(), task_id);
                }
                // No response can ever arrive for a request that never left the
                // master, so no in-flight entry is registered for it.
                Err(_) => write_failures.push((worker.id, worker_request.id.clone())),
            }
        }
        if let Some(task) = self.task_table.queued_tasks.get_mut(&task_id) {
            task.job
                .get_gatherer()
                .on_scatter(request_id, worker_count, &worker_request.content);
        }

        // INVARIANT: every worker we scattered to within this call has a
        // distinct request id (the id embeds the unique worker id, plus the
        // task and request indices), so the in-flight map must have grown by
        // exactly the number of requests we managed to queue. A smaller delta
        // would mean an id collision overwrote an in-flight entry, which would
        // silently lose a worker's response and hang the task until timeout.
        debug_assert_eq!(
            self.task_table.in_flight.len(),
            in_flight_before + worker_count - write_failures.len(),
            "scatter_on must register exactly one in-flight entry per successfully queued request"
        );

        if write_failures.is_empty() {
            return;
        }
        // Take the task out of the queue so `&mut self` is free for
        // `on_message` — the very method the event loop uses for a real worker
        // answer, so a write failure is accounted through exactly one path.
        // The task is still QUEUED here (it only becomes active at the top of
        // the next iteration), which is why the synthetic failure is delivered
        // here rather than through `CommandHub::handle_worker_response`.
        let Some(mut task) = self.task_table.take(task_id) else {
            return;
        };
        for (worker_id, failed_request_id) in write_failures {
            let response = WorkerResponse {
                id: failed_request_id,
                status: ResponseStatus::Failure.into(),
                // No operator value: the channel error carries buffer sizes
                // only and is already logged by `WorkerSession::send`.
                message: format!("could not queue the request on worker {worker_id}"),
                content: None,
            };
            task.container
                .job
                .get_gatherer()
                .on_message(self, &mut None, worker_id, response);
        }
        self.task_table.put_back(task);
    }

    /// Drop a task that is still queued, together with its worker response
    /// routes. Also retire the routes of a task removed by the Hub.
    ///
    /// An active task must already have been removed from the table.
    /// `load_state` cancels its queued task in the same tick as the scatter.
    pub fn cancel_task(&mut self, task_id: TaskId) {
        // The entries it already put in the state stay there, as they always
        // did, but they no longer hold back the revert of an older order on the
        // same object.
        for ticket in self.task_table.cancel(task_id) {
            self.rollbacks.settle(ticket, false);
        }
    }

    /// Register on [`Self::rollbacks`] an order the state has just accepted, with
    /// its inverse if it has one.
    pub(crate) fn claim_rollback(
        &mut self,
        request: &Request,
        inverse: Option<Undo>,
    ) -> Option<RollbackTicket> {
        if let Some(inverse) = inverse {
            return self.rollbacks.owe_undo(inverse);
        }
        let request = request.request_type.as_ref()?;
        if let RequestType::RemoveCluster(cluster_id) = request {
            self.rollbacks.cluster_removed(cluster_id);
        }
        let listener = self.state.changed_listener(request)?;
        Some(self.rollbacks.watch(listener))
    }

    /// Hand the claim `ticket` of [`Self::rollbacks`] to the gatherer of the
    /// queued task `task_id`, for the entry `request_id` it just scattered. A
    /// claim nobody owns is released at once, as kept.
    pub(crate) fn adopt_rollback_ticket(
        &mut self,
        task_id: TaskId,
        request_id: usize,
        ticket: RollbackTicket,
    ) {
        if !self
            .task_table
            .adopt_rollback_ticket(task_id, request_id, ticket)
        {
            self.rollbacks.settle(ticket, false);
        }
    }
}

#[cfg(test)]
impl TaskSnapshotTiming {
    /// Sample the clock for one snapshot of the tasks.
    pub(crate) fn now() -> Self {
        Self {
            now: Instant::now(),
        }
    }
}

impl CommandHub {
    pub(crate) fn notify_upgrade_processing(&mut self, token: Token) {
        if let Some(client) = self.clients.get_mut(&token) {
            client.return_processing("Upgrading the main process...");
        }
    }

    pub(crate) fn fail_upgrade(&mut self, token: Token, message: String) {
        if let Some(client) = self.clients.get_mut(&token) {
            client.finish_failure(message);
        } else {
            error!(
                "main upgrade failed after its initiating client disconnected: {}",
                message
            );
        }
    }

    fn upgrade_fds(&self) -> Vec<i32> {
        std::iter::once(self.server.unix_listener.as_raw_fd())
            // The events listener travels with the rest, so the existing
            // all-or-nothing cloexec handling covers it with no extra code.
            // Its readers are deliberately NOT here: they are dropped at
            // COMMIT rather than snapshotted.
            .chain(
                self.events_listener
                    .as_ref()
                    .map(|listener| listener.as_raw_fd()),
            )
            .chain(self.clients.values().map(|client| client.channel.fd()))
            .chain(
                self.server
                    .workers
                    .values()
                    .flat_map(|worker| std::iter::once(worker.channel.fd()).chain(worker.scm_fd())),
            )
            .collect()
    }

    /// Make every descriptor represented by the snapshot survive exec.
    /// Failure is all-or-nothing: descriptors already changed are restored.
    pub fn disable_cloexec_before_upgrade(&mut self) -> Result<(), ServerError> {
        let mut changed = Vec::new();
        for fd in self.upgrade_fds() {
            if let Err(error) = disable_close_on_exec(fd) {
                for changed_fd in changed {
                    let _ = enable_close_on_exec(changed_fd);
                }
                return Err(ServerError::DisableCloexec(error));
            }
            changed.push(fd);
        }
        Ok(())
    }

    /// Restore CLOEXEC on every descriptor `disable_cloexec_before_upgrade`
    /// cleared, once a main upgrade failed and this Hub keeps running.
    pub fn enable_cloexec_after_upgrade(&mut self) -> Result<(), ServerError> {
        enable_cloexec_on(self.upgrade_fds())
    }

    /// The confirmed protected health check state the replacement main takes
    /// over beside the snapshot. It shares the held values by `Arc` and leaves
    /// the key, the journal and every counter of this Hub unchanged.
    pub(crate) fn export_protected_for_upgrade(&self) -> Result<ProtectedTransfer, HubError> {
        self.server
            .protected
            .export_for_upgrade(&self.server.state)
            .map_err(|error| HubError::InvalidUpgradeSnapshot(error.to_string()))
    }

    /// Capture the complete control-plane continuation without consuming it.
    pub fn generate_upgrade_data(
        &self,
        upgrade_client_token: Token,
    ) -> Result<UpgradeData, HubError> {
        if self.server.run_state != ServerState::Running || self.server.upgrading {
            return Err(HubError::InvalidUpgradeSnapshot(
                "main upgrade requires a Running, unfenced command Hub".to_owned(),
            ));
        }
        if self
            .clients
            .values()
            .any(ClientSession::has_deferred_responses)
        {
            return Err(HubError::InvalidUpgradeSnapshot(
                "a command client still has deferred responses; let it drain and retry".to_owned(),
            ));
        }
        if !self.clients.contains_key(&upgrade_client_token) {
            return Err(HubError::InvalidUpgradeSnapshot(format!(
                "upgrade client token {} is not live",
                upgrade_client_token.0
            )));
        }
        if !self.server.listener_forwards.is_empty()
            || self.server.workers.values().any(|worker| {
                worker.listener_handoff_recovery.is_some() || worker.scm_fd().is_none()
            })
        {
            return Err(TaskSnapshotError::ListenerHandoffInFlight.into());
        }

        let mut unique_fds = HashSet::new();
        for fd in self.upgrade_fds() {
            if fd < 0 || !unique_fds.insert(fd) {
                return Err(HubError::InvalidUpgradeSnapshot(format!(
                    "upgrade descriptor {fd} is invalid or duplicated"
                )));
            }
        }

        // Start the cross-process monotonic interval before taking the
        // Instant used by every task. Snapshot construction can be
        // arbitrarily long; starting it afterwards would give restored tasks
        // that time back by extending deadlines and shortening audit elapsed
        // time. The tiny sampling gap is deliberately charged to the handoff,
        // which is conservative for both contracts.
        let captured_monotonic_nanos = self.server.system.monotonic_nanos()?;
        let timing = TaskSnapshotTiming {
            now: self.server.now(),
        };
        let task_table = &self.server.task_table;
        let tasks = task_table
            .tasks
            .iter()
            .map(|(id, task)| task.snapshot(timing).map(|task| (*id, task)))
            .collect::<Result<HashMap<_, _>, _>>()?;
        let queued_tasks = task_table
            .queued_tasks
            .iter()
            .map(|(id, task)| task.snapshot(timing).map(|task| (*id, task)))
            .collect::<Result<HashMap<_, _>, _>>()?;
        // Active fence tasks refuse their own snapshot above. A fence can
        // outlive its task and source session, so check its owner as well.
        // An undo waits for such a task: a worker that is still there must get it.
        if !self.server.listener_handoff_replacements.is_empty() || self.server.owes_an_undo() {
            return Err(TaskSnapshotError::ListenerHandoffInFlight.into());
        }
        if tasks
            .values()
            .chain(queued_tasks.values())
            .any(TaskContainerSnapshot::is_stop)
        {
            return Err(HubError::InvalidUpgradeSnapshot(
                "cannot upgrade while a stop task is dispatched".to_owned(),
            ));
        }
        // A task still owning a change was refused above, as retryable. What
        // remains here outlived its task: a fence a failed rollback left up,
        // an unresolved version, or confirmed header values the configuration
        // does not name exactly. None can be handed over, and no retry makes
        // them so. Confirmed values that can be (`export_protected_for_upgrade`)
        // never enter the snapshot: they travel beside it.
        if !self.server.protected.is_snapshot_safe(&self.server.state) {
            return Err(HubError::InvalidUpgradeSnapshot(
                super::protected::PROTECTED_STATE_NOT_SNAPSHOTTABLE.to_owned(),
            ));
        }
        // A bootstrap still in flight was refused above through its task. What
        // remains outlived it: a worker whose process was never proven gone
        // cannot be handed over, and no retry makes it so.
        if self.server.worker_bootstrap_in_flight() {
            return Err(HubError::InvalidUpgradeSnapshot(
                "a worker bootstrap is unresolved: reconciliation or controlled restart required"
                    .to_owned(),
            ));
        }
        if self.server.unresolved_stopped_workers().next().is_some() {
            return Err(HubError::InvalidUpgradeSnapshot(
                UNCONFIRMED_WORKER_EXIT.to_owned(),
            ));
        }
        let boot_generation = self.server.boot_generation.checked_add(1).ok_or_else(|| {
            HubError::InvalidUpgradeSnapshot("boot generation overflow".to_owned())
        })?;

        Ok(UpgradeData::new(UpgradeSnapshot {
            command_socket_fd: self.server.unix_listener.as_raw_fd(),
            config: self.server.config.clone(),
            captured_monotonic_nanos,
            server_state: UpgradeServerState::Running,
            next_client_id: self.server.next_client_id,
            next_session_id: self.server.next_session_id,
            next_task_id: self.server.task_table.next_task_id,
            next_worker_id: self.server.next_worker_id,
            upgrade_client_token: upgrade_client_token.0,
            clients: self.clients.values().map(ClientSession::snapshot).collect(),
            workers: self
                .server
                .workers
                .values()
                .map(WorkerSession::snapshot)
                .collect(),
            event_subscribers: self
                .server
                .event_subscribers
                .iter()
                .map(|token| token.0)
                .collect(),
            in_flight: self.server.task_table.in_flight.clone(),
            tasks,
            queued_tasks,
            pending_audit_events: self.server.pending_audit_events.clone(),
            state: self.server.state.clone(),
            boot_generation,
            events_socket_fd: self
                .events_listener
                .as_ref()
                .map(|listener| listener.as_raw_fd()),
            events_sequence: self.server.events_sequence,
            events_counted_since: Some(self.server.events_counted_since),
            rollbacks: self.server.rollbacks.snapshot(),
            loaded_state_file: self.server.state_save.loaded.clone(),
        }))
    }
}

/// Peer credentials for the unix-socket client, used for audit attribution.
///
/// `pid` is needed to correlate with `journalctl _PID=<pid>` and `/proc/<pid>`.
/// `gid` widens the actor identity beyond uid alone. `uid` stays the primary
/// attribution field. All three come from the same `SO_PEERCRED` `getsockopt`
/// and are captured once at accept time (immutable for the session lifetime).
#[derive(Clone, Copy, Debug, Default)]
pub struct PeerCred {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub pid: Option<i32>,
}

/// Read full peer credentials from a connected unix-domain socket via
/// `SO_PEERCRED`.
///
/// Returns a `PeerCred` with `None` fields on platforms without `SO_PEERCRED`
/// support, or when the `getsockopt` call fails (which would be unexpected
/// for a freshly accepted local socket but must not panic the main process).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn peer_cred_from_stream(stream: &UnixStream) -> PeerCred {
    use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
    match getsockopt(stream, PeerCredentials) {
        Ok(creds) => PeerCred {
            uid: Some(creds.uid()),
            gid: Some(creds.gid()),
            pid: Some(creds.pid()),
        },
        Err(err) => {
            warn!("Could not read SO_PEERCRED on command socket: {}", err);
            PeerCred::default()
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn peer_cred_from_stream(_stream: &UnixStream) -> PeerCred {
    PeerCred::default()
}

/// The line logged when a peer is refused on the events socket for not being
/// in `events_socket_allowed_uids` / `events_socket_allowed_gids`.
///
/// `comm` is what [`peer_comm`] read, and the refused peer chose it: it goes
/// through [`display_sanitized_kv_or_unknown`], like the `actor_comm` of an
/// audit line, so that a peer named `a\nFAKE root ok` adds neither a line nor
/// a `key=value` pair to the main process's log.
fn refused_event_reader_line(peer_cred: &PeerCred, comm: Option<&str>) -> String {
    format!(
        "events socket: refusing a reader (uid={} gid={} pid={} comm={}), not in \
         events_socket_allowed_uids/gids",
        display_or_unknown(peer_cred.uid),
        display_or_unknown(peer_cred.gid),
        display_or_unknown(peer_cred.pid),
        display_sanitized_kv_or_unknown(comm),
    )
}

/// Read `/proc/<pid>/comm` to get the peer process's command name (up to
/// 15 bytes per kernel spec). Best-effort; returns `None` on any error.
/// Cheap (one file read per accept, which happens once per sozu CLI invocation).
///
/// The bytes are the peer's own choice, the name of the file it was executed
/// from or the argument of its last `prctl(PR_SET_NAME)`: any byte but NUL,
/// a newline, a comma or an equals sign included. Only trailing line ends
/// are trimmed here, so a caller that prints the value renders it through
/// `display_sanitized_kv_or_unknown` (`crates/bin/src/command/sessions.rs`).
///
/// PID-reuse mitigation: between `getsockopt(SO_PEERCRED)` and this
/// read, the peer PID could (a) exit and be recycled by the kernel, or
/// (b) call `execve()` and become a different binary. To bind the comm
/// string to the *same* process the SO_PEERCRED snapshot saw, we read
/// `/proc/<pid>/stat` first, capture the `starttime` field (jiffies
/// since boot, monotonic — never reused), then read `comm`. If the
/// stat read fails (PID gone — case (a)) we return `None`. The exec
/// case (b) cannot be detected by starttime alone — execve does not
/// change starttime — but exec is not adversarial in our deployment
/// (the sozu CLI never exec's), and the SOC analyst seeing two different
/// binaries on the same PID across audit lines for the same session
/// is the right signal.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn peer_comm(pid: i32) -> Option<String> {
    use std::io::Read;
    // PID-reuse guard: open /proc/<pid>/stat first; if the PID is gone
    // we bail without returning a string that might describe a recycled
    // PID's new owner.
    let _stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut buf = String::new();
    let path = format!("/proc/{pid}/comm");
    std::fs::File::open(&path)
        .ok()?
        .read_to_string(&mut buf)
        .ok()?;
    let trimmed = buf.trim_end_matches(['\n', '\r']);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn peer_comm(_pid: i32) -> Option<String> {
    None
}

/// Resolve a uid to a POSIX account name via `getpwuid_r` (NSS). Best-effort;
/// returns `None` when NSS has no matching user or the lookup fails.
///
/// `getpwuid_r` is **synchronous** and on a misconfigured host (SSSD
/// wedge, LDAP timeout, broken nscd socket) can block the
/// main event loop for tens of seconds. This caches the last lookups
/// in a process-local map so a steady-state operator UID is paid at
/// most once per main lifetime. Capped via `MAX_PEER_USER_CACHE` to
/// stop a misbehaving peer from inflating it (the unix socket defaults to
/// `0o600` so this is mostly a defense-in-depth bound).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn peer_user(uid: u32) -> Option<String> {
    use std::sync::Mutex;

    use nix::unistd::{Uid, User};

    /// Hard ceiling on the in-process cache: 16 distinct UIDs is
    /// generous (operator + root + a couple of automation accounts).
    /// Past that we evict-on-insert to stay bounded.
    const MAX_PEER_USER_CACHE: usize = 16;

    static CACHE: Mutex<Vec<(u32, Option<String>)>> = Mutex::new(Vec::new());

    if let Ok(guard) = CACHE.lock()
        && let Some((_, cached)) = guard.iter().find(|(k, _)| *k == uid)
    {
        return cached.clone();
    }

    let resolved = match User::from_uid(Uid::from_raw(uid)) {
        Ok(Some(user)) => Some(user.name),
        Ok(None) => None,
        Err(err) => {
            warn!("Could not resolve username for uid {}: {}", uid, err);
            None
        }
    };

    if let Ok(mut guard) = CACHE.lock() {
        if guard.len() >= MAX_PEER_USER_CACHE {
            guard.remove(0);
        }
        guard.push((uid, resolved.clone()));
    }
    resolved
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn peer_user(_uid: u32) -> Option<String> {
    None
}

impl Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("config", &self.config)
            .field("event_subscribers", &self.event_subscribers)
            .field("executable_path", &self.executable_path)
            .field("task_table", &self.task_table)
            .field("next_client_id", &self.next_client_id)
            .field("next_session_id", &self.next_session_id)
            .field("next_worker_id", &self.next_worker_id)
            .field("pending_audit_events", &self.pending_audit_events.len())
            .field("poll", &self.poll)
            .field("run_state", &self.run_state)
            .field("unix_listener", &self.unix_listener)
            .field("workers", &self.workers)
            .finish()
    }
}

#[cfg(test)]
#[path = "../../tests/support/mod.rs"]
mod test_support;

#[cfg(test)]
pub(super) mod tests {
    use std::{net::Shutdown, os::fd::IntoRawFd};

    use mio::unix::SourceFd;

    use super::{test_support::install_executable, workers::SPAWN_RETRY_INTERVAL, *};
    use crate::{
        command::{
            sessions::OptionalClient,
            system::{DENIED_WORKER_KILL, signal_target},
            tasks::{ElapsedSnapshot, TaskSnapshot, duration_nanos},
        },
        util::kill_and_reap_child,
        worker::{ListenerBootstrap, OwnedListeners},
    };
    use nix::{
        sys::{
            signal::{SigHandler, Signal, kill},
            wait::{WaitPidFlag, WaitStatus, waitpid},
        },
        unistd::Pid,
    };
    use sozu_command_lib::{
        config::{
            Config, DEFAULT_COMMAND_BUFFER_SIZE, DEFAULT_MAX_COMMAND_BUFFER_SIZE,
            DEFAULT_WORKER_TIMEOUT,
        },
        proto::command::{
            AddBackend, ClientAuthMode, Cluster, HttpsListenerConfig, RequestHttpFrontend,
            RequestTcpFrontend, SocketAddress, SoftStop, Status, WorkerResponse,
            request::RequestType, response_content::ContentType,
        },
        scm_socket::{Listeners, ScmSocket, ScmSocketError},
    };
    use sozu_lib::metrics::METRICS;

    use sozu_command_lib::proto::command::{PathRule, RulePosition, filtered_metrics};

    /// An audit log file loses at the start the rights that are none of its
    /// readers', and gains none: one that the operator created `0600` keeps its
    /// group out. What it held stays.
    ///
    /// TO SEE THIS RED: in `open_audit_log_file`, narrow the mode to
    /// `AUDIT_FILE_MODE` itself. Measured: `a file created 600 is now 640`.
    #[test]
    fn an_audit_log_file_never_gains_a_right() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        for (created, expected) in [
            (0o600, 0o600),
            (0o604, 0o600),
            (0o640, 0o640),
            (0o644, 0o640),
            (0o660, 0o640),
            (0o666, 0o640),
        ] {
            let path = directory.path().join(format!("{created:o}.log"));
            std::fs::write(&path, "before\n").expect("create the file");
            std::fs::set_permissions(&path, Permissions::from_mode(created)).expect("set its mode");

            let target = path.to_str().expect("a UTF-8 path");
            let mut file = open_audit_log_file(target).expect("open the file");
            writeln!(file, "after").expect("write a line");

            let mode = file.metadata().expect("its mode").permissions().mode() & 0o777;
            assert_eq!(mode, expected, "a file created {created:o} is now {mode:o}");
            let content = std::fs::read_to_string(&path).expect("read the file");
            assert_eq!(content, "before\nafter\n");
        }
    }

    /// The mode of a device or of a pipe is not one that Sōzu sets: as root, it
    /// would close `/dev/null` to every other account of the machine.
    ///
    /// TO SEE THIS RED: in `open_audit_log_file`, narrow the mode without asking
    /// `is_file`. Measured: `left: 416`, which is `0o640`.
    #[test]
    fn an_audit_target_that_is_no_regular_file_keeps_its_mode() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("pipe");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).expect("create a pipe");
        std::fs::set_permissions(&path, Permissions::from_mode(0o666)).expect("set its mode");
        // A pipe opens for a writer once it has a reader.
        let _reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .expect("read the pipe");

        let target = path.to_str().expect("a UTF-8 path");
        let file = open_audit_log_file(target).expect("open the pipe");

        let mode = file.metadata().expect("its mode").permissions().mode() & 0o777;
        assert_eq!(mode, 0o666);
    }

    /// A process chooses its `comm`, newline included, and `peer_comm` hands
    /// it over as it is: only a caller that sanitises it may print it.
    ///
    /// The thread names itself, which is what `prctl(PR_SET_NAME)` does, and
    /// is looked up by its own thread id: `/proc/<tid>/comm` answers for a
    /// thread as `/proc/<pid>/comm` does for a process.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_process_chooses_the_bytes_of_its_comm() {
        const HOSTILE: &str = "a\nFAKE root ok";
        let comm = std::thread::Builder::new()
            .name(HOSTILE.to_owned())
            .spawn(|| peer_comm(nix::unistd::gettid().as_raw()))
            .expect("spawn the named thread")
            .join()
            .expect("join the named thread");
        assert_eq!(comm.as_deref(), Some(HOSTILE));
        // And the line that prints it holds neither its newline nor a pair.
        let line = refused_event_reader_line(&PeerCred::default(), comm.as_deref());
        assert_eq!(line.lines().count(), 1, "{line:?}");
        assert!(line.contains("comm=a?FAKE root ok)"), "{line:?}");
    }

    /// The trail names the account that sent an order. The names are kept, and that of one
    /// account is never given to another.
    ///
    /// TO SEE THIS RED: in `peer_user`, take the first name that is kept.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_uid_never_gets_the_name_of_another_one() {
        const NO_ACCOUNT: u32 = 3_999_999_999;
        for _ in 0..2 {
            assert_eq!(peer_user(0).as_deref(), Some("root"));
            assert_eq!(peer_user(NO_ACCOUNT), None);
        }
    }

    /// The line of the report: a peer refused on the events socket whose
    /// `comm` holds a newline wrote a second line in the main process's log,
    /// `FAKE root ok), not in events_socket_allowed_uids/gids`.
    ///
    /// To SEE THIS RED, print `comm` as it is in `refused_event_reader_line`
    /// (`comm.unwrap_or("unknown")`): the first assertion fails, `left`
    /// holding `comm=a\nFAKE root ok)`, and
    /// `a_process_chooses_the_bytes_of_its_comm` counts two lines. Through
    /// `display_sanitized_or_unknown` instead, the second assertion fails,
    /// `left` holding `comm=x) uid=0 gid=0)`.
    #[test]
    fn a_refused_reader_cannot_forge_a_log_line() {
        let peer_cred = PeerCred {
            uid: Some(30033),
            gid: Some(30033),
            pid: Some(10579),
        };
        assert_eq!(
            refused_event_reader_line(&peer_cred, Some("a\nFAKE root ok")),
            "events socket: refusing a reader (uid=30033 gid=30033 pid=10579 \
             comm=a?FAKE root ok), not in events_socket_allowed_uids/gids"
        );
        assert_eq!(
            refused_event_reader_line(&peer_cred, Some("x) uid=0 gid=0")),
            "events socket: refusing a reader (uid=30033 gid=30033 pid=10579 \
             comm=x) uid?0 gid?0), not in events_socket_allowed_uids/gids"
        );
        assert_eq!(
            refused_event_reader_line(&peer_cred, Some("sozu")),
            "events socket: refusing a reader (uid=30033 gid=30033 pid=10579 \
             comm=sozu), not in events_socket_allowed_uids/gids"
        );
        assert_eq!(
            refused_event_reader_line(&PeerCred::default(), None),
            "events socket: refusing a reader (uid=unknown gid=unknown pid=unknown \
             comm=unknown), not in events_socket_allowed_uids/gids"
        );
    }

    /// Connect a reader to the events socket of `hub`. Returns its end of the connection, and
    /// its token if it was let in.
    fn connect_event_reader(hub: &mut CommandHub) -> (UnixStream, Option<Token>) {
        let (peer, accepted) = UnixStream::pair().expect("a reader connection");
        let readers: BTreeSet<Token> = hub.event_readers.keys().copied().collect();
        hub.register_event_reader(accepted);
        let mut tokens = hub.event_readers.keys().copied();
        (peer, tokens.find(|token| !readers.contains(token)))
    }

    /// `events_socket_allowed_uids` and `events_socket_allowed_gids`: a peer is on each list
    /// that is set, or it reads nothing. One whose credentials could not be read is on none.
    ///
    /// To SEE THIS RED, have `CommandHub::event_reader_is_allowed` leave out one of the lists,
    /// or let in a peer that is unknown.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_reader_of_the_events_is_on_each_list_or_is_refused() {
        // The kernel says that the peer is this process.
        let uid = nix::unistd::geteuid().as_raw();
        let gid = nix::unistd::getegid().as_raw();
        let mut hub = create_test_hub();
        hub.server.config.events_socket_max_readers = 10;
        for (uids, gids, is_allowed) in [
            (None, None, true),
            (Some([uid]), None, true),
            (Some([uid + 1]), None, false),
            (None, Some([gid]), true),
            (None, Some([gid + 1]), false),
            (Some([uid]), Some([gid]), true),
            (Some([uid]), Some([gid + 1]), false),
            (Some([uid + 1]), Some([gid]), false),
        ] {
            hub.server.config.events_socket_allowed_uids = uids.map(Vec::from);
            hub.server.config.events_socket_allowed_gids = gids.map(Vec::from);
            let (mut peer, token) = connect_event_reader(&mut hub);
            assert_eq!(token.is_some(), is_allowed, "uids {uids:?}, gids {gids:?}");
            if !is_allowed {
                wait_for_eof(&mut peer, "a reader that is refused").expect("its end");
            }
            let is_free = uids.is_none() && gids.is_none();
            let unknown = hub.event_reader_is_allowed(&PeerCred::default());
            assert_eq!(unknown, is_free, "uids {uids:?}, gids {gids:?}");
        }
    }

    /// `events_socket_max_readers`: one reader more is refused, until one has left.
    ///
    /// To SEE THIS RED, have `CommandHub::register_event_reader` compare with `>`.
    #[test]
    fn a_reader_of_the_events_beyond_the_limit_is_refused() {
        let mut hub = create_test_hub();
        hub.server.config.events_socket_max_readers = 2;
        let (first, token) = connect_event_reader(&mut hub);
        let token = token.expect("a first reader");
        let (_second, is_in) = connect_event_reader(&mut hub);
        assert!(is_in.is_some(), "a second reader");
        let (mut third, is_in) = connect_event_reader(&mut hub);
        assert_eq!(is_in, None, "a third reader");
        wait_for_eof(&mut third, "the third reader").expect("its end");

        // A child forked by another test can hold a copy of this end until it calls exec, so
        // dropping it may not end the connection yet: a shutdown does.
        first.shutdown(Shutdown::Both).expect("the first leaves");
        hub.drive_event_reader(token, Ready::READABLE);
        let (_fourth, is_in) = connect_event_reader(&mut hub);
        assert!(is_in.is_some(), "a reader in the place of the first");
    }

    fn wait_for_eof(reader: &mut impl Read, resource: &str) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut byte = [0_u8; 1];
        loop {
            match reader.read(&mut byte) {
                Ok(0) => return Ok(()),
                Ok(count) => return Err(format!("{resource} produced {count} unexpected bytes")),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    return Err(format!("{resource} did not reach EOF before the deadline"));
                }
                Err(error) => return Err(format!("{resource} read failed: {error}")),
            }
        }
    }

    /// Helper to read a gauge value from the thread-local METRICS
    pub(in crate::command) fn read_gauge(key: &str) -> Option<u64> {
        METRICS.with(|metrics| {
            let mut m = metrics.borrow_mut();
            let proxy_metrics = m.dump_local_proxy_metrics();
            proxy_metrics.get(key).and_then(|fm| match &fm.inner {
                Some(filtered_metrics::Inner::Gauge(v)) => Some(*v),
                _ => None,
            })
        })
    }

    fn create_test_server() -> Server {
        let dir = tempfile::tempdir().expect("Could not create temp dir");
        let socket_path = dir.path().join("test.sock");
        let unix_listener = UnixListener::bind(&socket_path).expect("Could not bind socket");
        Server::new(unix_listener, Config::default(), "sozu".to_owned())
            .expect("Could not create server")
    }

    fn create_test_hub() -> CommandHub {
        let dir = tempfile::tempdir().expect("Could not create temp dir");
        let socket_path = dir.path().join("test.sock");
        let unix_listener = UnixListener::bind(&socket_path).expect("Could not bind socket");
        CommandHub::new(unix_listener, None, Config::default(), "sozu".to_owned())
            .expect("Could not create command hub")
    }

    fn register_observable_client(hub: &mut CommandHub) -> (Token, Channel<Request, Response>) {
        register_observable_client_with_limit(hub, 65536)
    }

    fn register_observable_client_with_limit(
        hub: &mut CommandHub,
        limit: u64,
    ) -> (Token, Channel<Request, Response>) {
        let (mut channel, peer): (Channel<Response, Request>, Channel<Request, Response>) =
            Channel::generate_nonblocking(4096.min(limit), limit)
                .expect("could not generate client channels");
        let token = hub.server.next_session_token();
        let id = hub.server.next_client_id();
        hub.server
            .register(token, &mut channel.sock)
            .expect("could not register client channel");
        hub.clients.insert(
            token,
            ClientSession::new(
                channel,
                id,
                token,
                PeerCred::default(),
                None,
                None,
                std::sync::Arc::from("/tmp/sozu-upgrade-test.sock"),
            ),
        );
        (token, peer)
    }

    fn flush_client_responses(
        hub: &mut CommandHub,
        token: Token,
        peer: &mut Channel<Request, Response>,
    ) {
        let client = hub.clients.get_mut(&token).expect("test client is live");
        client.channel.handle_events(Ready::WRITABLE);
        client.channel.run().expect("client response should flush");
        peer.handle_events(Ready::READABLE);
        peer.run().expect("peer should buffer client responses");
    }

    #[test]
    fn main_upgrade_refuses_outgoing_worker_without_exit_handle() {
        let mut hub = create_test_hub();
        let (token, mut client) = register_observable_client(&mut hub);
        // No supported Linux PID can equal i32::MAX, so pidfd_open fails
        // deterministically. On other platforms no handle is acquired.
        let (channel, _peer) =
            Channel::generate_nonblocking(4096, 65536).expect("worker command pair");
        let (scm, _scm_peer) = std::os::unix::net::UnixStream::pair().expect("worker SCM pair");
        let scm_socket = ScmSocket::new(scm.as_raw_fd()).expect("worker SCM socket");
        let worker_id = hub.server.next_worker_id();
        hub.server
            .register_worker(worker_id, i32::MAX, channel, scm_socket)
            .expect("child registration remains available when a pidfd cannot be opened");
        assert!(
            hub.server
                .workers
                .values()
                .all(|worker| worker.exit_handle.is_none())
        );

        let dir = tempfile::tempdir().expect("directory for the candidate path");
        hub.server.executable_path = dir
            .path()
            .join("absent-candidate")
            .to_string_lossy()
            .into_owned();
        upgrade_main(&mut hub, token);
        flush_client_responses(&mut hub, token, &mut client);
        let failure = client.read_message().expect("main upgrade refusal");
        assert_eq!(failure.status, ResponseStatus::Failure as i32);
        assert!(
            failure.message.contains("worker exit handles"),
            "{failure:?}"
        );
        assert!(failure.message.contains("controlled"), "{failure:?}");
        assert_eq!(hub.server.run_state, ServerState::Running);
        assert!(!hub.server.upgrading);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_stopped_worker_without_handle_passes_the_sender_gate() {
        let mut hub = create_test_hub();
        let (token, mut client) = register_observable_client(&mut hub);
        let mut worker = register_dying_worker(&mut hub);
        worker.child.0.kill().expect("terminate test worker");
        worker.child.0.wait().expect("observe test worker exit");
        let session = hub.server.workers.get_mut(&worker.token).expect("worker");
        session.run_state = RunState::Stopped;
        assert!(Server::observe_worker_pidfd_exit(session));
        let dir = tempfile::tempdir().expect("candidate directory");
        hub.server.executable_path = dir.path().join("absent").display().to_string();

        upgrade_main(&mut hub, token);
        flush_client_responses(&mut hub, token, &mut client);
        let failure = client.read_message().expect("upgrade refusal");
        assert_eq!(failure.status, ResponseStatus::Failure as i32);
        assert!(failure.message.contains("protocol probe"), "{failure:?}");
        hub.restored_worker_tokens.insert(worker.token);
        hub.collect_unreferenced_restored_stopped_workers();
    }

    #[cfg(target_os = "linux")]
    fn assert_retained_stopped_worker_restores_routes(previous_handle: bool) {
        use std::os::fd::{AsFd, BorrowedFd};

        let mut hub = create_test_hub();
        hub.server.config.command_buffer_size = 4096;
        hub.server.config.max_command_buffer_size = 65536;
        let accepted = std::os::unix::net::UnixStream::pair().expect("client pair");
        accepted
            .1
            .set_nonblocking(true)
            .expect("nonblocking client");
        hub.register_client(UnixStream::from_std(accepted.1));
        let client_token = *hub.clients.keys().next().expect("upgrade client");
        let worker_id = hub.server.next_worker_id();
        let mut worker = register_waitable_worker(&mut hub, worker_id);
        let session = hub.server.workers.get_mut(&worker.token).expect("worker");
        session.run_state = RunState::Running;
        hub.server.handle_client_request(
            hub.clients.get_mut(&client_token).expect("client"),
            RequestType::Status(Status {}).into(),
        );
        let (route, task) = hub
            .server
            .in_flight
            .iter()
            .next()
            .map(|(route, task)| (route.to_owned(), *task))
            .expect("status task owns a worker route");

        worker.child.0.kill().expect("terminate stand-in");
        worker.child.0.wait().expect("observe test worker exit");
        let session = hub.server.workers.get_mut(&worker.token).expect("worker");
        session.run_state = RunState::Stopped;
        if previous_handle {
            assert!(session.exit_handle.is_some());
            session.process_stop_proven = true;
        } else {
            assert!(Server::observe_worker_pidfd_exit(session));
        }
        hub.restored_worker_tokens.insert(worker.token);
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(hub.server.workers.contains_key(&worker.token));
        let data = hub
            .generate_upgrade_data(client_token)
            .expect("snapshot hub");
        let mut wire = serde_json::to_value(data).expect("encode snapshot");
        assert_eq!(
            wire["snapshot"]["workers"][0]["has_exit_handle"],
            serde_json::Value::Null
        );
        // This restore stays in-process. Create close-on-exec copies
        // atomically so a parallel test's child cannot keep them after exec.
        let listener = hub
            .server
            .unix_listener
            .as_fd()
            .try_clone_to_owned()
            .expect("duplicate listener");
        let client = hub.clients[&client_token]
            .channel
            .sock
            .as_fd()
            .try_clone_to_owned()
            .expect("duplicate client channel");
        let session = &hub.server.workers[&worker.token];
        let channel = session
            .channel
            .sock
            .as_fd()
            .try_clone_to_owned()
            .expect("duplicate worker channel");
        // SAFETY: the old session owns the SCM descriptor throughout the clone.
        let scm = unsafe { BorrowedFd::borrow_raw(session.scm_fd().expect("worker SCM")) }
            .try_clone_to_owned()
            .expect("duplicate worker SCM");
        wire["snapshot"]["command_socket_fd"] = listener.as_raw_fd().into();
        wire["snapshot"]["clients"][0]["channel_fd"] = client.as_raw_fd().into();
        wire["snapshot"]["workers"][0]["channel_fd"] = channel.as_raw_fd().into();
        wire["snapshot"]["workers"][0]["scm_fd"] = scm.as_raw_fd().into();
        let data = serde_json::from_value(wire).expect("decode snapshot");
        for fd in [listener, client, channel, scm] {
            let _ = fd.into_raw_fd();
        }

        let mut restored = CommandHub::prepare_from_upgrade_data(data, None, Vec::new())
            .expect("stopped record requires no exit handle")
            .activate()
            .expect("activate snapshot");
        assert_eq!(restored.server.in_flight.get(&route), Some(&task));
        assert!(restored.server.workers[&worker.token].process_stop_proven);
        assert!(restored.server.workers[&worker.token].exit_handle.is_none());
        restored.collect_unreferenced_restored_stopped_workers();
        assert!(restored.server.workers.contains_key(&worker.token));

        for hub in [&mut hub, &mut restored] {
            hub.fail_in_flight_requests_of_worker(worker_id);
            hub.finish_ready_tasks(Instant::now());
            hub.collect_unreferenced_restored_stopped_workers();
            assert!(!hub.server.in_flight.contains_key(&route));
            assert!(!hub.server.workers.contains_key(&worker.token));
            assert_eq!(hub.live_task_count(), 0);
        }
        assert!(wait_for_eof(&mut worker.channel_peer.sock, "stopped worker channel").is_ok());
        assert!(wait_for_eof(&mut worker.scm_peer, "stopped worker SCM").is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_stopped_worker_after_pidfd_poll_restores_routes() {
        assert_retained_stopped_worker_restores_routes(false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_stopped_worker_with_an_exit_handle_restores_routes() {
        assert_retained_stopped_worker_restores_routes(true);
    }

    #[test]
    fn a_successful_kill_request_is_not_serialized_as_a_proven_worker_exit() {
        let mut hub = create_test_hub();
        let (client, _peer) = register_observable_client(&mut hub);
        let mut worker = register_dying_worker(&mut hub);
        assert_eq!(
            hub.server.close_worker_with(&worker.token, |_| Ok(())),
            WorkerTermination::KillRequested
        );
        let session = &hub.server.workers[&worker.token];
        let wire = serde_json::to_value(session.snapshot()).expect("serialize stopped worker");
        assert_eq!(wire["process_stop_proven"], false);
        #[cfg(target_os = "linux")]
        assert_eq!(wire["has_exit_handle"], true);
        let assert_refused = |hub: &CommandHub| {
            assert!(matches!(
                hub.generate_upgrade_data(client),
                Err(HubError::InvalidUpgradeSnapshot(reason)) if reason == UNCONFIRMED_WORKER_EXIT
            ));
        };
        assert_refused(&hub);
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(hub.server.workers.contains_key(&worker.token));
        assert_refused(&hub);

        worker.child.0.kill().expect("terminate stand-in");
        observe_owned_exit(&mut hub, worker.token);
        hub.collect_unreferenced_restored_stopped_workers();
        hub.generate_upgrade_data(client)
            .expect("observed exit allows snapshot");
    }

    /// `register_client` clamps a client channel's initial capacity to
    /// `max_command_buffer_size` when that ceiling is below
    /// `CLIENT_CHANNEL_INITIAL_BUFFER_SIZE` (sozu-proxy/sozu#1416). The
    /// replacement main must expect that same clamped value, or every main
    /// upgrade of such a configuration fails on the upgrading client itself.
    #[test]
    fn prepare_from_upgrade_data_accepts_clamped_client_channel_capacity() {
        for max_command_buffer_size in [2048, DEFAULT_MAX_COMMAND_BUFFER_SIZE] {
            let dir = tempfile::tempdir().expect("could not create temp dir");
            let socket_path = dir.path().join("clamped-client.sock");
            let listener = UnixListener::bind(&socket_path).expect("could not bind socket");
            let config = Config {
                command_buffer_size: max_command_buffer_size.min(DEFAULT_COMMAND_BUFFER_SIZE),
                max_command_buffer_size,
                ..Config::default()
            };
            let mut hub = CommandHub::new(listener, None, config, "sozu".to_owned())
                .expect("could not create Hub");
            let (_peer, accepted) =
                std::os::unix::net::UnixStream::pair().expect("could not create client pair");
            accepted
                .set_nonblocking(true)
                .expect("could not make client nonblocking");
            hub.register_client(UnixStream::from_std(accepted));
            let client_token = *hub.clients.keys().next().expect("registered client token");

            let data = hub
                .generate_upgrade_data(client_token)
                .expect("Hub should snapshot");
            // The replacement main takes ownership of every descriptor named
            // by the snapshot; the old Hub must not close them as well.
            std::mem::forget(hub);

            let paused = CommandHub::prepare_from_upgrade_data(data, None, Vec::new())
                .unwrap_or_else(|error| {
                    panic!(
                        "max_command_buffer_size={max_command_buffer_size}: a clamped client \
                     channel must restore, got {error}"
                    )
                });
            assert_eq!(paused.clients.len(), 1);
        }
    }

    /// What a main process hands over that has two clients, one of which asked for this, and
    /// two workers that have stopped for sure: nobody needs their processes. The descriptors
    /// are copies, for the new main process to own, and stay open on `exec`.
    fn handed_over(prepare: impl FnOnce(&mut CommandHub)) -> serde_json::Value {
        use std::os::fd::BorrowedFd;

        let mut hub = create_test_hub();
        hub.server.config.command_buffer_size = 4096;
        hub.server.config.max_command_buffer_size = 65536;
        let mut peers = Vec::new();
        for id in [7, 8] {
            let (peer, accepted) = UnixStream::pair().expect("a client connection");
            hub.register_client(accepted);
            let (_, scm) = register_test_worker(&mut hub.server, id, 4096, 65536);
            peers.push((peer, scm));
        }
        for worker in hub.server.workers.values_mut() {
            worker.run_state = RunState::Stopped;
            worker.process_stop_proven = true;
        }
        hub.server.next_worker_id = 9;
        prepare(&mut hub);
        let client = *hub.clients.keys().next().expect("a client");
        let data = hub.generate_upgrade_data(client).expect("a snapshot");
        let mut wire = serde_json::to_value(data).expect("a snapshot on the wire");
        for field in DESCRIPTORS {
            let fd = field_of(&mut wire, field);
            let Some(number) = fd.as_i64() else {
                assert_eq!(field, "events_socket_fd", "the other descriptors are there");
                continue;
            };
            // SAFETY: `hub` holds it open.
            let copy = unsafe { BorrowedFd::borrow_raw(number as i32) }.try_clone_to_owned();
            let copy = copy.expect("a copy").into_raw_fd();
            disable_close_on_exec(copy).expect("a flag of the copy");
            *fd = copy.into();
        }
        wire
    }

    /// The descriptors of `handed_over`. The one of the events socket is null without it.
    const DESCRIPTORS: [&str; 8] = [
        "command_socket_fd",
        "events_socket_fd",
        "clients/0/channel_fd",
        "clients/1/channel_fd",
        "workers/0/channel_fd",
        "workers/0/scm_fd",
        "workers/1/channel_fd",
        "workers/1/scm_fd",
    ];

    fn field_of<'a>(wire: &'a mut serde_json::Value, field: &str) -> &'a mut serde_json::Value {
        let field = wire.pointer_mut(&format!("/snapshot/{field}"));
        field.expect("a field of the snapshot")
    }

    /// The new main process that takes `wire` over.
    fn new_main_process(wire: serde_json::Value) -> Result<PausedCommandHub, HubError> {
        let data = serde_json::from_value(wire).expect("a snapshot");
        CommandHub::prepare_from_upgrade_data(data, None, Vec::new())
    }

    /// A main process of 2.3.8 hands over the chains it accepted, with the private key that
    /// one of them may hold. The new one drops the key and keeps the certificates, for the
    /// workers that it starts.
    ///
    /// TO SEE THIS RED: remove the call to `keep_certificates_of` from
    /// `CommandHub::prepare_with_system`.
    #[test]
    fn a_private_key_in_a_chain_does_not_go_through_a_main_upgrade() {
        use sozu_command_lib::proto::command::{AddCertificate, CertificateAndKey};

        let certificate = include_str!("../../../lib/assets/tests/certificate-1y.pem");
        let key = include_str!("../../../lib/assets/tests/key-1y.pem");
        let link = include_str!("../../../lib/assets/certificate.pem");
        let wire = handed_over(|hub| {
            let order = RequestType::AddCertificate(AddCertificate {
                address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
                certificate: CertificateAndKey {
                    certificate: certificate.to_owned(),
                    certificate_chain: vec![link.to_owned()],
                    key: key.to_owned(),
                    ..Default::default()
                },
                expired_at: None,
            });
            let state = &mut hub.server.state;
            state.dispatch(&order.into()).expect("the certificate");
        });
        let in_json = |text: &str| {
            let quoted = serde_json::to_string(text).expect("JSON");
            quoted.trim_matches('"').to_owned()
        };
        let wire = wire.to_string();
        assert_eq!(wire.matches(&in_json(link)).count(), 1);
        let wire = wire.replace(&in_json(link), &in_json(&format!("{key}{link}")));
        let hub = new_main_process(serde_json::from_str(&wire).expect("a snapshot"))
            .expect("the new main process");
        let held = hub.server.state.get_certificates(Default::default());
        let held = held.values().next().expect("the certificate");
        assert_eq!(held.certificate, certificate);
        let chain: Vec<_> = held.certificate_chain.iter().map(|c| c.trim()).collect();
        assert_eq!(chain, [link.trim()]);
    }

    fn open_events_socket(hub: &mut CommandHub) {
        let directory = tempfile::tempdir().expect("a directory");
        let listener = UnixListener::bind(directory.path().join("events.sock"));
        hub.events_listener = Some(listener.expect("the events socket"));
    }

    /// The descriptors that the new main process took over stay with it: a worker that it
    /// starts, or the next main process that fails to take over, must not hold a listener
    /// that still answers once its owner has closed it.
    ///
    /// TO SEE THIS RED: leave the events listener out of
    /// `PausedCommandHub::enable_cloexec_after_upgrade`.
    #[test]
    fn what_a_new_main_process_takes_over_closes_on_exec_again() {
        let mut wire = handed_over(open_events_socket);
        let hub = new_main_process(wire.clone()).expect("a new main process");
        hub.enable_cloexec_after_upgrade().expect("the flags");
        for field in DESCRIPTORS {
            let fd = field_of(&mut wire, field).as_i64().expect("a descriptor") as i32;
            // SAFETY: F_GETFD only reads a flag of a descriptor that `hub` owns.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC, "{field}");
        }
    }

    /// A reader of the events socket takes a `sequence` that goes back for a publisher that
    /// started anew, with the events that it published in between lost
    /// (`doc/health_checks.md`): a main upgrade is not that.
    ///
    /// To SEE THIS RED, leave `events_sequence` at zero in
    /// `CommandHub::prepare_with_system`.
    #[test]
    fn a_new_main_process_goes_on_with_the_sequence_of_the_events() {
        let wire = handed_over(|hub| {
            open_events_socket(hub);
            hub.server.config.events_socket_max_readers = 1;
            hub.server.events_sequence = 41;
        });
        let mut hub = new_main_process(wire)
            .expect("a new main process")
            .activate()
            .expect("its event loop");
        let (reader, token) = connect_event_reader(&mut hub);
        let event = Event {
            kind: EventKind::BackendDown.into(),
            ..Event::default()
        };
        hub.publish_backend_event(7, &event);
        hub.drive_event_reader(token.expect("a reader"), Ready::WRITABLE);

        let mut reader: Channel<Request, Response> = Channel::new(reader, 4096, 65536);
        reader.handle_events(Ready::READABLE);
        reader.readable().expect("what the reader is told");
        let told = reader.read_message().expect("an event").content;
        let Some(ContentType::BackendEvent(event)) = told.and_then(|told| told.content_type) else {
            panic!("the reader is told something else");
        };
        assert_eq!(event.sequence, 42);
    }

    /// The next event that `reader` is told on the events socket.
    fn next_backend_event(reader: &mut Channel<Request, Response>) -> BackendEvent {
        reader.handle_events(Ready::READABLE);
        reader.readable().expect("what the reader is told");
        let told = reader.read_message().expect("an event").content;
        match told.and_then(|told| told.content_type) {
            Some(ContentType::BackendEvent(event)) => event,
            _ => panic!("the reader is told something else"),
        }
    }

    /// The events that come while nobody reads have their numbers, before and after an
    /// upgrade of the main process, and so the next reader finds out how many it missed. The
    /// other kinds of events have none, since nobody is told of them here.
    ///
    /// TO SEE THIS RED: in `CommandHub::publish_backend_event`, return before the count when
    /// there is no reader. Or leave `events_counted_since` out of
    /// `CommandHub::prepare_with_system`.
    #[test]
    fn an_event_that_nobody_reads_is_counted() {
        let down = |hub: &mut CommandHub| {
            let event = Event {
                kind: EventKind::BackendDown.into(),
                ..Event::default()
            };
            hub.publish_backend_event(7, &event);
        };
        let added = Event {
            kind: EventKind::ClusterAdded.into(),
            ..Event::default()
        };
        let read_one = |hub: &mut CommandHub| {
            let (reader, token) = connect_event_reader(hub);
            down(hub);
            hub.drive_event_reader(token.expect("a reader"), Ready::WRITABLE);
            next_backend_event(&mut Channel::new(reader, 4096, 65536))
        };

        let mut first = None;
        let wire = handed_over(|hub| {
            hub.server.config.events_socket_max_readers = 2;
            down(hub);
            assert_eq!(hub.server.events_sequence, 0, "there is no events socket");

            open_events_socket(hub);
            // A time that the next main process could not find by itself.
            hub.server.events_counted_since = 1_000;
            down(hub);
            hub.publish_backend_event(7, &added);
            down(hub);
            first = Some(read_one(hub));
            // It reads nothing more, and is not told of what follows either.
            hub.event_readers.clear();
            down(hub);
        });
        let first = first.expect("an event");
        assert_eq!((first.sequence, first.counted_since), (3, Some(1_000)));

        let mut hub = new_main_process(wire)
            .expect("a new main process")
            .activate()
            .expect("its event loop");
        down(&mut hub);
        let next = read_one(&mut hub);
        assert_eq!((next.sequence, next.counted_since), (6, Some(1_000)));
    }

    /// A snapshot that contradicts itself would give one descriptor to two owners, one token
    /// to two sessions, or the number of a session that lives to the next one: a client would
    /// get the answers of another. The new main process refuses it, and the old one stays.
    ///
    /// To SEE THIS RED, drop one of these checks from `CommandHub::prepare_with_system`.
    #[test]
    fn a_snapshot_that_contradicts_itself_is_refused() {
        const TWICE: &str = "is assigned more than once";
        const RESERVED: &str = "uses reserved token";
        const DUPLICATE: &str = "duplicate";
        const NEXT: &str = "next-id counters collide";
        if let Err(refusal) = new_main_process(handed_over(|_| ())) {
            panic!("a snapshot as it should be is refused: {refusal}");
        }
        for (field, value, reason) in [
            ("command_socket_fd", "-1", "descriptor is negative"),
            ("events_socket_fd", "command_socket_fd", TWICE),
            ("clients/0/channel_fd", "command_socket_fd", TWICE),
            ("workers/0/channel_fd", "command_socket_fd", TWICE),
            ("workers/0/scm_fd", "command_socket_fd", TWICE),
            ("clients/0/token", "0", RESERVED),
            ("clients/0/token", "18446744073709551615", RESERVED),
            ("clients/0/token", "clients/1/token", DUPLICATE),
            ("clients/0/id", "clients/1/id", DUPLICATE),
            ("workers/0/token", "0", RESERVED),
            ("workers/0/token", "18446744073709551615", RESERVED),
            ("workers/0/token", "clients/0/token", DUPLICATE),
            ("workers/0/id", "workers/1/id", DUPLICATE),
            ("upgrade_client_token", "100", "is not live"),
            ("next_session_id", "4", NEXT),
            ("next_session_id", "18446744073709551615", NEXT),
            ("next_client_id", "1", NEXT),
            ("next_client_id", "4294967295", NEXT),
            ("next_worker_id", "8", NEXT),
            ("next_worker_id", "4294967295", NEXT),
            ("next_task_id", "18446744073709551615", NEXT),
        ] {
            let mut wire = handed_over(|_| ());
            let value = match value.parse::<serde_json::Number>() {
                Ok(number) => number.into(),
                Err(_) => field_of(&mut wire, value).to_owned(),
            };
            *field_of(&mut wire, field) = value.to_owned();
            let Err(refusal) = new_main_process(wire) else {
                panic!("{field} is taken as {value}");
            };
            let refusal = refusal.to_string();
            assert!(refusal.contains(reason), "{field}: {refusal}");
        }
    }

    #[test]
    fn candidate_preparation_refuses_legacy_listener_task_without_manifest() {
        for queued in [false, true] {
            let mut hub = create_test_hub();
            hub.server.config.command_buffer_size = DEFAULT_COMMAND_BUFFER_SIZE;
            hub.server.config.max_command_buffer_size = DEFAULT_MAX_COMMAND_BUFFER_SIZE;
            let (peer, accepted) = std::os::unix::net::UnixStream::pair().expect("client pair");
            accepted.set_nonblocking(true).expect("nonblocking client");
            hub.register_client(UnixStream::from_std(accepted));
            let client_token = *hub.clients.keys().next().expect("upgrade client");

            let mut wire =
                serde_json::to_value(hub.generate_upgrade_data(client_token).expect("snapshot"))
                    .expect("serialize snapshot");
            let task_map = if queued { "queued_tasks" } else { "tasks" };
            let task_id = hub.server.next_task_id;
            wire["snapshot"]["next_task_id"] = (task_id + 1).into();
            wire["snapshot"][task_map][task_id.to_string()] = serde_json::json!({
                "job": {
                    "UpgradeWorker": {
                        "client_token": client_token.0,
                        "progress": {
                            "RequestingListenSockets": {
                                "old_worker_token": client_token.0 + 1,
                                "old_worker_id": 7
                            }
                        },
                        "ok": usize::from(queued),
                        "errors": 0,
                        "responses": [],
                        "expected_responses": 1
                    }
                },
                "deadline": { "remaining_nanos": null }
            });

            let listener_fd = nix::unistd::dup(&hub.server.unix_listener)
                .expect("duplicate inherited command listener");
            let client_fd = nix::unistd::dup(&hub.clients[&client_token].channel.sock)
                .expect("duplicate inherited client channel");
            wire["snapshot"]["command_socket_fd"] = listener_fd.into_raw_fd().into();
            wire["snapshot"]["clients"][0]["channel_fd"] = client_fd.as_raw_fd().into();
            let data = serde_json::from_value(wire).expect("legacy task snapshot deserializes");

            match CommandHub::prepare_from_upgrade_data(data, None, Vec::new()) {
                Err(HubError::RestoreTask(TaskSnapshotError::MissingListenerHandoffManifest)) => {
                    // Task restoration precedes adoption of the client channel.
                    drop(client_fd);
                }
                Ok(paused) => {
                    // On success the paused hub owns the duplicate.
                    let _ = client_fd.into_raw_fd();
                    drop(paused);
                    panic!("candidate prepared a legacy listener task in {task_map}");
                }
                Err(error) => panic!("unexpected refusal for {task_map}: {error}"),
            }
            drop(peer);
        }
    }

    #[test]
    fn legacy_upgrade_preserves_stopping_worker_with_fresh_token_and_tick() {
        // No bind is needed: this test only exercises descriptor ownership and
        // mio registration, and some sandboxes forbid filesystem socket binds.
        // SAFETY: socket returns a uniquely owned descriptor on success.
        let listener_fd =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0) };
        assert!(
            listener_fd >= 0,
            "could not create test listener descriptor"
        );
        // SAFETY: ownership of the descriptor returned above transfers here.
        let listener = unsafe { UnixListener::from_raw_fd(listener_fd) };
        let (worker_channel, _worker_peer): (
            Channel<WorkerRequest, WorkerResponse>,
            Channel<WorkerResponse, WorkerRequest>,
        ) = Channel::generate_nonblocking(64, 512).expect("could not create worker channel");
        let channel_fd = worker_channel.sock.into_raw_fd();
        let (scm_socket, _scm_peer) =
            std::os::unix::net::UnixStream::pair().expect("could not create SCM socket pair");
        let scm_fd = scm_socket.into_raw_fd();

        let data = crate::command::upgrade::LegacyUpgradeData {
            command_socket_fd: listener.into_raw_fd(),
            config: Config {
                command_buffer_size: 64,
                max_command_buffer_size: 512,
                ..Config::default()
            },
            next_client_id: 3,
            next_session_id: 7,
            next_task_id: 5,
            next_worker_id: 11,
            workers: vec![crate::command::upgrade::LegacySerializedWorkerSession {
                channel_fd,
                pid: 4242,
                id: 9,
                run_state: RunState::Stopping,
                scm_fd,
            }],
            state: ConfigState::new(),
            boot_generation: 4,
        };

        let paused = CommandHub::prepare_from_legacy_upgrade_data(data)
            .expect("the legacy Hub should prepare without shared data I/O");
        assert_eq!(paused.workers.len(), 1);
        assert_eq!(paused.workers[0].token(), Token(7));
        assert!(paused.restored_session_ticks.contains(&Token(7)));
        assert!(paused.restored_worker_tokens.contains(&Token(7)));
        assert_eq!(paused.server.next_session_id, 8);

        let hub = paused
            .activate()
            .expect("parent exit should activate the prepared Hub");
        let worker = hub
            .server
            .workers
            .get(&Token(7))
            .expect("the draining legacy worker should survive the handoff");
        assert_eq!(worker.id, 9);
        assert_eq!(worker.run_state, RunState::Stopping);
        assert_eq!(hub.server.boot_generation, 4);
    }

    #[test]
    fn precommit_sigterm_probe_preserves_the_stop_byte_for_the_event_loop() {
        let (mut sender, receiver) = UnixStream::pair().expect("could not create signal pair");
        let mut hub = create_test_hub();
        hub.sigterm_receiver = Some(receiver);
        assert!(!hub.sigterm_pending().unwrap());
        sender.write_all(&[1]).expect("could not queue stop byte");

        assert!(hub.sigterm_pending().unwrap());
        assert!(
            hub.sigterm_pending().unwrap(),
            "the PREPARE gate must observe without consuming the stop intention"
        );

        let mut byte = [0u8; 1];
        hub.sigterm_receiver
            .as_mut()
            .expect("test SIGTERM receiver")
            .read_exact(&mut byte)
            .expect("normal event-loop path should still consume the byte");
        assert_eq!(byte, [1]);
        assert!(!hub.sigterm_pending().unwrap());
    }

    #[test]
    fn hub_snapshot_captures_active_queued_routes_clients_and_pending_audit() {
        #[derive(Debug)]
        struct TransferTask {
            client_token: Token,
            gatherer: DefaultGatherer,
        }
        impl GatheringTask for TransferTask {
            fn client_token(&self) -> Option<Token> {
                Some(self.client_token)
            }

            fn get_gatherer(&mut self) -> &mut dyn Gatherer {
                &mut self.gatherer
            }

            fn snapshot(
                &self,
                _timing: TaskSnapshotTiming,
            ) -> Result<TaskSnapshot, TaskSnapshotError> {
                Ok(TaskSnapshot::Request(Box::new(
                    crate::command::requests::RequestTaskSnapshot::QueryClusters {
                        client_token: self.client_token.0,
                        gatherer: self.gatherer.clone(),
                        main_process_response: None,
                    },
                )))
            }

            fn on_finish(
                self: Box<Self>,
                _server: &mut Server,
                _client: &mut OptionalClient,
                _timed_out: bool,
            ) {
            }
        }

        let dir = tempfile::tempdir().expect("could not create temp dir");
        let socket_path = dir.path().join("upgrade-snapshot.sock");
        let listener = UnixListener::bind(&socket_path).expect("could not bind socket");
        let config = Config {
            command_buffer_size: DEFAULT_COMMAND_BUFFER_SIZE,
            max_command_buffer_size: DEFAULT_MAX_COMMAND_BUFFER_SIZE,
            ..Config::default()
        };
        let mut hub = CommandHub::new(listener, None, config, "sozu".to_owned())
            .expect("could not create Hub");
        let (_peer, accepted) =
            std::os::unix::net::UnixStream::pair().expect("could not create client pair");
        accepted
            .set_nonblocking(true)
            .expect("could not make client nonblocking");
        hub.register_client(UnixStream::from_std(accepted));
        let client_token = *hub.clients.keys().next().expect("registered client token");
        hub.clients
            .get_mut(&client_token)
            .expect("registered client")
            .return_processing("already buffered");
        hub.server.event_subscribers.insert(client_token);
        hub.server.pending_audit_events.push_back(Event::default());

        let task = || TaskContainer {
            job: Box::new(TransferTask {
                client_token,
                gatherer: DefaultGatherer {
                    expected_responses: 1,
                    ..DefaultGatherer::default()
                },
            }),
            timeout: Some(Instant::now() + Duration::from_secs(30)),
        };
        hub.tasks.insert(2, task());
        hub.server.queued_tasks.insert(3, task());
        hub.server.in_flight.insert("worker-route".to_owned(), 2);
        hub.server.next_task_id = 4;

        let data = hub
            .generate_upgrade_data(client_token)
            .expect("complete Hub should snapshot");
        assert_eq!(
            data.counts(),
            crate::command::upgrade::UpgradeCounts {
                clients: 1,
                workers: 0,
                tasks: 2,
                routes: 1,
                buffered_bytes: data.counts().buffered_bytes,
                pending_requests: 0,
            }
        );
        assert!(data.counts().buffered_bytes > 0);
        assert_eq!(data.snapshot().event_subscribers, [client_token.0]);
        assert_eq!(data.snapshot().pending_audit_events.len(), 1);
        assert_eq!(data.snapshot().upgrade_client_token, client_token.0);

        let encoded = serde_json::to_vec(&data).expect("upgrade data should serialize");
        let decoded: UpgradeData =
            serde_json::from_slice(&encoded).expect("upgrade data should deserialize");
        assert_eq!(decoded.counts(), data.counts());
    }

    #[test]
    fn restored_queued_task_finishes_once_without_replaying_its_entrypoint() {
        let mut hub = create_test_hub();
        let (client_token, mut peer) = register_observable_client(&mut hub);
        let timing = TaskSnapshotTiming::now();
        let snapshot = TaskSnapshot::Request(Box::new(
            crate::command::requests::RequestTaskSnapshot::QueryClusters {
                client_token: client_token.0,
                gatherer: DefaultGatherer::default(),
                main_process_response: Some(ResponseContent::default()),
            },
        ));
        let encoded = serde_json::to_vec(&snapshot).expect("queued task should serialize");
        let restored: TaskSnapshot =
            serde_json::from_slice(&encoded).expect("queued task should deserialize");
        let restored = restored
            .restore(TaskRestoreTiming {
                now: timing.now,
                handoff_elapsed: Duration::ZERO,
            })
            .expect("queued task should restore without dispatch");

        hub.server.queued_tasks.insert(
            7,
            TaskContainer {
                job: restored,
                timeout: None,
            },
        );
        hub.server.next_task_id = 8;
        assert_eq!(
            hub.clients[&client_token].channel.back_buf.available_data(),
            0,
            "snapshot/restore itself must not run the task callback"
        );

        hub.finish_ready_tasks(Instant::now());
        hub.finish_ready_tasks(Instant::now());
        assert!(hub.tasks.is_empty() && hub.server.queued_tasks.is_empty());

        flush_client_responses(&mut hub, client_token, &mut peer);
        let response = peer
            .read_message()
            .expect("restored queued task should answer once");
        assert_eq!(response.status, ResponseStatus::Ok as i32);
        assert_eq!(response.message, "Successfully queried clusters");
        assert!(
            peer.read_message().is_err(),
            "a second task sweep must not execute the restored callback again"
        );
    }

    #[test]
    fn dispatched_stop_task_is_rejected_from_a_running_upgrade_snapshot() {
        for queued in [false, true] {
            let mut hub = create_test_hub();
            let (client_token, _peer) = register_observable_client(&mut hub);
            let task = TaskSnapshot::Request(Box::new(
                crate::command::requests::RequestTaskSnapshot::Stop {
                    client_token: Some(client_token.0),
                    gatherer: DefaultGatherer::default(),
                    hardness: false,
                },
            ))
            .restore(TaskRestoreTiming {
                now: Instant::now(),
                handoff_elapsed: Duration::ZERO,
            })
            .expect("Stop task should restore for the rejection fixture");
            let container = TaskContainer {
                job: task,
                timeout: None,
            };
            if queued {
                hub.server.queued_tasks.insert(7, container);
            } else {
                hub.tasks.insert(7, container);
            }
            hub.server.next_task_id = 8;

            let error = hub
                .generate_upgrade_data(client_token)
                .expect_err("a dispatched Stop task contradicts Running state");
            assert!(
                error.to_string().contains("stop task"),
                "unexpected rejection for queued={queued}: {error}"
            );
        }
    }

    /// Wait until the script that stands for a worker has made the file `started`.
    ///
    /// The main process learns that an `exec` failed only when the channel of
    /// the worker closes, so a test that answers in place of the worker does
    /// not notice it.
    fn wait_until_fixture_started(worker: Pid, started: &Path) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !started.exists() {
            assert_eq!(
                waitpid(worker, Some(WaitPidFlag::WNOHANG)),
                Ok(WaitStatus::StillAlive),
                "the fake worker ended before it ran its script"
            );
            assert!(
                Instant::now() < deadline,
                "the fake worker did not run its script"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn restored_ready_upgrade_worker_phase_one_runs_its_callback_once() {
        let mut hub = create_test_hub();
        hub.server.config.command_buffer_size = DEFAULT_COMMAND_BUFFER_SIZE;
        hub.server.config.max_command_buffer_size = DEFAULT_MAX_COMMAND_BUFFER_SIZE;
        // `Config::default()` has a zero worker timeout: a readiness task would
        // expire in the same synthetic sweep. The manually driven ACK needs a
        // deadline that outlasts the start of the fake worker.
        hub.server.config.worker_timeout = 60;
        let dir = tempfile::tempdir().expect("could not create fake worker directory");
        let executable = dir.path().join("fake-sozu-worker");
        let started = dir.path().join("fake-sozu-worker.started");
        let script = dir.path().join("fake-sozu-worker.txt");
        std::fs::write(&script, "#!/bin/sh\n: > \"$0.started\"\nexec sleep 30\n")
            .expect("could not write fake worker executable");
        install_executable(&script, &executable)
            .expect("could not make fake worker executable runnable");
        hub.server.executable_path = executable.to_string_lossy().into_owned();

        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (main_sock, _worker_sock) = UnixStream::pair().expect("could not create worker pair");
        let main_channel: Channel<WorkerRequest, WorkerResponse> = Channel::new(
            main_sock,
            DEFAULT_COMMAND_BUFFER_SIZE,
            DEFAULT_MAX_COMMAND_BUFFER_SIZE,
        );
        let (scm_owner, scm_peer) =
            std::os::unix::net::UnixStream::pair().expect("could not create worker scm pair");
        // The main process closes it.
        let main_scm = ScmSocket::new(scm_owner.into_raw_fd()).expect("could not create main SCM");
        let peer_scm = ScmSocket::new(scm_peer.as_raw_fd()).expect("could not create peer SCM");
        hub.server
            .register_worker(7, 0, main_channel, main_scm)
            .expect("old worker should register");
        hub.server.next_worker_id = 8;
        let old_worker_token = hub
            .server
            .workers
            .iter()
            .find_map(|(token, worker)| (worker.id == 7).then_some(*token))
            .expect("old worker token");
        // The fixture models a worker that already answered its initial
        // `Status`: sessions are registered `NotAnswering`.
        hub.server
            .workers
            .get_mut(&old_worker_token)
            .expect("old worker session")
            .run_state = RunState::Running;
        peer_scm
            .send_listeners(&Listeners::default())
            .expect("old worker should return its empty listener set");

        let snapshot: TaskSnapshot = serde_json::from_value(serde_json::json!({
            "UpgradeWorker": {
                "client_token": client_token.0,
                "progress": {
                    "RequestingListenSockets": {
                        "old_worker_token": old_worker_token.0,
                        "old_worker_id": 7,
                        "manifest": [[], [], [], []]
                    }
                },
                "ok": 1,
                "errors": 0,
                "responses": [],
                "expected_responses": 1
            }
        }))
        .expect("phase-one task snapshot should deserialize");
        let restored = snapshot
            .restore(TaskRestoreTiming {
                now: Instant::now(),
                handoff_elapsed: Duration::ZERO,
            })
            .expect("phase-one task should restore without running its callback");
        hub.server.queued_tasks.insert(
            11,
            TaskContainer {
                job: restored,
                timeout: None,
            },
        );
        hub.server.next_task_id = 12;
        assert_eq!(hub.server.workers.len(), 1);
        assert_eq!(hub.server.next_worker_id, 8);
        assert_eq!(
            hub.clients[&client_token].channel.back_buf.available_data(),
            0,
            "PREPARED restore must not receive listeners or launch a worker"
        );

        hub.finish_ready_tasks(Instant::now());
        assert_eq!(hub.server.next_worker_id, 9);
        assert_eq!(hub.server.workers.len(), 2);
        assert_eq!(hub.server.queued_tasks.len(), 1);
        assert_eq!(hub.tasks.len(), 0);
        let replacement = hub
            .server
            .workers
            .values()
            .find_map(|worker| (worker.id == 8).then_some(Pid::from_raw(worker.pid)))
            .expect("replacement worker should be registered");
        wait_until_fixture_started(replacement, &started);
        // The replacement has not confirmed readiness: the old worker keeps
        // serving, the new one is NotAnswering, and the client has no terminal
        // success. An in-flight readiness task must refuse an upgrade snapshot.
        assert_eq!(
            hub.server.workers[&old_worker_token].run_state,
            RunState::Running,
            "the old worker must not stop before the replacement is ready"
        );
        let pending_new_state = hub
            .server
            .workers
            .values()
            .find(|worker| worker.id == 8)
            .map(|worker| worker.run_state);
        assert_eq!(pending_new_state, Some(RunState::NotAnswering));
        flush_client_responses(&mut hub, client_token, &mut client_peer);
        let launched = client_peer
            .read_message()
            .expect("phase one should report the launched worker");
        assert!(launched.message.contains("Launched a new worker with id 8"));
        assert!(
            client_peer.read_message().is_err(),
            "no drain message nor terminal success before readiness is confirmed"
        );
        let snapshot_error = hub
            .generate_upgrade_data(client_token)
            .expect_err("a pending readiness task must refuse to snapshot");
        assert!(
            snapshot_error
                .to_string()
                .contains("has not confirmed it is ready"),
            "unexpected snapshot refusal: {snapshot_error}"
        );
        assert!(
            hub.server.in_flight.keys().all(|id| !id.starts_with("7-")),
            "no SoftStop may be in flight for the old worker before readiness"
        );
        let readiness_id = hub
            .server
            .in_flight
            .keys()
            .find(|id| id.starts_with("8-"))
            .cloned()
            .expect("the initial Status of the replacement should be in flight");
        assert!(readiness_id.ends_with("-0"), "unexpected id {readiness_id}");

        // A Processing answer, or a terminal answer to another request, is not
        // the readiness proof.
        for (status, id) in [
            (ResponseStatus::Processing, readiness_id.clone()),
            (ResponseStatus::Ok, "8-999-0".to_owned()),
        ] {
            hub.handle_worker_response(
                8,
                WorkerResponse {
                    id,
                    status: status.into(),
                    message: String::new(),
                    content: None,
                },
            );
        }
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(
            hub.server.workers[&old_worker_token].run_state,
            RunState::Running
        );
        assert_eq!(
            hub.server
                .workers
                .values()
                .find(|worker| worker.id == 8)
                .map(|worker| worker.run_state),
            Some(RunState::NotAnswering),
            "an uncorrelated answer must not promote the replacement"
        );

        hub.handle_worker_response(
            8,
            WorkerResponse {
                id: readiness_id,
                status: ResponseStatus::Ok.into(),
                message: String::new(),
                content: None,
            },
        );
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(
            hub.server.next_worker_id, 9,
            "a later task sweep must not launch the replacement worker twice"
        );
        assert_eq!(hub.server.workers.len(), 2);
        assert_eq!(
            hub.server
                .workers
                .values()
                .find(|worker| worker.id == 8)
                .map(|worker| worker.run_state),
            Some(RunState::Running)
        );
        assert_eq!(
            hub.server.workers[&old_worker_token].run_state,
            RunState::Stopping,
            "the old worker stops only after the replacement is Running"
        );
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(hub.tasks.len(), 1, "phase two should now be active");
        assert!(hub.server.queued_tasks.is_empty());

        flush_client_responses(&mut hub, client_token, &mut client_peer);
        let second = client_peer
            .read_message()
            .expect("phase two should report the old worker drain");
        assert!(second.message.contains("Soft stopping worker with id 7"));
        assert!(
            client_peer.read_message().is_err(),
            "phase-one callback messages must not be duplicated"
        );

        let (new_token, new_pid) = hub
            .server
            .workers
            .iter()
            .find_map(|(token, worker)| (worker.id == 8).then_some((*token, worker.pid)))
            .expect("replacement worker should be registered");
        hub.server.close_worker(&new_token);
        let _ = nix::sys::wait::waitpid(Pid::from_raw(new_pid), None);
        let worker = hub
            .server
            .workers
            .remove(&new_token)
            .expect("replacement worker should still be registered");
        worker
            .close_descriptors()
            .expect("replacement worker descriptors should close");
    }

    /// Everything the master queued for a test worker, in order.
    fn drain_worker_requests(
        server: &mut Server,
        worker_side: &mut Channel<WorkerResponse, WorkerRequest>,
    ) -> Vec<WorkerRequest> {
        for worker in server.workers.values_mut() {
            worker.update_readiness(Ready::WRITABLE);
            let _ = worker.ready();
        }
        worker_side.handle_events(Ready::READABLE);
        crate::command::sessions::extract_messages(worker_side)
    }

    fn worker_state(server: &Server, worker_id: WorkerId) -> Option<RunState> {
        server
            .workers
            .values()
            .find(|worker| worker.id == worker_id)
            .map(|worker| worker.run_state)
    }

    fn status_answer(id: &str, status: ResponseStatus) -> WorkerResponse {
        WorkerResponse {
            id: id.to_owned(),
            status: status.into(),
            message: String::new(),
            content: None,
        }
    }

    struct LegacyReplacementFixture {
        hub: CommandHub,
        source_peer: Channel<WorkerResponse, WorkerRequest>,
        _source_scm: OwnedFd,
        replacement_token: Token,
        child: Pid,
    }

    impl Drop for LegacyReplacementFixture {
        fn drop(&mut self) {
            let recorded_pid = self
                .hub
                .server
                .workers
                .get(&self.replacement_token)
                .map(|worker| worker.pid);
            if recorded_pid == Some(self.child.as_raw())
                && waitpid(self.child, Some(WaitPidFlag::WNOHANG)) == Ok(WaitStatus::StillAlive)
            {
                kill_and_reap_child(self.child.as_raw(), "test replacement");
            }
        }
    }

    impl LegacyReplacementFixture {
        fn timed_out() -> Self {
            use sozu_command_lib::config::{ConfigBuilder, FileConfig};

            let mut hub = create_test_hub();
            hub.server.config = ConfigBuilder::new(
                FileConfig {
                    max_connections: Some(16),
                    min_buffers: Some(4),
                    max_buffers: Some(32),
                    worker_timeout: Some(1),
                    ..Default::default()
                },
                "",
            )
            .into_config()
            .expect("worker config");

            let dir = tempfile::tempdir().expect("worker wrapper directory");
            let wrapper = dir.path().join("worker");
            let script = dir.path().join("worker.txt");
            let executable = std::env::current_exe().expect("test executable");
            let executable = executable.to_string_lossy().replace('\'', "'\"'\"'");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nexport SOZU_TEST_LEGACY_WORKER_ARGS=\"$*\"\nexec '{executable}' --exact {}\n",
                    concat!(module_path!(), "::legacy_replacement_denies_incomplete_fanout")
                        .split_once("::")
                        .expect("libtest module path")
                        .1,
                ),
            )
            .expect("write worker wrapper");
            install_executable(&script, &wrapper).expect("make worker wrapper executable");
            hub.server.executable_path = wrapper.to_string_lossy().into_owned();
            let (upgrade_client, _upgrade_peer) = register_observable_client(&mut hub);
            let (mut source_peer, source_scm, scm_peer) = listener_handoff_test_worker(&mut hub);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("source listener");
            listener
                .set_nonblocking(true)
                .expect("worker listener is nonblocking");
            let socket_address = listener.local_addr().expect("source address");
            let address = add_active_http_listener(&mut hub, socket_address.port());

            let (server, client) = hub.get_client_mut(&upgrade_client).expect("upgrade client");
            server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
            let order = next_listener_handoff_order(&mut hub, &mut source_peer);
            assert!(matches!(
                order.content.request_type,
                Some(RequestType::ReturnListenSockets(_))
            ));
            ScmSocket::new(scm_peer.as_raw_fd())
                .expect("source SCM")
                .send_listeners(&Listeners {
                    http: vec![(address.into(), listener.as_raw_fd())],
                    ..Default::default()
                })
                .expect("transfer the source's only listener");
            drop(listener);
            hub.handle_worker_response(7, status_answer(&order.id, ResponseStatus::Ok));
            hub.finish_ready_tasks(Instant::now());
            let replacement = hub
                .server
                .get_active_worker_by_id(8)
                .expect("launched child");
            let mut fixture = Self {
                replacement_token: replacement.token,
                child: Pid::from_raw(replacement.pid),
                hub,
                source_peer,
                _source_scm: source_scm,
            };

            let status = fixture.read_child_reply();
            assert_eq!(status.status(), ResponseStatus::Ok, "{status:?}");
            assert!(status.id.starts_with("8-") && status.id.ends_with("-0"));
            let probe = || {
                let timeout = Duration::from_secs(3);
                let mut probe = std::net::TcpStream::connect_timeout(&socket_address, timeout)
                    .expect("connect to the inherited listener");
                probe
                    .set_read_timeout(Some(timeout))
                    .expect("probe timeout");
                probe
                    .write_all(b"GET / HTTP/1.1\r\nHost: test.example\r\nConnection: close\r\n\r\n")
                    .expect("send request to replacement");
                let mut response = String::new();
                probe.read_to_string(&mut response).expect("HTTP response");
                assert!(response.starts_with("HTTP/1.1 404"), "{response}");
            };
            probe();
            DENIED_WORKER_KILL.with(|denied| denied.set(Some(fixture.child.as_raw())));
            // The real child returned Status and served HTTP. Hold its reply
            // out of dispatch until the supervisor's readiness deadline passes.
            fixture
                .hub
                .finish_ready_tasks(Instant::now() + Duration::from_secs(2));
            assert_eq!(
                worker_state(&fixture.hub.server, 8),
                Some(RunState::Stopped)
            );
            assert!(!fixture.hub.server.workers[&fixture.replacement_token].process_stop_proven);
            fixture.hub.handle_worker_response(8, status);
            probe();
            fixture
        }

        fn read_child_reply(&mut self) -> WorkerResponse {
            read_replacement_reply(&mut self.hub, self.replacement_token)
        }

        fn end_child(child: Pid) {
            assert_eq!(
                waitpid(child, Some(WaitPidFlag::WNOHANG)),
                Ok(WaitStatus::StillAlive)
            );
            kill(child, Signal::SIGKILL).expect("end the test child's wait");
        }
    }

    fn read_replacement_reply(hub: &mut CommandHub, token: Token) -> WorkerResponse {
        let child = hub.server.workers.get_mut(&token).expect("replacement");
        child.update_readiness(Ready::WRITABLE);
        if child.channel.back_buf.available_data() > 0 {
            child.channel.writable().expect("flush the child order");
        }
        // Bounded read on the test driver only. No reply is routed until
        // the test explicitly hands it to the supervisor.
        child.channel.blocking().expect("blocking test read");
        let reply = child
            .channel
            .read_message_blocking_timeout(Some(Duration::from_secs(3)));
        child
            .channel
            .nonblocking()
            .expect("restore nonblocking I/O");
        reply.expect("real child acknowledgement")
    }

    #[test]
    fn legacy_replacement_denies_incomplete_fanout() {
        use clap::Parser;
        use sozu_command_lib::proto::command::{CloseSessions, MetricDetail, SetMetricDetail};

        if let Ok(args) = std::env::var("SOZU_TEST_LEGACY_WORKER_ARGS") {
            let args = crate::cli::Args::parse_from(
                std::iter::once("sozu").chain(args.split_ascii_whitespace()),
            );
            let crate::cli::SubCmd::Worker {
                id,
                fd,
                scm,
                configuration_state_fd,
                command_buffer_size,
                max_command_buffer_size,
                listener_scm_batches,
                paused_listener_transfer,
            } = args.cmd
            else {
                panic!("only the worker entry point is used");
            };
            assert!(!listener_scm_batches && paused_listener_transfer.is_none());
            // SAFETY: the worker wrapper inherited this open command fd from
            // the supervisor. Keep a separate owner through the worker call.
            let command = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }
                .try_clone_to_owned()
                .expect("duplicate the inherited command socket");
            crate::worker::begin_worker_process(
                fd,
                scm,
                configuration_state_fd,
                id,
                command_buffer_size,
                max_command_buffer_size.unwrap_or(DEFAULT_MAX_COMMAND_BUFFER_SIZE),
                ListenerBootstrap::default(),
            )
            .expect("run headerless replacement");
            // A concurrent test fork may hold another copy of this endpoint.
            // Send EOF explicitly after the real stop acknowledgement, then
            // hold process exit so the supervisor must still check waitpid.
            std::os::unix::net::UnixStream::from(command)
                .shutdown(Shutdown::Both)
                .expect("close the stopped worker's command stream");
            loop {
                std::thread::park();
            }
        }

        let mut fixture = LegacyReplacementFixture::timed_out();
        let hub = &mut fixture.hub;
        let (token, mut peer) = register_observable_client(hub);
        for request in [
            RequestType::SetMaxConnectionsPerIp(37),
            RequestType::CloseSessions(CloseSessions {
                cluster_id: "service".to_owned(),
                ..Default::default()
            }),
            RequestType::SetMetricDetail(SetMetricDetail {
                client_id: "dashboard".to_owned(),
                detail: Some(MetricDetail::DetailBackend.into()),
                ttl_seconds: Some(60),
                ..Default::default()
            }),
            RequestType::UpgradeWorker(8),
        ] {
            let (server, client) = hub.get_client_mut(&token).unwrap();
            server.handle_client_request(client, request.to_owned().into());
            flush_client_responses(hub, token, &mut peer);
            let reply = peer.read_message().expect("admission response");
            assert_eq!(
                reply.status(),
                ResponseStatus::Failure,
                "{request:?}: {reply:?}"
            );
            assert!(reply.message.contains("replacement worker"), "{reply:?}");
            assert!(drain_worker_requests(&mut hub.server, &mut fixture.source_peer).is_empty());
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        while let Some(delay) = hub.next_poll_timeout(Instant::now()) {
            assert!(Instant::now() < deadline, "the failed fence must answer");
            std::thread::sleep(delay.max(Duration::from_millis(1)));
            hub.finish_ready_tasks(Instant::now());
        }
        assert_eq!(hub.live_task_count(), 0);
        assert!(matches!(
            hub.generate_upgrade_data(token),
            Err(HubError::RestoreTask(
                TaskSnapshotError::ListenerHandoffInFlight
            ))
        ));
        assert!(drain_worker_requests(&mut hub.server, &mut fixture.source_peer).is_empty());
        let unfenced = hub.unsettled().unfenced_replacements;
        assert_eq!(unfenced, BTreeMap::from([(7, 8)]));

        let (server, client) = hub.get_client_mut(&token).unwrap();
        server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
        assert!(hub.server.worker_upgrade_in_flight(7));
        assert!(hub.unsettled().unfenced_replacements.is_empty());
        assert!(drain_worker_requests(&mut hub.server, &mut fixture.source_peer).is_empty());

        LegacyReplacementFixture::end_child(fixture.child);
        hub.wait_for_test_replacement_fence(7);
        assert_eq!(hub.server.workers[&fixture.replacement_token].pid, 0);
        let restore = next_listener_handoff_order(hub, &mut fixture.source_peer);
        assert!(matches!(
            restore.content.request_type,
            Some(RequestType::ActivateListener(_))
        ));
        hub.handle_worker_response(7, status_answer(&restore.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        assert!(!hub.server.listener_handoff_has_fanout_gap());

        let (server, client) = hub.get_client_mut(&token).unwrap();
        server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
        assert!(matches!(
            next_listener_handoff_order(hub, &mut fixture.source_peer)
                .content
                .request_type,
            Some(RequestType::ReturnListenSockets(_))
        ));
    }

    #[test]
    fn legacy_replacement_shutdown_waits_for_the_exact_child_exit() {
        use sozu_command_lib::proto::command::HardStop;

        assert_legacy_replacement_shutdown_waits_for_exit(RequestType::HardStop(HardStop {}));
    }

    #[test]
    fn legacy_replacement_soft_stop_waits_for_the_exact_child_exit() {
        assert_legacy_replacement_shutdown_waits_for_exit(RequestType::SoftStop(SoftStop {}));
    }

    fn assert_legacy_replacement_shutdown_waits_for_exit(stop: RequestType) {
        let mut fixture = LegacyReplacementFixture::timed_out();
        let (token, mut peer) = register_observable_client(&mut fixture.hub);
        let (server, client) = fixture.hub.get_client_mut(&token).unwrap();
        server.handle_client_request(client, stop.to_owned().into());
        let source_stop = drain_worker_requests(&mut fixture.hub.server, &mut fixture.source_peer)
            .into_iter()
            .find(|order| order.content.request_type.as_ref() == Some(&stop))
            .expect("stop is sent to the source");
        fixture
            .hub
            .handle_worker_response(7, status_answer(&source_stop.id, ResponseStatus::Ok));
        fixture.hub.finish_ready_tasks(Instant::now());
        assert_eq!(
            fixture.hub.server.run_state,
            ServerState::WorkersStopping,
            "shutdown cannot finish while the omitted child still serves"
        );
        let mut progress_count = 1;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut child_stop = fixture.read_child_reply();
        while child_stop.status() == ResponseStatus::Processing {
            assert!(matches!(stop, RequestType::SoftStop(_)));
            assert!(Instant::now() < deadline, "soft stop owes a terminal reply");
            let request_id = child_stop.id.to_owned();
            fixture.hub.handle_worker_response(8, child_stop);
            progress_count += 1;
            child_stop = fixture.read_child_reply();
            assert_eq!(child_stop.id, request_id);
        }
        assert_eq!(child_stop.status(), ResponseStatus::Ok);
        fixture.hub.handle_worker_response(8, child_stop);
        let child_channel = &mut fixture
            .hub
            .server
            .workers
            .get_mut(&fixture.replacement_token)
            .unwrap()
            .channel;
        wait_for_eof(&mut child_channel.sock, "replacement command channel")
            .expect("real command EOF");
        fixture
            .hub
            .on_worker_channel_closed(&fixture.replacement_token, 8);
        fixture.hub.finish_ready_tasks(Instant::now());
        flush_client_responses(&mut fixture.hub, token, &mut peer);
        let replies = crate::command::sessions::extract_messages(&mut peer);
        assert_eq!(
            replies.iter().map(Response::status).collect::<Vec<_>>(),
            vec![ResponseStatus::Processing; progress_count],
            "a stop ACK and command EOF are insufficient"
        );
        assert_eq!(fixture.hub.server.run_state, ServerState::WorkersStopping);

        LegacyReplacementFixture::end_child(fixture.child);
        assert_eq!(
            next_stop_response(&mut fixture.hub, token, &mut peer).status(),
            ResponseStatus::Ok
        );
        assert_eq!(fixture.hub.server.run_state, ServerState::Stopping);
        assert_eq!(
            fixture.hub.server.workers[&fixture.replacement_token].pid,
            0
        );
        assert_eq!(
            waitpid(fixture.child, Some(WaitPidFlag::WNOHANG)),
            Err(Errno::ECHILD)
        );
    }

    /// `upgrade --worker` at its readiness stage: worker 7 serves (a positive
    /// owned child), worker 8 is the `NotAnswering` replacement (another owned
    /// child, so a fence has a real target), worker 9 is an unrelated
    /// `NotAnswering` one. No PID 0 reaches a fence.
    struct UpgradeReadinessFixture {
        hub: CommandHub,
        client_token: Token,
        client_peer: Channel<Request, Response>,
        old_token: Token,
        readiness_id: String,
        old_side: Channel<WorkerResponse, WorkerRequest>,
        old_child: OwnedChild,
        new_child: OwnedChild,
        _scm: Vec<std::os::unix::net::UnixStream>,
        _other_side: Channel<WorkerResponse, WorkerRequest>,
        _new_side: Channel<WorkerResponse, WorkerRequest>,
    }

    fn upgrade_readiness_fixture() -> UpgradeReadinessFixture {
        let mut hub = create_test_hub();
        // `Config::default()` is zero and would expire in the same synthetic
        // sweep; one second gives the manually driven ACK a positive deadline.
        hub.server.config.worker_timeout = 1;
        let (client_token, client_peer) = register_observable_client(&mut hub);
        let spawn = || {
            OwnedChild(
                std::process::Command::new("sleep")
                    .arg("120")
                    .spawn()
                    .expect("could not spawn the stand-in worker process"),
            )
        };
        let (old_child, new_child) = (spawn(), spawn());

        let (old_side, old_scm) = register_test_worker(&mut hub.server, 7, 4096, 65536);
        let (new_side, new_scm) = register_test_worker(&mut hub.server, 8, 4096, 65536);
        let (other_side, other_scm) = register_test_worker(&mut hub.server, 9, 4096, 65536);
        let old_token = hub
            .server
            .workers
            .iter()
            .find_map(|(token, worker)| (worker.id == 7).then_some(*token))
            .expect("old worker token");
        for worker in hub.server.workers.values_mut() {
            match worker.id {
                // The old worker already answered its own initial `Status`.
                7 => {
                    worker.run_state = RunState::Running;
                    worker.pid = old_child.0.id() as pid_t;
                }
                8 => worker.pid = new_child.0.id() as pid_t,
                _ => {}
            }
        }

        hub.server.retain_listener_handoff_replacement(7, 8, None);
        let task_id = hub.server.new_task(
            crate::command::upgrade::awaiting_readiness_task(client_token, old_token, 7, 8, None),
            Timeout::Default,
        );
        hub.server.scatter_on_matching(
            RequestType::Status(Status {}).into(),
            task_id,
            0,
            &|worker| worker.id == 8 && worker.run_state == RunState::NotAnswering,
        );
        let readiness_id = hub
            .server
            .in_flight
            .keys()
            .next()
            .cloned()
            .expect("the initial Status of the replacement is in flight");
        assert_eq!(hub.server.in_flight.len(), 1);
        assert!(readiness_id.starts_with("8-") && readiness_id.ends_with("-0"));

        UpgradeReadinessFixture {
            hub,
            client_token,
            client_peer,
            old_token,
            readiness_id,
            old_side,
            old_child,
            new_child,
            _scm: vec![old_scm, new_scm, other_scm],
            _other_side: other_side,
            _new_side: new_side,
        }
    }

    impl UpgradeReadinessFixture {
        /// The upgrade is refused: the replacement never ran and was
        /// terminated, the old worker still serves and was never told to
        /// stop, and the client got exactly one terminal failure.
        fn assert_refused(&mut self) {
            self.hub.wait_for_test_replacement_fence(7);
            assert_eq!(
                waitpid(
                    Pid::from_raw(self.new_child.0.id() as pid_t),
                    Some(WaitPidFlag::WNOHANG)
                ),
                Err(Errno::ECHILD),
                "the supervisor reaped the fenced replacement"
            );
            assert_eq!(worker_state(&self.hub.server, 8), Some(RunState::Stopped));
            assert_eq!(
                self.hub.server.workers[&self.old_token].run_state,
                RunState::Running
            );
            assert!(
                self.old_child.0.try_wait().expect("try_wait").is_none(),
                "the old worker process must be untouched"
            );
            assert!(
                drain_worker_requests(&mut self.hub.server, &mut self.old_side).is_empty(),
                "no SoftStop nor activation may reach the old worker"
            );
            assert!(
                self.hub.server.is_worker_reachable(7),
                "the old worker still takes orders"
            );
            assert!(self.hub.server.in_flight.is_empty());
            assert!(self.hub.tasks.is_empty() && self.hub.server.queued_tasks.is_empty());
            flush_client_responses(&mut self.hub, self.client_token, &mut self.client_peer);
            let response = self
                .client_peer
                .read_message()
                .expect("the client must get a terminal answer");
            assert_eq!(
                response.status,
                ResponseStatus::Failure as i32,
                "{response:?}"
            );
            assert!(response.message.contains("keeps serving"), "{response:?}");
            assert!(self.client_peer.read_message().is_err());
        }
    }

    #[test]
    fn upgrade_readiness_failure_fences_the_replacement_and_keeps_the_old_worker() {
        let mut fixture = upgrade_readiness_fixture();
        let id = fixture.readiness_id.clone();
        fixture
            .hub
            .handle_worker_response(8, status_answer(&id, ResponseStatus::Failure));
        assert_ne!(
            worker_state(&fixture.hub.server, 8),
            Some(RunState::Running)
        );
        fixture.hub.finish_ready_tasks(Instant::now());
        fixture.assert_refused();
    }

    /// Phase one of `upgrade --worker` takes every listening socket away from
    /// the old worker for good (`ReturnListenSockets` leaves it with none),
    /// and the replacement that held the only copy has just been fenced. An
    /// abort that tells the client "the old worker keeps serving" therefore
    /// has to make the old worker listen again: it must be sent an
    /// `ActivateListener` for every listener the state holds as active.
    #[test]
    fn upgrade_readiness_failure_makes_the_old_worker_listen_again() {
        use sozu_command_lib::{
            config::ListenerBuilder,
            proto::command::{ActivateListener, ListenerType},
        };

        let mut fixture = upgrade_readiness_fixture();
        let address = SocketAddress::new_v4(127, 0, 0, 1, 8089);
        let listener = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("default HTTP listener config");
        for request in [
            RequestType::AddHttpListener(listener),
            RequestType::ActivateListener(ActivateListener {
                address,
                proxy: ListenerType::Http.into(),
                from_scm: false,
                interface: None,
            }),
        ] {
            fixture
                .hub
                .server
                .state
                .dispatch(&request.into())
                .expect("the state should hold an active listener");
        }
        assert_eq!(
            fixture.hub.server.state.generate_activate_requests().len(),
            1
        );

        let id = fixture.readiness_id.clone();
        fixture
            .hub
            .handle_worker_response(8, status_answer(&id, ResponseStatus::Failure));
        fixture.hub.finish_ready_tasks(Instant::now());

        // the abort ran: the replacement was fenced and the old worker was
        // kept. When the client gets its answer is left to the fix, which may
        // wait for the old worker to confirm it listens again.
        assert_eq!(
            worker_state(&fixture.hub.server, 8),
            Some(RunState::Stopped)
        );
        assert_eq!(
            fixture.hub.server.workers[&fixture.old_token].run_state,
            RunState::Running
        );

        fixture.hub.wait_for_test_replacement_fence(7);
        let to_old = drain_worker_requests(&mut fixture.hub.server, &mut fixture.old_side);
        let reactivated = to_old.iter().any(|request| {
            matches!(
                &request.content.request_type,
                Some(RequestType::ActivateListener(activate))
                    if activate.address == address
                        && activate.proxy == i32::from(ListenerType::Http)
            )
        });
        assert!(
            reactivated,
            "the old worker gave its listening sockets away and the replacement that held \
             them is dead: it must be told to listen again, but it was sent {to_old:?}"
        );
    }

    /// An HTTP listener the state holds as active, as the main process does
    /// for a listener whose socket the old worker gave away in phase one.
    fn add_active_http_listener(hub: &mut CommandHub, port: u16) -> SocketAddress {
        use sozu_command_lib::{
            config::ListenerBuilder,
            proto::command::{ActivateListener, ListenerType},
        };

        let address = SocketAddress::new_v4(127, 0, 0, 1, port);
        let listener = ListenerBuilder::new_http(address)
            .to_http(None)
            .expect("default HTTP listener config");
        for request in [
            RequestType::AddHttpListener(listener),
            RequestType::ActivateListener(ActivateListener {
                address,
                proxy: ListenerType::Http.into(),
                from_scm: false,
                interface: None,
            }),
        ] {
            hub.server
                .state
                .dispatch(&request.into())
                .expect("the state should hold an active listener");
        }
        address
    }

    /// The `ActivateListener` requests the old worker (worker 7) was sent.
    fn reactivation_requests(fixture: &mut UpgradeReadinessFixture) -> Vec<WorkerRequest> {
        fixture.hub.wait_for_test_replacement_fence(7);
        drain_worker_requests(&mut fixture.hub.server, &mut fixture.old_side)
            .into_iter()
            .filter(|request| {
                matches!(
                    request.content.request_type,
                    Some(RequestType::ActivateListener(_))
                )
            })
            .collect()
    }

    /// Every message the client got since the last read, oldest first.
    fn client_messages(fixture: &mut UpgradeReadinessFixture) -> Vec<Response> {
        flush_client_responses(
            &mut fixture.hub,
            fixture.client_token,
            &mut fixture.client_peer,
        );
        let mut messages = Vec::new();
        while let Ok(message) = fixture.client_peer.read_message() {
            messages.push(message);
        }
        messages
    }

    #[test]
    fn upgrade_readiness_failure_waits_for_the_old_worker_to_listen_again_before_answering() {
        let mut fixture = upgrade_readiness_fixture();
        add_active_http_listener(&mut fixture.hub, 8091);
        let id = fixture.readiness_id.clone();
        fixture
            .hub
            .handle_worker_response(8, status_answer(&id, ResponseStatus::Failure));
        fixture.hub.finish_ready_tasks(Instant::now());

        let requests = reactivation_requests(&mut fixture);
        assert_eq!(requests.len(), 1, "{requests:?}");
        let before = client_messages(&mut fixture);
        assert!(
            before
                .iter()
                .all(|message| message.status == ResponseStatus::Processing as i32),
            "no terminal answer before the old worker confirmed: {before:?}"
        );
        assert_eq!(fixture.hub.server.in_flight.len(), 1);

        fixture
            .hub
            .handle_worker_response(7, status_answer(&requests[0].id, ResponseStatus::Ok));
        fixture.hub.finish_ready_tasks(Instant::now());

        let after = client_messages(&mut fixture);
        assert_eq!(after.len(), 1, "exactly one terminal answer: {after:?}");
        assert_eq!(after[0].status, ResponseStatus::Failure as i32, "{after:?}");
        assert!(
            after[0].message.contains("never confirmed it was ready")
                && after[0].message.contains("listens again and keeps serving"),
            "{after:?}"
        );
        assert!(fixture.hub.server.in_flight.is_empty());
        assert!(fixture.hub.tasks.is_empty() && fixture.hub.server.queued_tasks.is_empty());
        assert_eq!(
            fixture.hub.server.workers[&fixture.old_token].run_state,
            RunState::Running
        );
    }

    /// The client that upgrades a worker is told why the new one does not start.
    ///
    /// TO SEE THIS RED: in `UpgradeWorkerTask::on_message`
    /// (`crates/bin/src/command/upgrade.rs`), delete the call of
    /// `Server::note_start_refusal`.
    #[test]
    fn a_failed_worker_upgrade_says_why_the_new_worker_does_not_start() {
        let mut fixture = upgrade_readiness_fixture();
        let id = fixture.readiness_id.clone();
        let refusal = WorkerResponse::error(id, "no way to bind");
        fixture.hub.handle_worker_response(8, refusal);
        fixture.hub.finish_ready_tasks(Instant::now());
        for request in reactivation_requests(&mut fixture) {
            let listens = status_answer(&request.id, ResponseStatus::Ok);
            fixture.hub.handle_worker_response(7, listens);
        }
        fixture.hub.finish_ready_tasks(Instant::now());

        let answers = client_messages(&mut fixture);
        let last = answers.last().expect("the client is answered");
        assert_eq!(last.status, ResponseStatus::Failure as i32, "{last:?}");
        let said = "never confirmed it was ready (rejected: no way to bind)";
        assert!(last.message.contains(said), "{}", last.message);
    }

    #[test]
    fn upgrade_readiness_failure_does_not_claim_the_old_worker_serves_when_it_cannot_listen() {
        let mut fixture = upgrade_readiness_fixture();
        add_active_http_listener(&mut fixture.hub, 8092);
        let id = fixture.readiness_id.clone();
        fixture
            .hub
            .handle_worker_response(8, status_answer(&id, ResponseStatus::Failure));
        fixture.hub.finish_ready_tasks(Instant::now());
        let requests = reactivation_requests(&mut fixture);
        assert_eq!(requests.len(), 1, "{requests:?}");

        let mut refusal = status_answer(&requests[0].id, ResponseStatus::Failure);
        refusal.message = "Could not activate HTTP listener: address in use".to_owned();
        fixture.hub.handle_worker_response(7, refusal);
        fixture.hub.finish_ready_tasks(Instant::now());

        let answers = client_messages(&mut fixture);
        let terminal = answers.last().expect("a terminal answer");
        assert_eq!(
            terminal.status,
            ResponseStatus::Failure as i32,
            "{answers:?}"
        );
        assert!(
            terminal.message.contains("could not listen again")
                && terminal.message.contains("address in use")
                && !terminal.message.contains("keeps serving"),
            "{terminal:?}"
        );
        assert!(fixture.hub.server.in_flight.is_empty());
        assert!(fixture.hub.tasks.is_empty() && fixture.hub.server.queued_tasks.is_empty());
    }

    #[test]
    fn upgrade_readiness_failure_does_not_claim_the_old_worker_serves_when_it_never_answers() {
        let mut fixture = upgrade_readiness_fixture();
        add_active_http_listener(&mut fixture.hub, 8093);
        let id = fixture.readiness_id.clone();
        fixture
            .hub
            .handle_worker_response(8, status_answer(&id, ResponseStatus::Failure));
        fixture.hub.finish_ready_tasks(Instant::now());
        assert_eq!(reactivation_requests(&mut fixture).len(), 1);

        fixture
            .hub
            .finish_ready_tasks(Instant::now() + Duration::from_secs(60));

        let answers = client_messages(&mut fixture);
        let terminal = answers.last().expect("a terminal answer");
        assert_eq!(
            terminal.status,
            ResponseStatus::Failure as i32,
            "{answers:?}"
        );
        assert!(
            terminal
                .message
                .contains("did not confirm that it listens again")
                && terminal.message.contains("timeout")
                && !terminal.message.contains("keeps serving"),
            "{terminal:?}"
        );
        assert!(fixture.hub.server.in_flight.is_empty());
        assert!(fixture.hub.tasks.is_empty() && fixture.hub.server.queued_tasks.is_empty());
    }

    #[test]
    fn upgrade_readiness_failure_does_not_reopen_listeners_on_a_stopping_old_worker() {
        let mut fixture = upgrade_readiness_fixture();
        add_active_http_listener(&mut fixture.hub, 8094);
        fixture
            .hub
            .server
            .workers
            .get_mut(&fixture.old_token)
            .expect("old worker")
            .run_state = RunState::Stopping;
        let id = fixture.readiness_id.clone();
        fixture
            .hub
            .handle_worker_response(8, status_answer(&id, ResponseStatus::Failure));
        fixture.hub.finish_ready_tasks(Instant::now());

        fixture.hub.wait_for_test_replacement_fence(7);
        assert!(
            drain_worker_requests(&mut fixture.hub.server, &mut fixture.old_side).is_empty(),
            "a draining worker must not be told to listen again"
        );
        let answers = client_messages(&mut fixture);
        assert_eq!(answers.len(), 1, "{answers:?}");
        assert_eq!(answers[0].status, ResponseStatus::Failure as i32);
        assert!(
            answers[0].message.contains("stopping or stopped")
                && !answers[0].message.contains("keeps serving"),
            "{answers:?}"
        );
    }

    /// The other exits of phase one share the cause: once the old worker
    /// answered `ReturnListenSockets` it has no listener, so a failed SCM
    /// receive must make it listen again too. The test worker's SCM peer is
    /// closed, so the receive fails.
    #[test]
    fn upgrade_failed_listener_receive_makes_the_old_worker_listen_again() {
        use sozu_command_lib::proto::command::ReturnListenSockets;

        let mut fixture = upgrade_readiness_fixture();
        let address = add_active_http_listener(&mut fixture.hub, 8095);
        let task_id = fixture.hub.server.new_task(
            crate::command::upgrade::requesting_listen_sockets_task(
                fixture.client_token,
                fixture.old_token,
                7,
            ),
            Timeout::Default,
        );
        fixture.hub.server.scatter_on_matching(
            RequestType::ReturnListenSockets(ReturnListenSockets {}).into(),
            task_id,
            0,
            &|worker| worker.id == 7,
        );
        let sent = drain_worker_requests(&mut fixture.hub.server, &mut fixture.old_side);
        let request_id = sent
            .iter()
            .find(|request| {
                matches!(
                    request.content.request_type,
                    Some(RequestType::ReturnListenSockets(_))
                )
            })
            .map(|request| request.id.clone())
            .expect("the old worker was asked for its listen sockets");

        fixture
            .hub
            .handle_worker_response(7, status_answer(&request_id, ResponseStatus::Ok));
        fixture.hub.finish_ready_tasks(Instant::now());

        let requests = drain_worker_requests(&mut fixture.hub.server, &mut fixture.old_side);
        assert!(
            requests.iter().any(|request| matches!(
                &request.content.request_type,
                Some(RequestType::ActivateListener(activate)) if activate.address == address
            )),
            "the old worker must be told to listen again, it was sent {requests:?}"
        );
        assert_eq!(
            worker_state(&fixture.hub.server, 8),
            Some(RunState::NotAnswering),
            "no replacement was launched or fenced by this failure"
        );
    }

    #[test]
    fn upgrade_readiness_timeout_fences_the_replacement_and_keeps_the_old_worker() {
        let mut fixture = upgrade_readiness_fixture();
        fixture.hub.finish_ready_tasks(Instant::now());
        assert_eq!(
            worker_state(&fixture.hub.server, 8),
            Some(RunState::NotAnswering),
            "no answer and no deadline yet: nothing is decided"
        );
        fixture
            .hub
            .finish_ready_tasks(Instant::now() + Duration::from_secs(60));
        fixture.assert_refused();
    }

    #[test]
    fn upgrade_readiness_eof_fences_the_replacement_and_keeps_the_old_worker() {
        let mut fixture = upgrade_readiness_fixture();
        fixture.hub.fail_in_flight_requests_of_worker(8);
        assert_ne!(
            worker_state(&fixture.hub.server, 8),
            Some(RunState::Running)
        );
        fixture.hub.finish_ready_tasks(Instant::now());
        fixture.assert_refused();
    }

    /// A worker owns one pending shutdown id, so only one `upgrade --worker`
    /// may be in flight for it: the second one is refused before it asks the
    /// worker for anything. Admitted, it takes the listen sockets again (the
    /// worker has none left to give), launches a second replacement for the
    /// same slot and later soft stops the worker a second time, which
    /// overwrites the id of the first `SoftStop` and leaves the first client
    /// with a synthetic failure.
    ///
    /// A repeat is refused both in the event-loop iteration of the first
    /// upgrade, while its task still sits in `TaskTable::queued_tasks`, and in
    /// a later one, once `CommandHub::finish_ready_tasks` has moved it into
    /// `TaskTable::tasks`: that is where an operator retry finds it.
    ///
    /// TO SEE THIS RED: delete the `if server.worker_upgrade_in_flight(..)`
    /// block of `upgrade_worker` (`crates/bin/src/command/upgrade.rs`): both repeats
    /// are admitted and "worker 7 is asked for its listen sockets once, by
    /// the first upgrade only" fails with `left: 3`, `right: 1`. Narrower,
    /// each source of `Server::worker_upgrade_in_flight` alone: keep only
    /// `self.upgrading_workers.contains(&id)` there (the repeat in the same
    /// iteration is admitted), or drop the recomputation of
    /// `self.server.upgrading_workers` at the end of
    /// `CommandHub::finish_ready_tasks` (the later repeat is admitted); the
    /// same assertion then fails with `left: 2`.
    #[test]
    fn a_second_upgrade_of_a_worker_already_being_upgraded_is_refused() {
        let mut hub = create_test_hub();
        // The first upgrade must still be waiting when the later iteration
        // sweeps the tasks, not timed out by a zero `worker_timeout`.
        hub.server.config.worker_timeout = 60;
        let (first_token, mut first_peer) = register_observable_client(&mut hub);
        let (second_token, mut second_peer) = register_observable_client(&mut hub);
        let (later_token, mut later_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);

        for client_token in [first_token, second_token, later_token] {
            if client_token == later_token {
                hub.finish_ready_tasks(Instant::now());
            }
            let (server, client) = hub.get_client_mut(&client_token).expect("the client");
            server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
        }

        let listen_socket_requests = drain_worker_requests(&mut hub.server, &mut worker_side)
            .into_iter()
            .filter(|request| {
                matches!(
                    request.content.request_type,
                    Some(RequestType::ReturnListenSockets(_))
                )
            })
            .count();
        assert_eq!(
            listen_socket_requests, 1,
            "worker 7 is asked for its listen sockets once, by the first upgrade only"
        );
        assert_eq!(
            hub.live_task_count(),
            1,
            "only the first upgrade of worker 7 is in flight"
        );

        for (token, peer, when) in [
            (second_token, &mut second_peer, "same"),
            (later_token, &mut later_peer, "later"),
        ] {
            flush_client_responses(&mut hub, token, peer);
            let mut answers = Vec::new();
            while let Ok(message) = peer.read_message() {
                answers.push(message);
            }
            assert_eq!(
                answers
                    .last()
                    .map(|answer| ResponseStatus::try_from(answer.status)),
                Some(Ok(ResponseStatus::Failure)),
                "a repeat in the {when} iteration must be refused at once, it got {answers:?}"
            );
        }

        flush_client_responses(&mut hub, first_token, &mut first_peer);
        let mut first_answers = Vec::new();
        while let Ok(message) = first_peer.read_message() {
            first_answers.push(message);
        }
        assert!(
            first_answers
                .iter()
                .all(|answer| answer.status != ResponseStatus::Failure as i32),
            "the first upgrade is unaffected by the refusal, it got {first_answers:?}"
        );
    }

    /// Configurations that exceed the legacy SCM envelope must enter the
    /// prepare/ACK/batch protocol without first asking the worker to detach.
    /// The prepare ACK is also the barrier before batch zero, and either live
    /// stage blocks a main-process snapshot because the worker-side snapshot
    /// cannot move to another supervisor.
    ///
    /// TO SEE THIS RED: make `upgrade_worker` always send
    /// `ReturnListenSockets`; the first request assertion observes the legacy
    /// destructive handoff instead of a reversible prepare.
    #[test]
    fn oversized_worker_upgrade_prepares_then_requests_one_listener_batch() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, _client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        for port in 10_000..10_201 {
            add_active_http_listener(&mut hub, port);
        }

        let (server, client) = hub.get_client_mut(&client_token).expect("the client");
        server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
        let prepared = drain_worker_requests(&mut hub.server, &mut worker_side);
        let (prepare_id, transfer_id) = prepared
            .iter()
            .find_map(|request| match &request.content.request_type {
                Some(RequestType::ListenerHandoff(handoff))
                    if handoff.prepare == Some(false)
                        && !handoff.resume()
                        && handoff.batch.is_none() =>
                {
                    Some((request.id.clone(), handoff.transfer_id.clone()))
                }
                _ => None,
            })
            .expect("oversized handoff starts with a prepare-only command");
        assert!(
            prepared.iter().all(|request| !matches!(
                request.content.request_type,
                Some(RequestType::ReturnListenSockets(_))
            )),
            "the oversized path must not detach through the legacy command: {prepared:?}"
        );
        let error = hub
            .generate_upgrade_data(client_token)
            .expect_err("the prepare transaction cannot cross a main upgrade");
        assert!(
            matches!(
                error,
                HubError::RestoreTask(TaskSnapshotError::ListenerHandoffInFlight)
            ),
            "unexpected snapshot refusal: {error}"
        );

        hub.handle_worker_response(7, status_answer(&prepare_id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        let batches = drain_worker_requests(&mut hub.server, &mut worker_side);
        assert!(
            batches.iter().any(|request| matches!(
                &request.content.request_type,
                Some(RequestType::ListenerHandoff(handoff))
                    if handoff.transfer_id == transfer_id
                        && handoff.prepare.is_none()
                        && handoff.batch == Some(0)
            )),
            "prepare ACK must request exactly batch zero next: {batches:?}"
        );
        let error = hub
            .generate_upgrade_data(client_token)
            .expect_err("received listener descriptors cannot cross a main upgrade");
        assert!(
            matches!(
                error,
                HubError::RestoreTask(TaskSnapshotError::ListenerHandoffInFlight)
            ),
            "unexpected snapshot refusal: {error}"
        );
    }

    fn listener_handoff_test_worker(
        hub: &mut CommandHub,
    ) -> (
        Channel<WorkerResponse, WorkerRequest>,
        OwnedFd,
        std::os::unix::net::UnixStream,
    ) {
        let (main_sock, worker_sock) = UnixStream::pair().expect("worker command pair");
        let (scm_main, scm_peer) = std::os::unix::net::UnixStream::pair().expect("worker SCM pair");
        // The main process closes its own copy.
        let scm_owner = OwnedFd::from(scm_main.try_clone().expect("another copy"));
        hub.server
            .register_worker(
                7,
                0,
                Channel::new(main_sock, 4096, 65536),
                ScmSocket::new(scm_main.into_raw_fd()).expect("main SCM socket"),
            )
            .expect("register the old worker")
            .run_state = RunState::Running;
        hub.server.next_worker_id = 8;
        (Channel::new(worker_sock, 4096, 65536), scm_owner, scm_peer)
    }

    fn next_listener_handoff_order(
        hub: &mut CommandHub,
        worker_side: &mut Channel<WorkerResponse, WorkerRequest>,
    ) -> WorkerRequest {
        let mut requests = drain_worker_requests(&mut hub.server, worker_side);
        assert_eq!(
            requests.len(),
            1,
            "expected exactly one order: {requests:?}"
        );
        requests.pop().expect("one worker order")
    }

    /// Do what worker 7 does with `orders` while it hands `batches` over: it goes from one
    /// message to the next until an order changes a listener. It then forgets what it
    /// prepared (`Server::cancel_listener_handoff`, `crates/proto/src/server.rs`).
    fn hand_listeners_over(
        hub: &mut CommandHub,
        orders: Vec<WorkerRequest>,
        is_prepared: &mut bool,
        batches: &mut impl Iterator<Item = Listeners>,
        scm: &ScmSocket,
    ) {
        for order in orders {
            let status = match &order.content.request_type {
                Some(RequestType::ListenerHandoff(handoff)) => {
                    *is_prepared |= handoff.prepare == Some(false) && !handoff.resume();
                    if handoff.batch.is_some() && *is_prepared {
                        scm.send_listeners(&batches.next().unwrap_or_default())
                            .expect("the worker sends a batch");
                    }
                    if *is_prepared {
                        ResponseStatus::Ok
                    } else {
                        ResponseStatus::Failure
                    }
                }
                _ => {
                    *is_prepared = false;
                    ResponseStatus::Ok
                }
            };
            hub.handle_worker_response(7, status_answer(&order.id, status));
        }
    }

    /// A worker that is late has not answered an order on a listener when its time is over,
    /// and nobody else accepted it. The worker then hands more than two hundred listening
    /// sockets over to the one that replaces it: that this order is undone does not make it
    /// give up.
    ///
    /// TO SEE THIS RED: have `undo_on_carriers` (`crates/bin/src/command/requests.rs`) hold
    /// nothing back. Worker 7 is told to remove the listener between two messages, and the
    /// client that asked for the upgrade gets "Could not receive listener batch 0".
    #[test]
    fn an_order_that_is_undone_does_not_end_a_handoff_of_listening_sockets() {
        use sozu_command_lib::config::ListenerBuilder;

        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (late_token, mut late_peer) = register_observable_client(&mut hub);
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm_owner, scm_peer) = listener_handoff_test_worker(&mut hub);
        let scm = ScmSocket::new(scm_peer.as_raw_fd()).expect("worker SCM socket");

        let listener = ListenerBuilder::new_http(SocketAddress::new_v4(127, 0, 0, 1, 9_999))
            .to_http(None)
            .expect("default HTTP listener config");
        let (server, client) = hub.get_client_mut(&late_token).expect("the client");
        server.handle_client_request(client, RequestType::AddHttpListener(listener).into());
        let end_of_order = Instant::now() + Duration::from_secs(60);

        let socket = std::net::TcpListener::bind("127.0.0.1:0").expect("a listening socket");
        let listeners = Listeners {
            http: (10_000..10_201)
                .map(|port| add_active_http_listener(&mut hub, port).into())
                .map(|address| (address, socket.as_raw_fd()))
                .collect(),
            ..Listeners::default()
        };
        let mut batches = listeners.into_batches().expect("batches").into_iter();
        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        hub.finish_ready_tasks(end_of_order);
        flush_client_responses(&mut hub, late_token, &mut late_peer);
        let mut answer = late_peer.read_message().expect("an answer");
        while let Ok(last) = late_peer.read_message() {
            answer = last;
        }
        assert_eq!(answer.status, ResponseStatus::Failure as i32, "{answer:?}");
        assert_eq!(hub.server.state.http_listeners.len(), 201, "it is undone");

        let mut is_prepared = false;
        let mut is_over = false;
        while !is_over {
            let orders = drain_worker_requests(&mut hub.server, &mut worker_side);
            assert!(!orders.is_empty(), "worker 7 is asked for nothing more");
            is_over = orders.iter().any(|order| {
                let Some(RequestType::ListenerHandoff(handoff)) = &order.content.request_type
                else {
                    return false;
                };
                handoff.prepare.is_none() && handoff.batch.is_none()
            });
            hand_listeners_over(&mut hub, orders, &mut is_prepared, &mut batches, &scm);
            if !is_over {
                hub.finish_ready_tasks(Instant::now());
            }
            flush_client_responses(&mut hub, client_token, &mut client_peer);
            while let Ok(answer) = client_peer.read_message() {
                assert_ne!(answer.status, ResponseStatus::Failure as i32, "{answer:?}");
            }
        }
        assert!(batches.next().is_none(), "every listening socket was sent");
    }

    #[test]
    fn listener_handoff_reconciliation_drains_late_batch_before_switching_modes() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm_owner, scm_peer) = listener_handoff_test_worker(&mut hub);
        let keep = add_active_http_listener(&mut hub, 10_000);
        let stale = add_active_http_listener(&mut hub, 10_001);
        for port in 10_002..10_201 {
            add_active_http_listener(&mut hub, port);
        }

        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        let prepare = next_listener_handoff_order(&mut hub, &mut worker_side);
        hub.handle_worker_response(7, status_answer(&prepare.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        let batch = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(matches!(
            batch.content.request_type,
            Some(RequestType::ListenerHandoff(handoff)) if handoff.batch == Some(0)
        ));
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));
        hub.server
            .state
            .http_listeners
            .retain(|key, _| *key == keep.into());

        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        let barrier = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(
            matches!(barrier.content.request_type, Some(RequestType::Status(_))),
            "retry must fence the timed-out batch before choosing legacy; got {barrier:?}"
        );
        let (fd, mut payload_peer) =
            std::os::unix::net::UnixStream::pair().expect("stale payload FD");
        payload_peer
            .set_nonblocking(true)
            .expect("nonblocking payload peer");
        ScmSocket::new(scm_peer.as_raw_fd())
            .expect("worker SCM socket")
            .send_listeners(&Listeners {
                http: vec![(stale.into(), fd.as_raw_fd())],
                ..Listeners::default()
            })
            .expect("the timed-out batch writes after the retry starts");
        drop(fd);
        hub.handle_worker_response(7, status_answer(&batch.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        assert!(drain_worker_requests(&mut hub.server, &mut worker_side).is_empty());
        assert_eq!(
            payload_peer.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::WouldBlock,
            "the late batch still owns its FD"
        );

        hub.handle_worker_response(7, status_answer(&barrier.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        let legacy = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(matches!(
            legacy.content.request_type,
            Some(RequestType::ReturnListenSockets(_))
        ));
        // A concurrent test can fork with a copy of the FD before its exec.
        // Require EOF after those transient copies close as well.
        wait_for_eof(&mut payload_peer, "the discarded batch payload")
            .expect("the stale FD must close");
    }

    #[test]
    fn listener_handoff_reconciliation_blocks_main_transfer_after_batch_deadline() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm_owner, _scm_peer) = listener_handoff_test_worker(&mut hub);
        for port in 10_000..10_201 {
            add_active_http_listener(&mut hub, port);
        }
        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        let prepare = next_listener_handoff_order(&mut hub, &mut worker_side);
        hub.handle_worker_response(7, status_answer(&prepare.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        next_listener_handoff_order(&mut hub, &mut worker_side);
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));

        assert!(
            matches!(
                hub.generate_upgrade_data(client_token),
                Err(HubError::RestoreTask(
                    TaskSnapshotError::ListenerHandoffInFlight
                ))
            ),
            "main upgrade must refuse an SCM endpoint with an unreconciled batch"
        );
        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        let status = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(matches!(
            status.content.request_type,
            Some(RequestType::Status(_))
        ));
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));
        assert!(drain_worker_requests(&mut hub.server, &mut worker_side).is_empty());
        assert_eq!(hub.live_task_count(), 0);
        assert!(hub.generate_upgrade_data(client_token).is_err());
    }

    fn assert_rejected_listener_closed(mut queued_peer: std::net::TcpStream) {
        queued_peer
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("bound the wait for the rejected listener to close");
        match queued_peer.read(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
            result => {
                panic!("queued connection was not closed after listener rejection: {result:?}")
            }
        }
    }

    #[test]
    fn listener_handoff_reconciliation_rejects_a_wrong_legacy_manifest() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm_owner, scm_peer) = listener_handoff_test_worker(&mut hub);
        let original = std::net::TcpListener::bind("127.0.0.1:0").expect("original listener");
        let expected = add_active_http_listener(&mut hub, original.local_addr().unwrap().port());
        let wrong = std::net::TcpListener::bind("127.0.0.1:0").expect("wrong listener");
        let wrong_address = wrong.local_addr().unwrap();
        let queued_peer = std::net::TcpStream::connect(wrong_address).expect("queue connection");
        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        let legacy = next_listener_handoff_order(&mut hub, &mut worker_side);
        ScmSocket::new(scm_peer.as_raw_fd())
            .expect("worker SCM socket")
            .send_listeners(&Listeners {
                http: vec![(wrong_address.into(), wrong.as_raw_fd())],
                ..Listeners::default()
            })
            .expect("old worker sends a same-size but different manifest");
        drop(wrong);
        hub.handle_worker_response(7, status_answer(&legacy.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());

        assert_eq!(
            hub.server.next_worker_id, 8,
            "wrong manifest reached replacement launch"
        );
        assert_rejected_listener_closed(queued_peer);
        let restore = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(matches!(
            restore.content.request_type,
            Some(RequestType::ActivateListener(activate)) if activate.address == expected
        ));
    }

    #[test]
    fn listener_handoff_reconciliation_rejects_trailing_batch_data() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm_owner, scm_peer) = listener_handoff_test_worker(&mut hub);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bound = listener.local_addr().unwrap();
        let queued_peer = std::net::TcpStream::connect(bound).expect("queue connection");
        let key = add_active_http_listener(&mut hub, bound.port()).into();
        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        let legacy = next_listener_handoff_order(&mut hub, &mut worker_side);
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));
        let barrier = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(matches!(
            barrier.content.request_type,
            Some(RequestType::Status(_))
        ));
        ScmSocket::new(scm_peer.as_raw_fd())
            .unwrap()
            .send_listener_batches(
                &Listeners {
                    http: vec![(key, listener.as_raw_fd())],
                    ..Listeners::default()
                },
                Instant::now() + std::time::Duration::from_secs(5),
            )
            .expect("a complete matching batch followed by its terminator");
        drop(listener);
        hub.handle_worker_response(7, status_answer(&legacy.id, ResponseStatus::Ok));
        hub.handle_worker_response(7, status_answer(&barrier.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());

        assert_eq!(
            hub.server.next_worker_id, 8,
            "a batch reached legacy replacement launch"
        );
        assert_rejected_listener_closed(queued_peer);
        let restore = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(matches!(
            restore.content.request_type,
            Some(RequestType::ActivateListener(_))
        ));
    }

    #[test]
    fn listener_handoff_reconciliation_recovers_a_late_legacy_return() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm_owner, scm_peer) = listener_handoff_test_worker(&mut hub);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("old listener");
        let address = add_active_http_listener(&mut hub, listener.local_addr().unwrap().port());
        let removed = std::net::TcpListener::bind("127.0.0.1:0").expect("removed listener");
        let removed_address =
            add_active_http_listener(&mut hub, removed.local_addr().unwrap().port());
        let added = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve a distinct address");
        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        let legacy = next_listener_handoff_order(&mut hub, &mut worker_side);
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));
        let orders = drain_worker_requests(&mut hub.server, &mut worker_side);
        assert!(
            matches!(orders.as_slice(), [order] if matches!(order.content.request_type, Some(RequestType::Status(_)))),
            "legacy deadline must order a barrier before deciding who owns the listeners; got {orders:?}"
        );
        hub.server
            .state
            .http_listeners
            .remove(&removed_address.into())
            .unwrap();
        add_active_http_listener(&mut hub, added.local_addr().unwrap().port());
        drop(added);
        ScmSocket::new(scm_peer.as_raw_fd())
            .expect("worker SCM socket")
            .send_listeners(&Listeners {
                http: vec![
                    (address.into(), listener.as_raw_fd()),
                    (removed_address.into(), removed.as_raw_fd()),
                ],
                ..Listeners::default()
            })
            .expect("the old worker relinquishes its listener after the deadline");
        drop(listener);
        drop(removed);
        hub.handle_worker_response(7, status_answer(&legacy.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(
            hub.server.next_worker_id, 8,
            "late ACK cannot replace the Status barrier"
        );
        assert!(matches!(
            hub.generate_upgrade_data(client_token),
            Err(HubError::RestoreTask(
                TaskSnapshotError::ListenerHandoffInFlight
            ))
        ));
        hub.handle_worker_response(7, status_answer(&orders[0].id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());

        assert_eq!(
            hub.server.next_worker_id, 9,
            "late listeners must reach replacement launch"
        );
    }

    /// A worker that hands its listening sockets over once its upgrade was given up
    /// keeps none of them. It is asked to listen again as soon as it answers, with no
    /// client to ask for it, and the client of the upgrade was told so.
    ///
    /// TO SEE THIS RED: take `recover_listeners` out of
    /// `CommandHub::handle_worker_response`. No order follows the late answer.
    #[test]
    fn a_worker_that_answers_after_its_upgrade_was_given_up_listens_again() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm_owner, scm_peer) = listener_handoff_test_worker(&mut hub);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("old listener");
        let bound = listener.local_addr().unwrap();
        let queued_peer = std::net::TcpStream::connect(bound).expect("queue connection");
        let address = add_active_http_listener(&mut hub, bound.port());
        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        let handoff = next_listener_handoff_order(&mut hub, &mut worker_side);
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));
        let barrier = next_listener_handoff_order(&mut hub, &mut worker_side);
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));
        flush_client_responses(&mut hub, client_token, &mut client_peer);
        let answers: Vec<Response> =
            std::iter::from_fn(|| client_peer.read_message().ok()).collect();
        let last = answers.last().expect("the client gets an answer");
        assert_eq!(last.status, ResponseStatus::Failure as i32);
        assert!(
            last.message
                .contains("worker 7 may accept no new connection until it answers"),
            "{last:?}"
        );

        ScmSocket::new(scm_peer.as_raw_fd())
            .expect("worker SCM socket")
            .send_listeners(&Listeners {
                http: vec![(address.into(), listener.as_raw_fd())],
                ..Listeners::default()
            })
            .expect("the worker hands its listener over after the end of the upgrade");
        drop(listener);
        hub.handle_worker_response(7, status_answer(&handoff.id, ResponseStatus::Ok));
        let fence = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(
            matches!(fence.content.request_type, Some(RequestType::Status(_))),
            "a barrier comes before the listeners; got {fence:?}"
        );
        hub.handle_worker_response(7, status_answer(&barrier.id, ResponseStatus::Ok));
        let orders = drain_worker_requests(&mut hub.server, &mut worker_side);
        assert!(orders.is_empty(), "one barrier is enough; got {orders:?}");
        hub.handle_worker_response(7, status_answer(&fence.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        assert_rejected_listener_closed(queued_peer);
        let activation = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(
            matches!(
                &activation.content.request_type,
                Some(RequestType::ActivateListener(activate)) if activate.address == address
            ),
            "the worker listens again; got {activation:?}"
        );
        hub.handle_worker_response(7, status_answer(&activation.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());

        assert_eq!(hub.live_task_count(), 0);
        assert_eq!(
            hub.server.next_worker_id, 8,
            "nobody waits for a replacement any more"
        );
        flush_client_responses(&mut hub, client_token, &mut client_peer);
        assert!(
            client_peer.read_message().is_err(),
            "the client had its last answer"
        );
        hub.generate_upgrade_data(client_token)
            .expect("no handoff is in doubt any more");
    }

    /// A worker that sends a batch of its listening sockets once its upgrade was given up
    /// goes on with them. The copies are closed as soon as it answers, with no client to
    /// ask for it: the port of a listener would stay open after its removal otherwise, and
    /// a client that connects would wait for ever.
    ///
    /// TO SEE THIS RED: have `recover_listeners` return when the worker has nothing but
    /// copies to send. No order follows the late answer.
    #[test]
    fn a_batch_that_comes_after_its_upgrade_was_given_up_is_closed() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm_owner, scm_peer) = listener_handoff_test_worker(&mut hub);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let bound = listener.local_addr().unwrap();
        let queued_peer = std::net::TcpStream::connect(bound).expect("queue connection");
        let address = add_active_http_listener(&mut hub, bound.port());
        let others = (10_000..).filter(|port| *port != bound.port());
        for port in others.take(200) {
            add_active_http_listener(&mut hub, port);
        }
        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        let prepare = next_listener_handoff_order(&mut hub, &mut worker_side);
        hub.handle_worker_response(7, status_answer(&prepare.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        let batch = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(matches!(
            &batch.content.request_type,
            Some(RequestType::ListenerHandoff(handoff)) if handoff.batch == Some(0)
        ));
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));
        let given_up = last_answer(&mut hub, client_token, &mut client_peer);
        assert!(
            given_up.as_ref().is_some_and(|answer| {
                answer.status == ResponseStatus::Failure as i32
                    && answer.message.ends_with("the old worker keeps serving")
            }),
            "the upgrade is given up; got {given_up:?}"
        );

        ScmSocket::new(scm_peer.as_raw_fd())
            .expect("worker SCM socket")
            .send_listeners(&Listeners {
                http: vec![(address.into(), listener.as_raw_fd())],
                ..Listeners::default()
            })
            .expect("the worker sends a batch after the end of the upgrade");
        hub.handle_worker_response(7, status_answer(&batch.id, ResponseStatus::Ok));
        let barrier = next_listener_handoff_order(&mut hub, &mut worker_side);
        assert!(
            matches!(barrier.content.request_type, Some(RequestType::Status(_))),
            "a barrier comes before the copies are closed; got {barrier:?}"
        );
        hub.handle_worker_response(7, status_answer(&barrier.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());

        // The worker closes its own, as when the listener is removed.
        drop(listener);
        assert_rejected_listener_closed(queued_peer);
        let orders = drain_worker_requests(&mut hub.server, &mut worker_side);
        assert!(
            orders.is_empty(),
            "nobody asks for this upgrade any more; got {orders:?}"
        );
        assert_eq!(hub.live_task_count(), 0);
        flush_client_responses(&mut hub, client_token, &mut client_peer);
        assert!(
            client_peer.read_message().is_err(),
            "the client had its last answer"
        );
        hub.generate_upgrade_data(client_token)
            .expect("no handoff is in doubt any more");
    }

    /// Have `test` run again in a process where nothing else does, and return whether this is
    /// that one.
    ///
    /// Other tests of this binary fork. Until the child ends or calls `exec`, it holds a copy
    /// of every descriptor of this process, so a socket that a test closes stays open.
    fn is_alone(test: &str) -> bool {
        const ALONE: &str = "SOZU_TEST_ALONE";
        if std::env::var_os(ALONE).is_some() {
            return true;
        }
        let run = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", &format!("command::server::tests::{test}")])
            .env(ALONE, "1")
            .output()
            .expect("run the test on its own");
        let stdout = String::from_utf8_lossy(&run.stdout);
        assert!(
            run.status.success() && stdout.contains("test result: ok. 1 passed;"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&run.stderr)
        );
        false
    }

    /// Worker 7, which has one listener and was asked to hand it over, in one message or in
    /// several. Its upgrade may be given up since.
    struct HandingWorker {
        hub: CommandHub,
        token: Token,
        scm: std::os::unix::net::UnixStream,
        listener: std::net::TcpListener,
        address: std::net::SocketAddr,
        queued_peer: std::net::TcpStream,
        client: (Token, Channel<Request, Response>),
        commands: Channel<WorkerResponse, WorkerRequest>,
        /// The last order to hand the listener over.
        order: WorkerRequest,
    }

    impl HandingWorker {
        fn new(takes_several: bool, is_given_up: bool) -> Self {
            let mut hub = create_test_hub();
            hub.server.config.worker_timeout = 60;
            let (client, mut client_peer) = register_observable_client(&mut hub);
            let (mut commands, _, scm) = listener_handoff_test_worker(&mut hub);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
            let address = listener.local_addr().unwrap();
            let queued_peer = std::net::TcpStream::connect(address).expect("queue connection");
            add_active_http_listener(&mut hub, address.port());
            if takes_several {
                let others = (10_000..).filter(|port| *port != address.port());
                for port in others.take(200) {
                    add_active_http_listener(&mut hub, port);
                }
            }
            upgrade_worker_7_answer(&mut hub, client, &mut client_peer);
            let mut order = next_listener_handoff_order(&mut hub, &mut commands);
            if takes_several {
                hub.handle_worker_response(7, status_answer(&order.id, ResponseStatus::Ok));
                hub.finish_ready_tasks(Instant::now());
                order = next_listener_handoff_order(&mut hub, &mut commands);
            }
            assert_eq!(
                matches!(
                    order.content.request_type,
                    Some(RequestType::ReturnListenSockets(_))
                ),
                !takes_several
            );
            if is_given_up {
                // The order, then the barrier behind it.
                for _ in 0..2 {
                    hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));
                }
            }
            assert_eq!(hub.server.worker_upgrade_in_flight(7), !is_given_up);
            let token = *hub.server.workers.keys().next().expect("worker 7");
            HandingWorker {
                hub,
                token,
                scm,
                listener,
                address,
                queued_peer,
                client: (client, client_peer),
                commands,
                order,
            }
        }

        /// Hand the listener over.
        fn send(&self) -> Result<(), ScmSocketError> {
            let scm = ScmSocket::new(self.scm.as_raw_fd()).expect("worker SCM socket");
            scm.send_listeners(&Listeners {
                http: vec![(self.address.into(), self.listener.as_raw_fd())],
                ..Listeners::default()
            })
        }

        /// The process of the worker leaves, and nothing tells that it has ended.
        fn die(&mut self) {
            let worker = self.hub.server.workers.get_mut(&self.token).unwrap();
            worker.run_state = RunState::Stopped;
            self.hub.on_worker_channel_closed(&self.token, 7);
        }

        /// The worker closes its own socket. Nobody holds another one, if the test [`is_alone`].
        fn assert_nobody_listens(self) {
            drop(self.listener);
            assert_rejected_listener_closed(self.queued_peer);
            let refused = std::net::TcpStream::connect(self.address);
            assert_eq!(
                refused.map_err(|error| error.kind()).err(),
                Some(ErrorKind::ConnectionRefused)
            );
        }
    }

    /// An operator stops Sōzu while a worker hands its listening sockets over, or after this
    /// was given up. The main process closes those that wait unread, and takes no other one:
    /// the worker then keeps its own, which it closes as it stops. A client that connects is
    /// refused at once, instead of waiting until the last session of the worker is over.
    ///
    /// TO SEE THIS RED: have `Server::close_abandoned_handoffs` leave the workers of a main
    /// process that stops alone. Nobody closes the queued connection.
    #[test]
    fn a_stop_closes_the_listening_sockets_that_wait_unread() {
        if !is_alone("a_stop_closes_the_listening_sockets_that_wait_unread") {
            return;
        }
        for (takes_several, is_given_up) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let mut worker = HandingWorker::new(takes_several, is_given_up);
            worker.send().expect("the worker hands its listener over");
            begin_stop(&mut worker.hub.server, None, false);
            worker.hub.finish_ready_tasks(Instant::now());
            worker.assert_nobody_listens();

            let mut worker = HandingWorker::new(takes_several, is_given_up);
            begin_stop(&mut worker.hub.server, None, false);
            worker.hub.finish_ready_tasks(Instant::now());
            worker.send().expect_err("nobody takes the listener");
            worker.assert_nobody_listens();
        }
    }

    /// A worker sends its listening sockets once. If more waits behind them, the main process
    /// trusts none: it closes them all, and has the worker listen again.
    ///
    /// TO SEE THIS RED: in `UpgradeWorkerTask::receive_listen_sockets`
    /// (`crates/bin/src/command/upgrade.rs`), treat `Ok(true)` as `Ok(false)`.
    #[test]
    fn listening_sockets_that_come_twice_are_closed() {
        if !is_alone("listening_sockets_that_come_twice_are_closed") {
            return;
        }
        let mut worker = HandingWorker::new(false, false);
        worker.send().expect("the worker hands its listener over");
        worker.send().expect("it does so again");
        let answer = status_answer(&worker.order.id, ResponseStatus::Ok);
        worker.hub.handle_worker_response(7, answer);
        worker.hub.finish_ready_tasks(Instant::now());
        let next = next_listener_handoff_order(&mut worker.hub, &mut worker.commands);
        assert!(
            matches!(
                next.content.request_type,
                Some(RequestType::ActivateListener(_))
            ),
            "{next:?}"
        );
        let answer = status_answer(&next.id, ResponseStatus::Ok);
        worker.hub.handle_worker_response(7, answer);
        worker.hub.finish_ready_tasks(Instant::now());
        let (client, peer) = &mut worker.client;
        let answer = last_answer(&mut worker.hub, *client, peer);
        let answer = answer.expect("the client gets an answer");
        assert_eq!(answer.status(), ResponseStatus::Failure);
        assert!(
            answer.message.contains("unexpected trailing data"),
            "{answer:?}"
        );
        worker.assert_nobody_listens();
    }

    /// The main process stays when it cannot tell that a worker has ended. The workers were
    /// told to leave all the same: none is upgraded any more, and nobody listens.
    ///
    /// TO SEE THIS RED: as for `a_stop_closes_the_listening_sockets_that_wait_unread`.
    #[test]
    fn a_stop_that_is_given_up_leaves_no_listening_socket_and_upgrades_nobody() {
        if !is_alone("a_stop_that_is_given_up_leaves_no_listening_socket_and_upgrades_nobody") {
            return;
        }
        let mut worker = HandingWorker::new(false, false);
        worker.send().expect("the worker hands its listener over");
        begin_stop(&mut worker.hub.server, None, false);
        worker.hub.finish_ready_tasks(Instant::now());
        worker.die();
        worker.hub.finish_ready_tasks(Instant::now());
        assert!(worker.hub.server.pending_stop.is_none(), "it is given up");
        assert_eq!(worker.hub.server.run_state, ServerState::WorkersStopping);

        // It sees the end of the process later, and stays as it is.
        for reason in [
            UNCONFIRMED_WORKER_EXIT,
            "Worker upgrades are unavailable during supervisor shutdown",
        ] {
            let (client, peer) = &mut worker.client;
            let answer = upgrade_worker_7_answer(&mut worker.hub, *client, peer);
            let answer = answer.expect("the client gets an answer");
            assert_eq!(answer.status(), ResponseStatus::Failure);
            assert_eq!(answer.message, reason);
            let old = worker.hub.server.workers.get_mut(&worker.token).unwrap();
            old.process_stop_proven = true;
        }
        worker.assert_nobody_listens();
    }

    /// A worker dies with its listening sockets on their way to the main process, which has no
    /// proof yet that its process has ended. They do not wait for it.
    ///
    /// TO SEE THIS RED: have `Server::close_abandoned_handoffs` leave the dead workers alone.
    /// Nobody closes the queued connection.
    #[test]
    fn the_listening_sockets_of_a_dead_worker_do_not_outlive_it() {
        if !is_alone("the_listening_sockets_of_a_dead_worker_do_not_outlive_it") {
            return;
        }
        for (takes_several, is_given_up) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let mut worker = HandingWorker::new(takes_several, is_given_up);
            worker.send().expect("the worker hands its listener over");
            worker.die();
            worker.hub.finish_ready_tasks(Instant::now());
            assert!(worker.hub.server.workers.contains_key(&worker.token));
            worker.assert_nobody_listens();
        }
    }

    /// A client that asks for the upgrade of a worker while the main process looks for its
    /// listening sockets on its own takes this over. A worker that is busy answers the
    /// barrier once it has treated all that came before: the client waits for it, as it
    /// does when the main process has yet to look.
    ///
    /// TO SEE THIS RED: have `UpgradeWorkerTask::give_recovery_to` return `false`. The
    /// client is told that worker 7 is already being upgraded.
    #[test]
    fn an_upgrade_takes_over_the_recovery_of_the_listening_sockets() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm_owner, scm_peer) = listener_handoff_test_worker(&mut hub);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("old listener");
        let address = add_active_http_listener(&mut hub, listener.local_addr().unwrap().port());
        upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        let handoff = next_listener_handoff_order(&mut hub, &mut worker_side);
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));
        next_listener_handoff_order(&mut hub, &mut worker_side);
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(61));
        let given_up = last_answer(&mut hub, client_token, &mut client_peer);
        assert!(
            given_up.is_some_and(|answer| answer.status == ResponseStatus::Failure as i32),
            "the first upgrade is given up"
        );
        ScmSocket::new(scm_peer.as_raw_fd())
            .expect("worker SCM socket")
            .send_listeners(&Listeners {
                http: vec![(address.into(), listener.as_raw_fd())],
                ..Listeners::default()
            })
            .expect("the worker hands its listener over after the end of the upgrade");
        hub.handle_worker_response(7, status_answer(&handoff.id, ResponseStatus::Ok));
        let barrier = next_listener_handoff_order(&mut hub, &mut worker_side);
        for task in hub.server.task_table.queued_tasks.values_mut() {
            // The main process has waited for it for a long time.
            task.timeout = Some(Instant::now());
        }

        let answer = upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        assert!(
            answer.is_some_and(|answer| answer.status == ResponseStatus::Processing as i32),
            "the client waits"
        );
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(59));
        assert_eq!(hub.live_task_count(), 1, "the client has a whole minute");
        let other = upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        assert!(
            is_already_upgrading_refusal(&other),
            "somebody waits for it now; got {other:?}"
        );
        let orders = drain_worker_requests(&mut hub.server, &mut worker_side);
        assert!(orders.is_empty(), "one barrier is enough; got {orders:?}");
        hub.handle_worker_response(7, status_answer(&barrier.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(
            hub.server.next_worker_id, 9,
            "a replacement gets the late listener"
        );
    }

    /// Send `upgrade --worker 7` for the client `token`, and return the last
    /// answer it got.
    fn upgrade_worker_7_answer(
        hub: &mut CommandHub,
        token: Token,
        peer: &mut Channel<Request, Response>,
    ) -> Option<Response> {
        let (server, client) = hub.get_client_mut(&token).expect("the client");
        server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
        last_answer(hub, token, peer)
    }

    /// The last answer that the client `token` got since its `peer` was read.
    fn last_answer(
        hub: &mut CommandHub,
        token: Token,
        peer: &mut Channel<Request, Response>,
    ) -> Option<Response> {
        flush_client_responses(hub, token, peer);
        let mut last = None;
        while let Ok(message) = peer.read_message() {
            last = Some(message);
        }
        last
    }

    fn is_already_upgrading_refusal(answer: &Option<Response>) -> bool {
        answer.as_ref().is_some_and(|answer| {
            answer.status == ResponseStatus::Failure as i32
                && answer.message.contains("already being upgraded")
        })
    }

    /// The wait for the replacement is the long stage of an upgrade, and the
    /// old worker is `Running` and listening on nothing all through it, so a
    /// second upgrade must be refused there too, with no request sent to the
    /// worker. The worker is free again as soon as the upgrade has ended, here
    /// aborted by the deadline of the replacement: the mark is derived from the
    /// live tasks, so no way for the upgrade to end can leave it behind.
    ///
    /// TO SEE THIS RED: drop the recomputation of
    /// `self.server.upgrading_workers` at the end of
    /// `CommandHub::finish_ready_tasks`: the swept readiness task is out of
    /// the guard's sight, the second upgrade is admitted, and the first
    /// refusal assertion fails with `Some(Response { status: Processing,
    /// message: "Requesting listen sockets from worker 7", .. })`. For the
    /// second half, make that recomputation only add to the set
    /// (`self.server.upgrading_workers.extend(..)` with the same workers): the
    /// ended upgrade keeps worker 7 marked and "an ended upgrade must not keep
    /// the worker out of a new one" fails with the refusal "Worker 7 is
    /// already being upgraded, wait for that upgrade to finish".
    #[test]
    fn a_worker_is_refused_a_second_upgrade_while_its_replacement_boots_and_is_free_once_it_ended()
    {
        let mut fixture = upgrade_readiness_fixture();
        let (second_token, mut second_peer) = register_observable_client(&mut fixture.hub);
        let (third_token, mut third_peer) = register_observable_client(&mut fixture.hub);

        fixture.hub.finish_ready_tasks(Instant::now());
        assert_eq!(fixture.hub.tasks.len(), 1, "the readiness task is swept");
        let answer = upgrade_worker_7_answer(&mut fixture.hub, second_token, &mut second_peer);
        assert!(is_already_upgrading_refusal(&answer), "{answer:?}");
        assert!(
            drain_worker_requests(&mut fixture.hub.server, &mut fixture.old_side).is_empty(),
            "a refused upgrade asks the worker for nothing"
        );

        fixture
            .hub
            .finish_ready_tasks(Instant::now() + Duration::from_secs(60));
        fixture.assert_refused();

        let answer = upgrade_worker_7_answer(&mut fixture.hub, third_token, &mut third_peer);
        assert!(
            !answer
                .as_ref()
                .is_some_and(|answer| answer.message.contains("already being upgraded")),
            "an ended upgrade must not keep the worker out of a new one: {answer:?}"
        );
        let requests = drain_worker_requests(&mut fixture.hub.server, &mut fixture.old_side);
        assert!(
            requests.iter().any(|request| matches!(
                request.content.request_type,
                Some(RequestType::ReturnListenSockets(_))
            )),
            "the new upgrade asks worker 7 for its listen sockets, it was sent {requests:?}"
        );
    }

    /// A phase-one task a main process took over in a handoff is in
    /// `TaskTable::tasks` from the first sweep and was never created by
    /// `upgrade_worker` in this process: the worker it upgrades is refused a
    /// second upgrade all the same.
    ///
    /// TO SEE THIS RED: drop the recomputation of
    /// `self.server.upgrading_workers` at the end of
    /// `CommandHub::finish_ready_tasks`, the only place the restored task is
    /// seen: worker 7 is no longer marked, the upgrade is admitted, and the
    /// last assertion fails with `Some(Response { status: Processing,
    /// message: "Requesting listen sockets from worker 7", .. })`.
    #[test]
    fn a_worker_whose_upgrade_was_handed_over_is_refused_a_second_upgrade() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (_worker_side, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let old_token = *hub.server.workers.keys().next().expect("worker 7 session");

        let snapshot: TaskSnapshot = serde_json::from_value(serde_json::json!({
            "UpgradeWorker": {
                "client_token": client_token.0,
                "progress": {
                    "RequestingListenSockets": {
                        "old_worker_token": old_token.0,
                        "old_worker_id": 7,
                        "manifest": [[], [], [], []]
                    }
                },
                "ok": 0,
                "errors": 0,
                "responses": [],
                "expected_responses": 1
            }
        }))
        .expect("phase-one task snapshot should deserialize");
        let restored = snapshot
            .restore(TaskRestoreTiming {
                now: Instant::now(),
                handoff_elapsed: Duration::ZERO,
            })
            .expect("phase-one task should restore");
        hub.tasks.insert(
            11,
            TaskContainer {
                job: restored,
                timeout: Some(Instant::now() + Duration::from_secs(60)),
            },
        );
        hub.server.next_task_id = 12;

        hub.finish_ready_tasks(Instant::now());
        assert_eq!(
            hub.live_task_count(),
            1,
            "the restored task is still waiting"
        );
        let answer = upgrade_worker_7_answer(&mut hub, client_token, &mut client_peer);
        assert!(is_already_upgrading_refusal(&answer), "{answer:?}");
    }

    /// An upgrade whose replacement fails its readiness is not over when the
    /// replacement is fenced: it then asks the old worker to listen again
    /// (`UpgradeWorkerProgress::RestoringOldWorker`), and the old worker is
    /// still being upgraded until it answered. A second upgrade is refused
    /// there too, also once the restore stage went through a sweep, with no
    /// request sent to the worker, and the worker is free again as soon as the
    /// restore ended.
    ///
    /// TO SEE THIS RED: in `UpgradeWorkerTask::upgrading_worker_id`
    /// (`crates/bin/src/command/upgrade.rs`), make the
    /// `UpgradeWorkerProgress::RestoringOldWorker` arm return `None`: the
    /// restore stage no longer marks worker 7, the second upgrade is admitted,
    /// and the refusal assertion fails with `Some(Response { status:
    /// Processing, message: "Requesting listen sockets from worker 7", .. })`.
    #[test]
    fn a_worker_is_refused_a_second_upgrade_while_its_aborted_upgrade_restores_it_and_is_free_once_restored()
     {
        let mut fixture = upgrade_readiness_fixture();
        add_active_http_listener(&mut fixture.hub, 8093);
        let (second_token, mut second_peer) = register_observable_client(&mut fixture.hub);
        let (third_token, mut third_peer) = register_observable_client(&mut fixture.hub);
        let id = fixture.readiness_id.clone();
        fixture
            .hub
            .handle_worker_response(8, status_answer(&id, ResponseStatus::Failure));
        fixture.hub.finish_ready_tasks(Instant::now());
        let requests = reactivation_requests(&mut fixture);
        assert_eq!(requests.len(), 1, "{requests:?}");
        fixture.hub.finish_ready_tasks(Instant::now());
        assert_eq!(fixture.hub.tasks.len(), 1, "the restore stage is swept");

        let answer = upgrade_worker_7_answer(&mut fixture.hub, second_token, &mut second_peer);
        assert!(is_already_upgrading_refusal(&answer), "{answer:?}");
        assert!(
            drain_worker_requests(&mut fixture.hub.server, &mut fixture.old_side).is_empty(),
            "a refused upgrade asks the worker for nothing"
        );

        fixture
            .hub
            .handle_worker_response(7, status_answer(&requests[0].id, ResponseStatus::Ok));
        fixture.hub.finish_ready_tasks(Instant::now());
        assert!(
            fixture.hub.tasks.is_empty() && fixture.hub.server.queued_tasks.is_empty(),
            "the restore ended"
        );
        let answer = upgrade_worker_7_answer(&mut fixture.hub, third_token, &mut third_peer);
        assert!(
            !answer
                .as_ref()
                .is_some_and(|answer| answer.message.contains("already being upgraded")),
            "an ended restore must free the worker: {answer:?}"
        );
    }

    #[test]
    fn upgrade_readiness_ignores_answers_that_are_not_the_exact_initial_status_ok() {
        let mut fixture = upgrade_readiness_fixture();
        let id = fixture.readiness_id.clone();
        let other_phase = id.replace("-0", "-1");
        let other_worker = id.replacen("8-", "9-", 1);
        for (from, response) in [
            (8, status_answer(&id, ResponseStatus::Processing)),
            (8, status_answer(&other_phase, ResponseStatus::Ok)),
            (8, status_answer(&other_worker, ResponseStatus::Ok)),
            (9, status_answer(&id, ResponseStatus::Ok)),
        ] {
            fixture.hub.handle_worker_response(from, response);
            fixture.hub.finish_ready_tasks(Instant::now());
            assert_eq!(
                worker_state(&fixture.hub.server, 8),
                Some(RunState::NotAnswering)
            );
            assert_eq!(
                fixture.hub.server.workers[&fixture.old_token].run_state,
                RunState::Running
            );
        }
        assert_eq!(
            worker_state(&fixture.hub.server, 9),
            Some(RunState::NotAnswering)
        );
        flush_client_responses(
            &mut fixture.hub,
            fixture.client_token,
            &mut fixture.client_peer,
        );
        assert!(
            fixture.client_peer.read_message().is_err(),
            "an answer that proves nothing must not answer the client"
        );
    }

    #[test]
    fn upgrade_readiness_ok_promotes_only_the_replacement_then_stops_the_old_worker() {
        let mut fixture = upgrade_readiness_fixture();
        let id = fixture.readiness_id.clone();
        fixture
            .hub
            .handle_worker_response(8, status_answer(&id, ResponseStatus::Ok));
        fixture.hub.finish_ready_tasks(Instant::now());

        assert_eq!(
            worker_state(&fixture.hub.server, 8),
            Some(RunState::Running)
        );
        assert_eq!(
            worker_state(&fixture.hub.server, 9),
            Some(RunState::NotAnswering),
            "only the replacement is promoted"
        );
        assert_eq!(
            fixture.hub.server.workers[&fixture.old_token].run_state,
            RunState::Stopping
        );
        let to_old = drain_worker_requests(&mut fixture.hub.server, &mut fixture.old_side);
        assert!(
            matches!(
                to_old.as_slice(),
                [WorkerRequest {
                    content: Request {
                        request_type: Some(RequestType::SoftStop(_))
                    },
                    ..
                }]
            ),
            "exactly one SoftStop for the old worker: {to_old:?}"
        );
        flush_client_responses(
            &mut fixture.hub,
            fixture.client_token,
            &mut fixture.client_peer,
        );
        let processing = fixture
            .client_peer
            .read_message()
            .expect("the drain is reported");
        assert!(
            processing
                .message
                .contains("Soft stopping worker with id 7")
        );
        assert!(fixture.client_peer.read_message().is_err());
        assert!(fixture.new_child.0.try_wait().expect("try_wait").is_none());
    }

    /// The old worker of an upgrade takes orders while it drains its sessions, and none
    /// after its `Ok` to the `SoftStop`: it exits without reading them, so a query that
    /// follows the upgrade failed with "worker 7 closed before answering" when it came
    /// before the end of the command channel.
    ///
    /// TO SEE THIS RED: in `WorkerSession::takes_orders`
    /// (`crates/bin/src/command/sessions.rs`), ignore `stop_finished`.
    #[test]
    fn a_query_after_a_worker_upgrade_does_not_wait_for_the_worker_that_left() {
        use sozu_command_lib::proto::command::{ClusterHashes, QueryClustersHashes};

        let mut fixture = upgrade_readiness_fixture();
        let hub = &mut fixture.hub;
        next_listener_handoff_order(hub, &mut fixture._new_side);
        let query = RequestType::QueryClustersHashes(QueryClustersHashes {});
        let hashes = |id: &str| WorkerResponse {
            content: Some(ContentType::ClusterHashes(ClusterHashes::default()).into()),
            ..status_answer(id, ResponseStatus::Ok)
        };
        hub.handle_worker_response(8, status_answer(&fixture.readiness_id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        let soft_stop = next_listener_handoff_order(hub, &mut fixture.old_side);
        let (client_token, mut client_peer) = register_observable_client(hub);

        for draining in [true, false] {
            if !draining {
                hub.handle_worker_response(7, status_answer(&soft_stop.id, ResponseStatus::Ok));
                hub.finish_ready_tasks(Instant::now());
                assert_eq!(
                    worker_state(&hub.server, 7),
                    Some(RunState::Stopping),
                    "the main has not seen the end of the old worker"
                );
            }
            let (server, client) = hub.get_client_mut(&client_token).expect("client");
            server.handle_client_request(client, query.to_owned().into());
            let to_new = next_listener_handoff_order(hub, &mut fixture._new_side);
            assert_eq!(to_new.content.request_type.as_ref(), Some(&query));
            hub.handle_worker_response(8, hashes(&to_new.id));
            let to_old = drain_worker_requests(&mut hub.server, &mut fixture.old_side);
            assert_eq!(to_old.len(), usize::from(draining), "{to_old:?}");
            for order in to_old {
                hub.handle_worker_response(7, hashes(&order.id));
            }
            hub.finish_ready_tasks(Instant::now());
            flush_client_responses(hub, client_token, &mut client_peer);
            let progress = client_peer.read_message().expect("the query is accepted");
            assert_eq!(progress.status(), ResponseStatus::Processing);
            let answer = client_peer.read_message().expect("the query is over");
            assert_eq!(answer.status(), ResponseStatus::Ok, "{answer:?}");
        }
    }

    /// A worker says at once that its soft stop is in progress. It then drains, and still
    /// takes every order.
    ///
    /// TO SEE THIS RED: in `WorkerSession::heed_stop_answer`
    /// (`crates/bin/src/command/sessions.rs`), do not look at the status.
    #[test]
    fn a_worker_whose_soft_stop_is_in_progress_still_takes_orders() {
        use sozu_command_lib::proto::command::QueryClustersHashes;

        let mut fixture = upgrade_readiness_fixture();
        let hub = &mut fixture.hub;
        next_listener_handoff_order(hub, &mut fixture._new_side);
        hub.handle_worker_response(8, status_answer(&fixture.readiness_id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        let farewell = next_listener_handoff_order(hub, &mut fixture.old_side);
        hub.handle_worker_response(7, WorkerResponse::processing(&farewell.id));
        assert!(hub.server.is_worker_reachable(7));

        let (token, _client) = register_observable_client(hub);
        let (server, client) = hub.get_client_mut(&token).expect("client");
        let query = RequestType::QueryClustersHashes(QueryClustersHashes {});
        server.handle_client_request(client, query.to_owned().into());
        let asked = next_listener_handoff_order(hub, &mut fixture.old_side);
        assert_eq!(asked.content.request_type, Some(query));

        hub.handle_worker_response(7, WorkerResponse::ok(&farewell.id));
        assert!(!hub.server.is_worker_reachable(7));
    }

    /// The replacement of worker 7 is ready: worker 7 drains and worker 8 serves. The main
    /// process knows an HTTP listener that nobody listens on. Returns its activation and
    /// its deactivation.
    fn drain_the_old_worker(fixture: &mut UpgradeReadinessFixture) -> [RequestType; 2] {
        use sozu_command_lib::proto::command::{
            ActivateListener, DeactivateListener, ListenerType,
        };

        let hub = &mut fixture.hub;
        next_listener_handoff_order(hub, &mut fixture._new_side);
        hub.handle_worker_response(8, status_answer(&fixture.readiness_id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        next_listener_handoff_order(hub, &mut fixture.old_side);
        assert_eq!(worker_state(&hub.server, 7), Some(RunState::Stopping));
        assert_eq!(worker_state(&hub.server, 8), Some(RunState::Running));

        let address = add_active_http_listener(hub, 8093);
        let deactivation = RequestType::DeactivateListener(DeactivateListener {
            address,
            proxy: ListenerType::Http.into(),
            to_scm: false,
            interface: None,
        });
        let accepted = hub.server.state.dispatch(&deactivation.to_owned().into());
        accepted.expect("an active listener");
        let activation = RequestType::ActivateListener(ActivateListener {
            address,
            proxy: ListenerType::Http.into(),
            from_scm: false,
            interface: None,
        });
        [activation, deactivation]
    }

    /// A worker that leaves refuses to listen and to stop listening: it has closed its
    /// sockets. The client was told that the order had failed, though the worker that takes
    /// over had done it. Every other order still goes to both.
    ///
    /// TO SEE THIS RED: in `Server::scatter_on`, let `spares_leaving_workers` be `false`.
    #[test]
    fn a_worker_that_leaves_is_not_asked_to_listen_nor_to_stop_listening() {
        use sozu_command_lib::proto::command::Cluster;

        let mut fixture = upgrade_readiness_fixture();
        let orders = drain_the_old_worker(&mut fixture);
        let hub = &mut fixture.hub;
        let (token, mut client_peer) = register_observable_client(hub);
        let cluster = RequestType::AddCluster(Cluster {
            cluster_id: "red".to_owned(),
            ..Default::default()
        });
        for (order, is_for_both) in [(cluster, true)]
            .into_iter()
            .chain(orders.map(|order| (order, false)))
        {
            let (server, client) = hub.get_client_mut(&token).expect("client");
            server.handle_client_request(client, order.to_owned().into());
            let to_new = next_listener_handoff_order(hub, &mut fixture._new_side);
            assert_eq!(to_new.content.request_type.as_ref(), Some(&order));
            hub.handle_worker_response(8, WorkerResponse::ok(&to_new.id));
            let to_old = drain_worker_requests(&mut hub.server, &mut fixture.old_side);
            assert_eq!(to_old.len(), usize::from(is_for_both), "{to_old:?}");
            for order in to_old {
                hub.handle_worker_response(7, WorkerResponse::ok(&order.id));
            }
            hub.finish_ready_tasks(Instant::now());
            flush_client_responses(hub, token, &mut client_peer);
            let progress = client_peer.read_message().expect("the order is accepted");
            assert_eq!(progress.status(), ResponseStatus::Processing);
            let answer = client_peer.read_message().expect("the order is over");
            assert_eq!(answer.status(), ResponseStatus::Ok, "{answer:?}");
        }
    }

    /// The same, for the activation that a saved state holds.
    ///
    /// TO SEE THIS RED: in `Server::scatter_on`, let `spares_leaving_workers` be `false`.
    #[test]
    fn a_state_loaded_while_a_worker_leaves_has_the_others_listen() {
        let mut fixture = upgrade_readiness_fixture();
        let [activation, _] = drain_the_old_worker(&mut fixture);
        let hub = &mut fixture.hub;
        let accepted = hub.server.state.dispatch(&activation.to_owned().into());
        accepted.expect("an inactive listener");
        let files = tempfile::tempdir().expect("a directory");
        let path = files.path().join("state.json");
        crate::command::requests::write_state_file(&hub.server.state, &path).expect("saved");
        hub.server.state = ConfigState::new();

        let (token, mut client_peer) = register_observable_client(hub);
        let (server, client) = hub.get_client_mut(&token).expect("client");
        let path = path.display().to_string();
        crate::command::requests::load_state(server, Some(client), &path);
        let is_activation =
            |order: &WorkerRequest| order.content.request_type.as_ref() == Some(&activation);
        for (worker, side, activations) in [
            (7, &mut fixture.old_side, 0),
            (8, &mut fixture._new_side, 1),
        ] {
            let orders = drain_worker_requests(&mut hub.server, side);
            let asked = orders.iter().filter(|order| is_activation(order)).count();
            assert_eq!(asked, activations, "worker {worker}: {orders:?}");
            assert_eq!(orders.len(), 1 + activations, "worker {worker}: {orders:?}");
            for order in orders {
                hub.handle_worker_response(worker, WorkerResponse::ok(&order.id));
            }
        }
        hub.finish_ready_tasks(Instant::now());
        flush_client_responses(hub, token, &mut client_peer);
        let mut answers = std::iter::from_fn(|| client_peer.read_message().ok());
        let answer = answers.by_ref().last().expect("the load is over");
        assert_eq!(answer.status(), ResponseStatus::Ok, "{answer:?}");
        assert_eq!(hub.server.state.http_listeners.len(), 1);
        assert!(hub.server.state.http_listeners.values().all(|l| l.active));
    }

    /// When every worker leaves, they are asked all the same: with nobody to ask, the order
    /// would be reported as done.
    ///
    /// TO SEE THIS RED: in `Server::scatter_on`, let `spares_leaving_workers` look at the
    /// order only.
    #[test]
    fn an_activation_is_refused_when_every_worker_leaves() {
        let mut fixture = upgrade_readiness_fixture();
        let [activation, _] = drain_the_old_worker(&mut fixture);
        let hub = &mut fixture.hub;
        for worker in hub.server.workers.values_mut() {
            worker.run_state = RunState::Stopping;
        }
        let (token, mut client_peer) = register_observable_client(hub);
        let (server, client) = hub.get_client_mut(&token).expect("client");
        server.handle_client_request(client, activation.to_owned().into());
        for (worker, side) in [
            (7, &mut fixture.old_side),
            (8, &mut fixture._new_side),
            (9, &mut fixture._other_side),
        ] {
            let order = next_listener_handoff_order(hub, side);
            assert_eq!(order.content.request_type.as_ref(), Some(&activation));
            hub.handle_worker_response(worker, WorkerResponse::error(&order.id, "it leaves"));
        }
        hub.finish_ready_tasks(Instant::now());
        flush_client_responses(hub, token, &mut client_peer);
        let progress = client_peer.read_message().expect("the order is accepted");
        assert_eq!(progress.status(), ResponseStatus::Processing);
        let answer = client_peer.read_message().expect("the order is over");
        assert_eq!(answer.status(), ResponseStatus::Failure, "{answer:?}");
    }

    /// A worker that is starting gets no order sent to all before it is ready, so those that
    /// leave are still the only ones to ask.
    ///
    /// TO SEE THIS RED: in `Server::scatter_on`, let `spares_leaving_workers` not look at
    /// `Server::receives_broadcast`.
    #[test]
    fn an_activation_is_refused_when_the_worker_that_stays_is_starting() {
        let mut fixture = upgrade_readiness_fixture();
        let [activation, _] = drain_the_old_worker(&mut fixture);
        let hub = &mut fixture.hub;
        for worker in hub.server.workers.values_mut() {
            worker.run_state = match worker.id {
                8 => RunState::NotAnswering,
                _ => RunState::Stopping,
            };
        }
        assert!(hub.server.startup_workers.is_empty(), "premise");
        let (token, mut client_peer) = register_observable_client(hub);
        let (server, client) = hub.get_client_mut(&token).expect("client");
        server.handle_client_request(client, activation.to_owned().into());
        for (worker, side) in [(7, &mut fixture.old_side), (9, &mut fixture._other_side)] {
            let order = next_listener_handoff_order(hub, side);
            assert_eq!(order.content.request_type.as_ref(), Some(&activation));
            hub.handle_worker_response(worker, WorkerResponse::error(&order.id, "it leaves"));
        }
        let to_new = drain_worker_requests(&mut hub.server, &mut fixture._new_side);
        assert!(to_new.is_empty(), "{to_new:?}");
        hub.finish_ready_tasks(Instant::now());
        flush_client_responses(hub, token, &mut client_peer);
        let progress = client_peer.read_message().expect("the order is accepted");
        assert_eq!(progress.status(), ResponseStatus::Processing);
        let answer = client_peer.read_message().expect("the order is over");
        assert_eq!(answer.status(), ResponseStatus::Failure, "{answer:?}");
    }

    /// A worker that has finished its stop did not do what it was asked before, and did
    /// not read: only the orders to stop end with `Ok`.
    ///
    /// TO SEE THIS RED: in `CommandHub::fail_in_flight_requests_of_worker`
    /// (`crates/bin/src/command/server/workers.rs`), answer `Ok` to every order of a
    /// worker that has finished.
    #[test]
    fn an_order_that_a_finished_worker_left_unread_fails() {
        let mut fixture = upgrade_readiness_fixture();
        let hub = &mut fixture.hub;
        next_listener_handoff_order(hub, &mut fixture._new_side);
        hub.handle_worker_response(8, status_answer(&fixture.readiness_id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        let farewell = next_listener_handoff_order(hub, &mut fixture.old_side);

        let (token, mut client_peer) = register_observable_client(hub);
        let (server, client) = hub.get_client_mut(&token).expect("client");
        let change = RequestType::AddCluster(Cluster {
            cluster_id: "red".to_owned(),
            ..Default::default()
        });
        server.handle_client_request(client, change.into());
        next_listener_handoff_order(hub, &mut fixture.old_side);
        let to_new = next_listener_handoff_order(hub, &mut fixture._new_side);
        hub.handle_worker_response(8, WorkerResponse::ok(&to_new.id));
        hub.handle_worker_response(7, WorkerResponse::ok(&farewell.id));
        hub.on_worker_channel_closed(&fixture.old_token, 7);

        hub.finish_ready_tasks(Instant::now());
        flush_client_responses(hub, token, &mut client_peer);
        let progress = client_peer.read_message().expect("the change is accepted");
        assert_eq!(progress.status(), ResponseStatus::Processing);
        let answer = client_peer.read_message().expect("the change is over");
        assert_eq!(answer.status(), ResponseStatus::Failure, "{answer:?}");
        assert!(
            answer.message.contains("worker 7 closed before answering"),
            "{answer:?}"
        );
    }

    /// The old worker of an upgrade that has finished exits without an answer to the stop
    /// of the service that follows. It was counted as a worker that failed to stop.
    ///
    /// TO SEE THIS RED: in `CommandHub::fail_in_flight_requests_of_worker`
    /// (`crates/bin/src/command/server/workers.rs`), answer `Failure` to every order.
    #[test]
    fn a_stop_after_a_worker_upgrade_succeeds_without_an_answer_of_the_worker_that_finished() {
        use sozu_command_lib::proto::command::HardStop;

        let stops = [
            RequestType::SoftStop(SoftStop {}),
            RequestType::HardStop(HardStop {}),
        ];
        for (stop, has_finished) in stops.iter().flat_map(|stop| [(stop, false), (stop, true)]) {
            let mut fixture = upgrade_readiness_fixture();
            let hub = &mut fixture.hub;
            next_listener_handoff_order(hub, &mut fixture._new_side);
            hub.handle_worker_response(8, status_answer(&fixture.readiness_id, ResponseStatus::Ok));
            hub.finish_ready_tasks(Instant::now());
            let farewell = next_listener_handoff_order(hub, &mut fixture.old_side);
            if has_finished {
                hub.handle_worker_response(7, status_answer(&farewell.id, ResponseStatus::Ok));
                hub.finish_ready_tasks(Instant::now());
            }

            let (token, mut client) = register_observable_client(hub);
            begin_stop(
                &mut hub.server,
                Some(token),
                matches!(stop, RequestType::HardStop(_)),
            );
            // It reaches the old worker in any case: nothing proves that its process is gone.
            let order = next_listener_handoff_order(hub, &mut fixture.old_side);
            assert_eq!(order.content.request_type.as_ref(), Some(stop));
            if !has_finished {
                hub.handle_worker_response(7, status_answer(&order.id, ResponseStatus::Ok));
            }
            hub.on_worker_channel_closed(&fixture.old_token, 7);
            for (worker, side) in [(8, &mut fixture._new_side), (9, &mut fixture._other_side)] {
                let order = next_listener_handoff_order(hub, side);
                assert_eq!(order.content.request_type.as_ref(), Some(stop));
                hub.handle_worker_response(worker, status_answer(&order.id, ResponseStatus::Ok));
            }
            let answer = next_stop_response(hub, token, &mut client);
            assert_eq!(answer.status(), ResponseStatus::Ok, "{answer:?}");
            assert!(
                answer.message.contains("closed 3 workers, 0 errors"),
                "{answer:?}"
            );
            assert_eq!(hub.server.run_state, ServerState::Stopping);
        }
    }

    /// A worker that has finished the stop of the service is not asked what a client
    /// wants to know, while the others drain. A hard stop that follows does not count it
    /// as a worker that failed to stop.
    ///
    /// TO SEE THIS RED: in `CommandHub::handle_worker_response`, do not call
    /// `WorkerSession::heed_stop_answer`.
    #[test]
    fn a_worker_that_finished_the_stop_of_the_service_is_asked_nothing_more() {
        use sozu_command_lib::proto::command::{HardStop, QueryClustersHashes};

        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 30;
        let first_child = register_waitable_worker(&mut hub, 7);
        let mut first = first_child.channel_peer;
        let (mut other, _other_scm) = register_ready_test_worker(&mut hub.server, 8, 4096, 65536);
        let mut soft = submit_stop(&mut hub, RequestType::SoftStop(SoftStop {}));
        let order = next_listener_handoff_order(&mut hub, &mut first);
        next_listener_handoff_order(&mut hub, &mut other);
        hub.handle_worker_response(7, status_answer(&order.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());

        let (token, _client) = register_observable_client(&mut hub);
        let (server, client) = hub.get_client_mut(&token).expect("client");
        let query = RequestType::QueryClustersHashes(QueryClustersHashes {});
        server.handle_client_request(client, query.into());
        next_listener_handoff_order(&mut hub, &mut other);
        let to_first = drain_worker_requests(&mut hub.server, &mut first);
        assert!(to_first.is_empty(), "{to_first:?}");

        let mut hard = submit_stop(&mut hub, RequestType::HardStop(HardStop {}));
        next_listener_handoff_order(&mut hub, &mut first);
        hub.on_worker_channel_closed(&first_child.token, 7);
        let order = next_listener_handoff_order(&mut hub, &mut other);
        hub.handle_worker_response(8, status_answer(&order.id, ResponseStatus::Ok));
        assert!(!hub.run());
        assert_stop_reply_before_eof(&mut soft, &[ResponseStatus::Ok]);
        assert_stop_reply_before_eof(&mut hard, &[ResponseStatus::Ok]);
    }

    /// The `Ok` to a `SoftStop` can come after the deadline of the task that sent it. The
    /// answer has no task left, and the worker leaves all the same.
    ///
    /// TO SEE THIS RED: in `CommandHub::handle_worker_response`, call
    /// `WorkerSession::heed_stop_answer` once the route is found.
    #[test]
    fn a_worker_that_finishes_after_the_deadline_of_its_stop_gets_no_other_order() {
        use sozu_command_lib::proto::command::QueryClustersHashes;

        let mut hub = create_test_hub();
        let (mut worker, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let (mut other, _other_scm) = register_ready_test_worker(&mut hub.server, 8, 4096, 65536);
        hub.server.scatter(
            RequestType::SoftStop(SoftStop {}).into(),
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: Default::default(),
            }),
            Timeout::Custom(Duration::from_secs(1)),
            Some(7),
        );
        let stop = next_listener_handoff_order(&mut hub, &mut worker);
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(2));
        assert!(hub.server.in_flight.is_empty(), "nobody waits for it");
        assert!(hub.server.is_worker_reachable(7), "it still drains");
        // The id that another worker would have for it says nothing of this one.
        hub.handle_worker_response(
            7,
            status_answer(&stop.id.replacen("7-", "8-", 1), ResponseStatus::Ok),
        );
        assert!(hub.server.is_worker_reachable(7), "it still drains");
        hub.handle_worker_response(7, status_answer(&stop.id, ResponseStatus::Ok));
        assert!(!hub.server.is_worker_reachable(7));

        let (token, _client) = register_observable_client(&mut hub);
        let (server, client) = hub.get_client_mut(&token).expect("client");
        let query = RequestType::QueryClustersHashes(QueryClustersHashes {});
        server.handle_client_request(client, query.to_owned().into());
        next_listener_handoff_order(&mut hub, &mut other);
        assert!(drain_worker_requests(&mut hub.server, &mut worker).is_empty());

        // Nor when it is named, alone or among others.
        let task = || {
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: Default::default(),
            })
        };
        let named = query.to_owned().into();
        hub.server.scatter(named, task(), Timeout::None, Some(7));
        assert!(drain_worker_requests(&mut hub.server, &mut worker).is_empty());
        let named = query.into();
        hub.server.scatter_to(named, task(), Timeout::None, &[7, 8]);
        next_listener_handoff_order(&mut hub, &mut other);
        assert!(drain_worker_requests(&mut hub.server, &mut worker).is_empty());
    }

    #[test]
    fn reversible_handoff_refuses_listener_changes_until_replacement_activation() {
        use sozu_command_lib::proto::command::{ActivateListener, ListListeners, ListenerType};

        let hub = &mut create_test_hub();
        hub.server.config.worker_timeout = 30;
        let (upgrade_client, _upgrade_peer) = register_observable_client(hub);
        let (mut old_peer, _old_scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let (ref mut new_peer, _new_scm) = register_test_worker(&mut hub.server, 8, 4096, 65536);
        let old_token = hub.server.get_active_worker_by_id(7).expect("source").token;
        let (client_token, mut client_peer) = register_observable_client(hub);
        let address = add_active_http_listener(hub, 10_000);
        let key = address.to_owned().into();
        hub.server
            .state
            .http_listeners
            .get_mut(&key)
            .unwrap()
            .active = false;
        let activate = RequestType::ActivateListener(ActivateListener {
            address,
            proxy: ListenerType::Http.into(),
            from_scm: false,
            interface: None,
        });
        hub.server
            .retain_listener_handoff_replacement(7, 8, "transfer".to_owned());
        let job = crate::command::upgrade::awaiting_readiness_task(
            upgrade_client,
            old_token,
            7,
            8,
            Some("transfer".to_owned()),
        );
        hub.server.begin_worker_initialization(8, job);
        let initial_status = next_listener_handoff_order(hub, new_peer);
        assert!(matches!(
            initial_status.content.request_type,
            Some(RequestType::Status(_))
        ));
        hub.handle_worker_response(8, status_answer(&initial_status.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        let resume = next_listener_handoff_order(hub, new_peer);
        assert!(matches!(
            resume.content.request_type,
            Some(RequestType::ListenerHandoff(handoff)) if handoff.resume()
        ));

        let temp = tempfile::tempdir().expect("temporary configuration directory");
        let unopened = temp.path().join("unopened").display().to_string();
        for active in [false, true] {
            if active {
                hub.finish_ready_tasks(Instant::now());
            }
            for request in [
                activate.clone(),
                RequestType::LoadState(unopened.clone()),
                RequestType::ReloadConfiguration(unopened.clone()),
            ] {
                let (server, client) = hub.get_client_mut(&client_token).expect("client");
                server.handle_client_request(client, request.clone().into());
                let worker_orders = drain_worker_requests(&mut hub.server, new_peer);
                assert!(
                    worker_orders.is_empty(),
                    "a paused replacement received a listener mutation: {worker_orders:?}"
                );
                assert!(!hub.server.state.http_listeners[&key].active);
                flush_client_responses(hub, client_token, &mut client_peer);
                let response = client_peer.read_message().expect("immediate busy response");
                assert_eq!(response.status, ResponseStatus::Failure as i32);
                assert!(
                    response.message.contains("listener handoff"),
                    "{request:?}: {response:?}"
                );
            }
            assert!(matches!(
                hub.generate_upgrade_data(client_token),
                Err(HubError::RestoreTask(
                    TaskSnapshotError::WorkerReadinessInFlight
                ))
            ));
        }

        let (server, client) = hub.get_client_mut(&client_token).expect("client");
        server.handle_client_request(client, RequestType::ListListeners(ListListeners {}).into());
        flush_client_responses(hub, client_token, &mut client_peer);
        assert_eq!(
            client_peer.read_message().unwrap().status,
            ResponseStatus::Ok as i32
        );

        let safe = RequestType::SetMaxConnectionsPerIp(37);
        let (server, client) = hub.get_client_mut(&client_token).expect("client");
        server.handle_client_request(client, safe.clone().into());
        for (id, peer) in [(8, &mut *new_peer), (7, &mut old_peer)] {
            let order = next_listener_handoff_order(hub, peer);
            assert_eq!(order.content.request_type, Some(safe.clone()));
            hub.handle_worker_response(id, status_answer(&order.id, ResponseStatus::Ok));
        }
        hub.finish_ready_tasks(Instant::now());
        flush_client_responses(hub, client_token, &mut client_peer);
        assert_eq!(
            client_peer.read_message().unwrap().status,
            ResponseStatus::Processing as i32
        );
        assert_eq!(
            client_peer.read_message().unwrap().status,
            ResponseStatus::Ok as i32
        );

        hub.handle_worker_response(8, status_answer(&resume.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(worker_state(&hub.server, 7), Some(RunState::Stopping));
        assert_eq!(worker_state(&hub.server, 8), Some(RunState::Running));
        let (server, client) = hub.get_client_mut(&client_token).expect("client");
        server.handle_client_request(client, activate.clone().into());
        assert_eq!(
            next_listener_handoff_order(hub, new_peer)
                .content
                .request_type,
            Some(activate),
            "listener activation is admitted while the source drains"
        );
        assert!(hub.server.state.http_listeners[&key].active);
    }

    fn start_unacknowledged_replacement_activation(
        hub: &mut CommandHub,
        client_token: Token,
        (source_id, replacement_id): (WorkerId, WorkerId),
        replacement_peer: &mut Channel<WorkerResponse, WorkerRequest>,
    ) -> WorkerRequest {
        let source_token = hub.server.get_active_worker_by_id(source_id).unwrap().token;
        let transfer_id = "test-recovery".to_owned();
        hub.server.retain_listener_handoff_replacement(
            source_id,
            replacement_id,
            transfer_id.to_owned(),
        );
        let job = crate::command::upgrade::awaiting_readiness_task(
            client_token,
            source_token,
            source_id,
            replacement_id,
            Some(transfer_id),
        );
        hub.server.begin_worker_initialization(replacement_id, job);
        let initial_status = next_listener_handoff_order(hub, replacement_peer);
        assert!(matches!(
            initial_status.content.request_type,
            Some(RequestType::Status(_))
        ));
        hub.handle_worker_response(
            replacement_id,
            status_answer(&initial_status.id, ResponseStatus::Ok),
        );
        hub.finish_ready_tasks(Instant::now());
        let activate = next_listener_handoff_order(hub, replacement_peer);
        assert!(
            matches!(&activate.content.request_type, Some(RequestType::ListenerHandoff(handoff)) if handoff.resume())
        );
        activate
    }

    #[test]
    fn reversible_activation_timeout_preserves_consumed_tcp_and_udp() {
        reversible_activation_with_live_replacement(false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reversible_activation_half_close_recovers_after_live_replacement_exits() {
        reversible_activation_with_live_replacement(true);
    }

    fn reversible_activation_with_live_replacement(half_close: bool) {
        use clap::Parser;
        use std::net::{TcpListener, TcpStream, UdpSocket};

        use sozu_command_lib::{
            config::{ConfigBuilder, FileConfig, ListenerBuilder},
            proto::command::{
                ActivateListener, AddBackend, Cluster, ListenerType, LoadBalancingParams,
                RequestTcpFrontend, RequestUdpFrontend,
            },
        };

        if let Ok(args) = std::env::var("SOZU_TEST_PAUSED_WORKER_ARGS") {
            let args = crate::cli::Args::parse_from(
                std::iter::once("sozu").chain(args.split_ascii_whitespace()),
            );
            let crate::cli::SubCmd::Worker {
                id,
                fd,
                scm,
                configuration_state_fd,
                command_buffer_size,
                max_command_buffer_size,
                listener_scm_batches,
                paused_listener_transfer,
            } = args.cmd
            else {
                panic!("only the worker entry point is used");
            };
            assert!(paused_listener_transfer.is_some());
            crate::worker::begin_worker_process(
                fd,
                scm,
                configuration_state_fd,
                id,
                command_buffer_size,
                max_command_buffer_size.unwrap_or(DEFAULT_MAX_COMMAND_BUFFER_SIZE),
                ListenerBootstrap {
                    batched: listener_scm_batches,
                    paused_transfer: paused_listener_transfer.as_deref(),
                },
            )
            .expect("run replacement worker");
            return;
        }

        let mut hub = create_test_hub();
        hub.server.config = ConfigBuilder::new(
            FileConfig {
                max_connections: Some(16),
                min_buffers: Some(4),
                max_buffers: Some(32),
                worker_timeout: Some(1),
                ..Default::default()
            },
            "",
        )
        .into_config()
        .expect("worker configuration");
        let dir = tempfile::tempdir().expect("worker wrapper directory");
        let wrapper = dir.path().join("worker");
        let script = dir.path().join("worker.txt");
        let executable = std::env::current_exe().unwrap();
        let executable = executable.to_string_lossy().replace('\'', "'\"'\"'");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nexport SOZU_TEST_PAUSED_WORKER_ARGS=\"$*\"\nexec '{executable}' --exact {}\n",
                concat!(module_path!(), "::reversible_activation_timeout_preserves_consumed_tcp_and_udp")
                    .split_once("::")
                    .unwrap()
                    .1,
            ),
        )
        .unwrap();
        install_executable(&script, &wrapper).unwrap();
        hub.server.executable_path = wrapper.to_string_lossy().into_owned();

        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tcp_backend = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp_backend = UdpSocket::bind("127.0.0.1:0").unwrap();
        tcp.set_nonblocking(true).unwrap();
        udp.set_nonblocking(true).unwrap();
        tcp_backend.set_nonblocking(true).unwrap();
        let tcp_address = tcp.local_addr().unwrap();
        let udp_address = udp.local_addr().unwrap();
        for (cluster, address, backend, proxy, add, frontend) in [
            (
                "tcp",
                tcp_address,
                tcp_backend.local_addr().unwrap(),
                ListenerType::Tcp,
                RequestType::AddTcpListener(
                    ListenerBuilder::new_tcp(tcp_address.into())
                        .to_tcp(None)
                        .unwrap(),
                ),
                RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: "tcp".to_owned(),
                    address: tcp_address.into(),
                    ..Default::default()
                }),
            ),
            (
                "udp",
                udp_address,
                udp_backend.local_addr().unwrap(),
                ListenerType::Udp,
                RequestType::AddUdpListener(
                    ListenerBuilder::new_udp(udp_address.into())
                        .to_udp(None)
                        .unwrap(),
                ),
                RequestType::AddUdpFrontend(RequestUdpFrontend {
                    cluster_id: "udp".to_owned(),
                    address: udp_address.into(),
                    ..Default::default()
                }),
            ),
        ] {
            for request in [
                add,
                RequestType::ActivateListener(ActivateListener {
                    address: address.into(),
                    proxy: proxy.into(),
                    ..Default::default()
                }),
                RequestType::AddCluster(Cluster {
                    cluster_id: cluster.to_owned(),
                    ..Default::default()
                }),
                frontend,
                RequestType::AddBackend(AddBackend {
                    cluster_id: cluster.to_owned(),
                    backend_id: "test".to_owned(),
                    address: backend.into(),
                    load_balancing_parameters: Some(LoadBalancingParams::default()),
                    ..Default::default()
                }),
            ] {
                hub.server
                    .state
                    .dispatch(&request.into())
                    .expect("configure the traffic path");
            }
        }

        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (source_peer, source_scm, _scm_peer) = listener_handoff_test_worker(&mut hub);
        let source_token = hub.server.get_active_worker_by_id(7).unwrap().token;
        let transfer = "paused-replacement";
        let (replacement_id, replacement_token) = hub
            .server
            .launch_worker_awaiting_status(
                Some(Listeners {
                    tcp: vec![(tcp_address.into(), tcp.try_clone().unwrap().into_raw_fd())],
                    udp: vec![(udp_address.into(), udp.try_clone().unwrap().into_raw_fd())],
                    ..Default::default()
                }),
                Some((7, transfer)),
                |id| {
                    crate::command::upgrade::awaiting_readiness_task(
                        client_token,
                        source_token,
                        7,
                        id,
                        Some(transfer.to_owned()),
                    )
                },
            )
            .expect("launch the paused replacement");
        hub.server
            .retain_listener_handoff_replacement(7, replacement_id, transfer.to_owned());
        let mut fixture = LegacyReplacementFixture {
            child: Pid::from_raw(hub.server.workers[&replacement_token].pid),
            hub,
            source_peer,
            _source_scm: source_scm,
            replacement_token,
        };
        for _ in 0..2 {
            fixture.hub.advance_listener_forwards();
        }
        assert!(fixture.hub.server.listener_forwards.is_empty());
        let hub = &mut fixture.hub;
        let timeout = Duration::from_secs(3);
        let mut tcp_client = TcpStream::connect_timeout(&tcp_address, timeout).unwrap();
        tcp_client.set_read_timeout(Some(timeout)).unwrap();
        tcp_client.write_all(b"queued").unwrap();
        let udp_client = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp_client.set_read_timeout(Some(timeout)).unwrap();
        udp_backend.set_read_timeout(Some(timeout)).unwrap();
        udp_client.send_to(b"queued datagram", udp_address).unwrap();

        let status = read_replacement_reply(hub, replacement_token);
        assert_eq!(status.status(), ResponseStatus::Ok);
        assert_eq!(
            tcp_backend.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        let mut bytes = [0; 32];
        assert_eq!(
            udp.peek_from(&mut bytes).unwrap().0,
            b"queued datagram".len()
        );
        hub.handle_worker_response(replacement_id, status);
        hub.finish_ready_tasks(Instant::now());
        let lost_ack = read_replacement_reply(hub, replacement_token);
        assert_eq!(lost_ack.status(), ResponseStatus::Ok);

        let mut tcp_back = {
            let deadline = Instant::now() + timeout;
            loop {
                match tcp_backend.accept() {
                    Ok((stream, _)) => break stream,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "TCP connection did not reach its backend"
                        );
                        std::thread::yield_now();
                    }
                    Err(err) => panic!("TCP backend accept: {err}"),
                }
            }
        };
        tcp_back.set_read_timeout(Some(timeout)).unwrap();
        tcp_back.read_exact(&mut bytes[..6]).unwrap();
        assert_eq!(&bytes[..6], b"queued");
        let (len, upstream) = udp_backend
            .recv_from(&mut bytes)
            .expect("replacement forwarded UDP");
        assert_eq!(&bytes[..len], b"queued datagram");
        assert_eq!(
            udp.peek_from(&mut bytes).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );

        if half_close {
            let (mutation_token, mut mutation_peer) = register_observable_client(hub);
            let worker = hub.server.workers.get_mut(&replacement_token).unwrap();
            let endpoint_paths = [worker.channel.fd(), worker.scm_fd().unwrap()]
                .map(|fd| format!("/proc/self/fd/{fd}"));
            let endpoint_links = endpoint_paths
                .each_ref()
                .map(|path| std::fs::read_link(path).expect("open replacement descriptor"));
            // Close only the response direction. The replacement can still read its
            // command socket, so it keeps serving until main closes the other direction.
            worker.channel.sock.shutdown(Shutdown::Read).unwrap();
            tcp_back.write_all(b"still live").unwrap();
            tcp_client.read_exact(&mut bytes[..10]).unwrap();
            assert_eq!(&bytes[..10], b"still live");
            worker.update_readiness(Ready::READABLE);
            assert!(matches!(worker.ready(), WorkerResult::CloseSession));
            hub.on_worker_channel_closed(&replacement_token, replacement_id);
            assert!(!hub.server.workers[&replacement_token].process_stop_proven);
            assert!(drain_worker_requests(&mut hub.server, &mut fixture.source_peer).is_empty());

            let mutation = RequestType::SetMaxConnectionsPerIp(37);
            let (server, client) = hub.get_client_mut(&mutation_token).unwrap();
            server.handle_client_request(client, mutation.to_owned().into());
            flush_client_responses(hub, mutation_token, &mut mutation_peer);
            let refusal = mutation_peer
                .read_message()
                .expect("fleet mutation refusal");
            assert_eq!(refusal.status(), ResponseStatus::Failure);
            assert!(
                refusal.message.contains("replacement worker"),
                "{refusal:?}"
            );

            hub.finish_ready_tasks(Instant::now());
            hub.wait_for_test_replacement_fence(7);
            assert_eq!(hub.server.workers[&replacement_token].pid, 0);
            assert_eq!(
                waitpid(fixture.child, Some(WaitPidFlag::WNOHANG)),
                Err(Errno::ECHILD),
                "main must reap the exact replacement before resuming the source"
            );
            assert_eq!(
                tcp_backend.accept().unwrap_err().kind(),
                ErrorKind::WouldBlock
            );
            assert_eq!(
                udp.peek_from(&mut bytes).unwrap_err().kind(),
                ErrorKind::WouldBlock
            );
            let resume = next_listener_handoff_order(hub, &mut fixture.source_peer);
            assert!(matches!(
                resume.content.request_type,
                Some(RequestType::ListenerHandoff(handoff))
                    if handoff.resume() && handoff.transfer_id == transfer
            ));
            hub.collect_unreferenced_restored_stopped_workers();
            assert!(!hub.server.workers.contains_key(&replacement_token));
            for (path, link) in endpoint_paths.iter().zip(endpoint_links) {
                assert_ne!(
                    std::fs::read_link(path).ok(),
                    Some(link),
                    "{path} still open"
                );
            }
            assert!(hub.server.listener_handoff_holds_listener_set());
            hub.handle_worker_response(7, status_answer(&resume.id, ResponseStatus::Ok));
            hub.finish_ready_tasks(Instant::now());
            assert!(!hub.server.listener_handoff_holds_listener_set());
            flush_client_responses(hub, client_token, &mut client_peer);
            let replies = crate::command::sessions::extract_messages(&mut client_peer);
            assert_eq!(replies.last().unwrap().status(), ResponseStatus::Failure);

            let (server, client) = hub.get_client_mut(&mutation_token).unwrap();
            server.handle_client_request(client, mutation.to_owned().into());
            assert_eq!(
                next_listener_handoff_order(hub, &mut fixture.source_peer)
                    .content
                    .request_type,
                Some(mutation),
                "the surviving source accepts mutations after recovery"
            );
            return;
        }

        let worker = hub.server.workers.get_mut(&replacement_token).unwrap();
        let unrelated = WorkerRequest {
            id: "x".repeat(worker.channel.max_buffer_size()),
            content: RequestType::Status(Status {}).into(),
        };
        assert!(matches!(
            worker.send(&unrelated),
            Err(sozu_command_lib::channel::ChannelError::MessageTooLarge { .. })
        ));
        assert!(
            Server::command_channel_open(worker),
            "an oversized local request must leave the activation channel usable"
        );

        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(2));
        assert_ne!(
            worker_state(&hub.server, replacement_id),
            Some(RunState::Stopped),
            "an absent activation reply fenced the replacement that owns the TCP session and UDP flow"
        );
        assert!(drain_worker_requests(&mut hub.server, &mut fixture.source_peer).is_empty());
        tcp_back.write_all(b"tcp reply").unwrap();
        tcp_client.read_exact(&mut bytes[..9]).unwrap();
        assert_eq!(&bytes[..9], b"tcp reply");
        udp_backend.send_to(b"udp reply", upstream).unwrap();
        let (len, origin) = udp_client.recv_from(&mut bytes).unwrap();
        assert_eq!(origin, udp_address);
        assert_eq!(&bytes[..len], b"udp reply");

        let retry_ack = read_replacement_reply(hub, replacement_token);
        assert_eq!(retry_ack.status(), ResponseStatus::Ok);
        assert_ne!(
            retry_ack.id, lost_ack.id,
            "the retry has its own response route"
        );
        hub.handle_worker_response(replacement_id, retry_ack);
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(
            worker_state(&hub.server, replacement_id),
            Some(RunState::Running)
        );
        let stop = next_listener_handoff_order(hub, &mut fixture.source_peer);
        assert!(matches!(
            stop.content.request_type,
            Some(RequestType::SoftStop(_))
        ));
        hub.handle_worker_response(7, status_answer(&stop.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        flush_client_responses(hub, client_token, &mut client_peer);
        let replies = crate::command::sessions::extract_messages(&mut client_peer);
        assert_eq!(replies.last().unwrap().status(), ResponseStatus::Ok);
        assert!(hub.server.listener_handoff_replacements.is_empty());
    }

    #[test]
    fn reversible_activation_unconfirmed_retains_ownership_after_client_deadline() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 1;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut source, _source_scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let (mut replacement, _replacement_scm) =
            register_test_worker(&mut hub.server, 8, 4096, 65536);
        let activate = start_unacknowledged_replacement_activation(
            &mut hub,
            client_token,
            (7, 8),
            &mut replacement,
        );
        let expired = || Instant::now() + Duration::from_secs(2);

        hub.finish_ready_tasks(expired());
        let retry = next_listener_handoff_order(&mut hub, &mut replacement);
        assert_eq!(retry.content, activate.content);
        hub.handle_worker_response(8, status_answer(&activate.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(expired());
        assert_eq!(hub.live_task_count(), 0);
        assert!(hub.server.in_flight.is_empty());
        assert!(hub.server.listener_handoff_replacements[&7].activation_requested);
        assert!(drain_worker_requests(&mut hub.server, &mut source).is_empty());
        flush_client_responses(&mut hub, client_token, &mut client_peer);
        let replies = crate::command::sessions::extract_messages(&mut client_peer);
        assert_eq!(replies.last().unwrap().status(), ResponseStatus::Failure);
        assert!(
            replies
                .last()
                .unwrap()
                .message
                .contains("source worker 7 stays paused")
        );

        let (server, client) = hub.get_client_mut(&client_token).unwrap();
        server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
        let retry = next_listener_handoff_order(&mut hub, &mut replacement);
        assert_eq!(retry.content, activate.content);
        hub.handle_worker_response(8, status_answer(&retry.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(worker_state(&hub.server, 8), Some(RunState::Running));
        let stop = next_listener_handoff_order(&mut hub, &mut source);
        assert!(matches!(
            stop.content.request_type,
            Some(RequestType::SoftStop(_))
        ));
        hub.finish_ready_tasks(expired());
        assert_eq!(hub.live_task_count(), 0);
        assert_eq!(worker_state(&hub.server, 7), Some(RunState::Stopping));
        assert_eq!(worker_state(&hub.server, 8), Some(RunState::Running));
        flush_client_responses(&mut hub, client_token, &mut client_peer);
        let replies = crate::command::sessions::extract_messages(&mut client_peer);
        assert_eq!(replies.last().unwrap().status(), ResponseStatus::Failure);
        assert!(
            replies
                .last()
                .unwrap()
                .message
                .contains("confirmed listener activation")
        );
    }

    /// A worker that handed its listeners over in several messages is waited for as long as
    /// they leave its sessions, and one `worker_timeout` more to answer. One that answers in
    /// time has stopped, and one that does not is reported.
    ///
    /// TO SEE THIS RED: in `UpgradeWorkerTask::stop_old_activate_new`
    /// (`crates/bin/src/command/upgrade.rs`), give `Timeout::Default` to an
    /// `already_activated` replacement, or `Timeout::None`.
    #[test]
    fn a_batched_upgrade_waits_for_the_drain_of_its_old_worker() {
        use sozu_command_lib::proto::command::{
            HttpListenerConfig, HttpsListenerConfig, TcpListenerConfig, UpdateTcpListenerConfig,
        };

        let address = |port| SocketAddress::new_v4(127, 0, 0, 1, port);
        // What the HTTP and the HTTPS listener say, then what a patch says to the TCP one.
        for (http, https, tcp, drain) in [
            (Some(0), None, None, 5),
            (None, Some(0), Some(3), 5),
            (Some(0), Some(12), Some(3), 12),
            (Some(0), Some(0), Some(30), 30),
            (Some(0), Some(0), None, 0),
            (Some(u32::MAX), None, None, u32::MAX),
        ] {
            for answers in [true, false] {
                let case = format!("{http:?}, {https:?}, {tcp:?}, answers: {answers}");
                let mut hub = create_test_hub();
                hub.server.config.worker_timeout = 10;
                let http = HttpListenerConfig {
                    address: address(80),
                    drain_timeout_seconds: http,
                    ..Default::default()
                };
                let https = HttpsListenerConfig {
                    address: address(443),
                    drain_timeout_seconds: https,
                    ..Default::default()
                };
                let listener = TcpListenerConfig {
                    address: address(25),
                    ..Default::default()
                };
                let patch = UpdateTcpListenerConfig {
                    address: address(25),
                    drain_timeout_seconds: tcp,
                    ..Default::default()
                };
                for order in [
                    RequestType::AddHttpListener(http),
                    RequestType::AddHttpsListener(https),
                    RequestType::AddTcpListener(listener),
                    RequestType::UpdateTcpListener(patch),
                ] {
                    let applied = hub.server.state.dispatch(&order.into());
                    applied.expect("the state takes it");
                }
                let (client, mut client_peer) = register_observable_client(&mut hub);
                let (mut source, _source_scm) =
                    register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
                let (mut replacement, _replacement_scm) =
                    register_test_worker(&mut hub.server, 8, 4096, 65536);
                let activate = start_unacknowledged_replacement_activation(
                    &mut hub,
                    client,
                    (7, 8),
                    &mut replacement,
                );
                let wait = Duration::from_secs(10 + u64::from(drain));
                let before = Instant::now() + wait;
                hub.handle_worker_response(8, status_answer(&activate.id, ResponseStatus::Ok));
                hub.finish_ready_tasks(Instant::now());
                let after = Instant::now() + wait;
                let stop = next_listener_handoff_order(&mut hub, &mut source);

                hub.finish_ready_tasks(before - Duration::from_millis(1));
                assert_eq!(hub.live_task_count(), 1, "{case}: it has time left");
                if answers {
                    hub.handle_worker_response(7, status_answer(&stop.id, ResponseStatus::Ok));
                    hub.finish_ready_tasks(before - Duration::from_millis(1));
                } else {
                    hub.finish_ready_tasks(after);
                }
                assert_eq!(hub.live_task_count(), 0, "{case}");
                flush_client_responses(&mut hub, client, &mut client_peer);
                let replies = crate::command::sessions::extract_messages(&mut client_peer);
                let last = replies.last().expect("the client has its answer");
                let (status, text) = match answers {
                    true => (ResponseStatus::Ok, "Upgrade successful"),
                    false => (
                        ResponseStatus::Failure,
                        "did not confirm completion of its soft stop before the deadline",
                    ),
                };
                assert_eq!(last.status(), status, "{case}: {last:?}");
                assert!(last.message.contains(text), "{case}: {last:?}");
            }
        }
    }

    #[test]
    fn reversible_activation_rejection_fences_but_disconnect_waits_for_exit() {
        for rejected in [true, false] {
            let mut hub = create_test_hub();
            let (client_token, _client_peer) = register_observable_client(&mut hub);
            let (mut source, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
            let mut replacement = register_waitable_worker(&mut hub, 8);
            hub.server
                .workers
                .get_mut(&replacement.token)
                .unwrap()
                .run_state = RunState::NotAnswering;
            let activate = start_unacknowledged_replacement_activation(
                &mut hub,
                client_token,
                (7, 8),
                &mut replacement.channel_peer,
            );
            if rejected {
                hub.handle_worker_response(8, status_answer(&activate.id, ResponseStatus::Failure));
                hub.finish_ready_tasks(Instant::now());
                // The rejection kills the replacement. Once the SIGKILL has
                // landed, a later `Server::try_reap_worker` of the same pass
                // may already reap it, so the kill is either still pending or
                // already proven (13 runs in 1000 in a 4-core container).
                let worker = &hub.server.workers[&replacement.token];
                assert!(
                    (worker.kill_requested && worker.stop_is_unconfirmed())
                        || (worker.exit_is_confirmed() && worker.exit_was_killed),
                    "the rejected replacement must be killed: kill_requested={}, \
                     process_stop_proven={}, exit_was_killed={}, run_state={:?}",
                    worker.kill_requested,
                    worker.process_stop_proven,
                    worker.exit_was_killed,
                    worker.run_state,
                );
            } else {
                // Give the supervisor a channel close with a live, waitable
                // replacement. Only the test terminates it.
                hub.on_worker_channel_closed(&replacement.token, 8);
                hub.finish_ready_tasks(Instant::now());
                assert!(!hub.server.workers[&replacement.token].process_stop_proven);
                assert!(replacement.child.0.try_wait().unwrap().is_none());
                assert!(drain_worker_requests(&mut hub.server, &mut source).is_empty());
                replacement.child.0.kill().unwrap();
            }
            hub.wait_for_test_replacement_fence(7);
            assert_eq!(hub.server.workers[&replacement.token].pid, 0);
            let resume = next_listener_handoff_order(&mut hub, &mut source);
            assert!(matches!(
                resume.content.request_type,
                Some(RequestType::ListenerHandoff(handoff)) if handoff.resume()
            ));
        }
    }

    fn restored_shutdown_source(
        hub: &mut CommandHub,
    ) -> (Token, Channel<WorkerResponse, WorkerRequest>) {
        let (peer, scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let token = hub.server.get_active_worker_by_id(7).expect("source").token;
        let mut source = hub.server.workers.remove(&token).expect("source session");
        hub.server
            .poll
            .registry()
            .deregister(&mut source.channel)
            .unwrap();
        source.pid = 4242;
        let snapshot = source.snapshot();
        let mut paused =
            WorkerSession::restore_paused(source.channel.sock, scm.into(), snapshot, 4096, 65536)
                .expect("pause restored source");
        paused
            .register(hub.server.poll.registry())
            .expect("register restored source");
        hub.server
            .workers
            .insert(token, paused.resume().expect("resume restored source"));
        hub.restored_worker_tokens.insert(token);
        (token, peer)
    }

    fn observe_restored_source_eof(hub: &mut CommandHub, token: Token) {
        let source = hub.server.workers.get_mut(&token).expect("source session");
        wait_for_eof(&mut source.channel.sock, "restored source").expect("real source EOF");
        source.update_readiness(Ready::READABLE);
        assert!(matches!(source.ready(), WorkerResult::CloseSession));
    }

    #[test]
    fn shutdown_lifecycle_running_restored_source_eof_does_not_signal_saved_pid() {
        let mut hub = create_test_hub();
        let (source, peer) = restored_shutdown_source(&mut hub);
        drop(peer);
        observe_restored_source_eof(&mut hub, source);
        assert_eq!(worker_state(&hub.server, 7), Some(RunState::Running));

        let mut signalled = Vec::new();
        let result = hub.server.close_worker_with(&source, |pid| {
            signalled.push(pid);
            Ok(())
        });
        assert!(
            signalled.is_empty(),
            "EOF signalled historical PIDs: {signalled:?}"
        );
        assert!(
            !result.is_proven(),
            "EOF is not process-exit proof: {result:?}"
        );
        assert!(!hub.server.fence_worker(7));
        assert_eq!(worker_state(&hub.server, 7), Some(RunState::Stopped));
    }

    #[test]
    fn shutdown_lifecycle_delayed_activation_does_not_revive_stopped_source() {
        let mut hub = create_test_hub();
        let (source, source_peer) = restored_shutdown_source(&mut hub);
        let (client, mut client_peer) = register_observable_client(&mut hub);
        let (mut replacement_peer, _scm) = register_test_worker(&mut hub.server, 8, 4096, 65536);
        start_unacknowledged_replacement_activation(
            &mut hub,
            client,
            (7, 8),
            &mut replacement_peer,
        );
        let activation = hub
            .in_flight
            .keys()
            .next()
            .expect("activation route")
            .to_owned();

        drop(source_peer);
        observe_restored_source_eof(&mut hub, source);
        // An external reaper can release a PID before the ACK is processed.
        hub.server.close_worker_with(&source, |_| Err(Errno::ESRCH));
        hub.on_worker_channel_closed(&source, 7);
        hub.collect_unreferenced_restored_stopped_workers();
        assert_eq!(worker_state(&hub.server, 7), Some(RunState::Stopped));

        hub.handle_worker_response(8, status_answer(&activation, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(worker_state(&hub.server, 7), Some(RunState::Stopped));
        assert_eq!(worker_state(&hub.server, 8), Some(RunState::Running));
        assert!(hub.in_flight.is_empty(), "there must be no SoftStop route");
        let result = hub
            .server
            .close_worker_with(&source, |_| panic!("historical PID signalled"));
        assert!(!result.is_proven());

        hub.finish_ready_tasks(Instant::now());
        flush_client_responses(&mut hub, client, &mut client_peer);
        let terminal: Vec<_> = crate::command::sessions::extract_messages(&mut client_peer)
            .into_iter()
            .filter(|response| response.status() != ResponseStatus::Processing)
            .collect();
        let [response] = terminal.as_slice() else {
            panic!("expected one terminal reply: {terminal:?}");
        };
        assert_eq!(response.status(), ResponseStatus::Failure);
        assert!(
            response.message.contains("old worker 7") && response.message.contains("unconfirmed"),
            "{response:?}"
        );
        assert!(
            response.message.contains("new worker 8 is serving"),
            "{response:?}"
        );
        hub.collect_unreferenced_restored_stopped_workers();
        assert_eq!(worker_state(&hub.server, 7), Some(RunState::Stopped));
        assert!(hub.server.workers[&source].stop_is_unconfirmed());
    }

    #[test]
    fn shutdown_lifecycle_fleet_stop_answers_pending_worker_upgrade() {
        for (promote, restore) in [(false, false), (true, false), (true, true)] {
            let mut hub = create_test_hub();
            // Keep the normal worker deadline while exercising fleet takeover.
            hub.server.config.worker_timeout = DEFAULT_WORKER_TIMEOUT;
            let (mut source, _source_scm) =
                register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
            let (mut replacement, _replacement_scm) =
                register_test_worker(&mut hub.server, 8, 4096, 65536);
            let (client, mut upgrade_peer) = register_observable_client(&mut hub);
            start_unacknowledged_replacement_activation(&mut hub, client, (7, 8), &mut replacement);
            let activation = hub
                .in_flight
                .keys()
                .next()
                .expect("activation route")
                .to_owned();
            let timing = TaskSnapshotTiming::now();
            hub.handle_worker_response(8, status_answer(&activation, ResponseStatus::Ok));
            hub.finish_ready_tasks(timing.now);
            assert_eq!(worker_state(&hub.server, 7), Some(RunState::Stopping));
            assert_eq!(worker_state(&hub.server, 8), Some(RunState::Running));
            assert!(hub.server.listener_handoff_replacements.is_empty());

            let upgrade_stop = next_listener_handoff_order(&mut hub, &mut source);
            assert!(matches!(
                upgrade_stop.content.request_type,
                Some(RequestType::SoftStop(_))
            ));
            let task_id = hub.in_flight[&upgrade_stop.id];
            assert!(hub.server.queued_tasks.contains_key(&task_id));
            if promote {
                // Advance task ownership without advancing the test clock.
                hub.finish_ready_tasks(timing.now);
                assert!(hub.tasks.contains_key(&task_id));
            }
            if restore {
                let snapshot = hub.tasks[&task_id]
                    .snapshot(timing)
                    .expect("snapshot drain task");
                let wire = serde_json::to_vec(&snapshot).expect("encode drain task");
                let snapshot: TaskContainerSnapshot =
                    serde_json::from_slice(&wire).expect("decode drain task");
                let restored = snapshot
                    .restore(TaskRestoreTiming {
                        now: timing.now,
                        handoff_elapsed: Duration::ZERO,
                    })
                    .expect("restore drain task");
                hub.tasks.insert(task_id, restored);
            }
            flush_client_responses(&mut hub, client, &mut upgrade_peer);
            let progress = crate::command::sessions::extract_messages(&mut upgrade_peer);
            assert!(!progress.is_empty());
            assert!(
                progress
                    .iter()
                    .all(|reply| reply.status() == ResponseStatus::Processing)
            );

            let mut fleet_peer = submit_stop(&mut hub, RequestType::SoftStop(SoftStop {}));
            let source_stop = next_listener_handoff_order(&mut hub, &mut source);
            let replacement_stop = next_listener_handoff_order(&mut hub, &mut replacement);
            assert_ne!(source_stop.id, upgrade_stop.id);
            for (id, stop) in [(7, source_stop), (8, replacement_stop)] {
                assert!(matches!(
                    stop.content.request_type,
                    Some(RequestType::SoftStop(_))
                ));
                hub.handle_worker_response(id, status_answer(&stop.id, ResponseStatus::Ok));
            }
            // The source only answers the fleet stop and its channel remains open.
            assert!(!hub.run());
            assert_stop_reply_before_eof(&mut fleet_peer, &[ResponseStatus::Ok]);
            assert_stop_reply_before_eof(&mut upgrade_peer, &[ResponseStatus::Failure]);
            assert!(!hub.tasks.contains_key(&task_id));
            assert!(!hub.server.queued_tasks.contains_key(&task_id));
            assert!(hub.in_flight.is_empty());
            hub.handle_worker_response(7, status_answer(&upgrade_stop.id, ResponseStatus::Ok));
            hub.finish_ready_tasks(Instant::now());
            assert!(hub.tasks.is_empty() && hub.server.queued_tasks.is_empty());
            assert!(hub.in_flight.is_empty());
        }
    }

    #[test]
    fn reversible_recovery_refuses_configuration_when_activation_exit_is_unconfirmed() {
        use sozu_command_lib::proto::command::ListListeners;

        let mut hub = create_test_hub();
        let (upgrade_client, _upgrade_peer) = register_observable_client(&mut hub);
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut source_peer, _source_scm) =
            register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let (mut replacement_peer, _replacement_scm) =
            register_test_worker(&mut hub.server, 8, 4096, 65536);
        let replacement_token = hub.server.get_active_worker_by_id(8).unwrap().token;
        let frontend = RequestHttpFrontend {
            address: add_active_http_listener(&mut hub, 10_000),
            hostname: "route.example".to_owned(),
            path: PathRule::prefix("/".to_owned()),
            position: RulePosition::Tree.into(),
            ..Default::default()
        };
        hub.server
            .state
            .dispatch(&RequestType::AddHttpFrontend(frontend.to_owned()).into())
            .unwrap();

        start_unacknowledged_replacement_activation(
            &mut hub,
            upgrade_client,
            (7, 8),
            &mut replacement_peer,
        );
        assert!(!hub.server.worker_bootstrap_in_flight());
        assert_eq!(
            hub.server
                .close_worker_with(&replacement_token, |_| Err(Errno::EPERM)),
            WorkerTermination::Unconfirmed(Errno::EPERM)
        );
        hub.fail_in_flight_requests_of_worker(8);

        // Client and worker events can be in the same poll batch, before the
        // activation task schedules the replacement fence on the next sweep.
        for sweep in [false, true] {
            if sweep {
                hub.finish_ready_tasks(Instant::now());
            }
            for request in [
                RequestType::RemoveHttpFrontend(frontend.to_owned()),
                RequestType::SetMaxConnectionsPerIp(37),
                RequestType::UpgradeWorker(8),
            ] {
                let (server, client) = hub.get_client_mut(&client_token).unwrap();
                server.handle_client_request(client, request.to_owned().into());
                let source_orders = drain_worker_requests(&mut hub.server, &mut source_peer);
                assert!(
                    source_orders.is_empty(),
                    "{request:?} reached only the source: {source_orders:?}"
                );
                assert_eq!(hub.server.state.count_frontends(), 1);
                flush_client_responses(&mut hub, client_token, &mut client_peer);
                let response = client_peer.read_message().expect("immediate busy response");
                assert_eq!(response.status, ResponseStatus::Failure as i32);
                assert!(
                    response.message.contains("replacement worker"),
                    "{response:?}"
                );
            }
        }

        let (server, client) = hub.get_client_mut(&client_token).unwrap();
        server.handle_client_request(client, RequestType::ListListeners(ListListeners {}).into());
        flush_client_responses(&mut hub, client_token, &mut client_peer);
        assert_eq!(
            client_peer.read_message().unwrap().status,
            ResponseStatus::Ok as i32
        );
    }

    fn assert_reversible_operation_coverage(request: RequestType) {
        let mut observed = Vec::new();
        for (name, protected, stopped, activation_requested) in [
            ("headerless with an unconfirmed kill", false, true, true),
            ("protected with an unconfirmed kill", true, true, true),
            (
                "protected and awaiting the activation reply",
                true,
                false,
                true,
            ),
            (
                "headerless and awaiting the activation reply",
                false,
                false,
                true,
            ),
            ("protected while still paused", true, false, false),
        ] {
            let mut hub = create_test_hub();
            hub.server.config.worker_timeout = 10;
            let (upgrade_client, _upgrade_peer) = register_observable_client(&mut hub);
            let (client_token, mut client_peer) = register_observable_client(&mut hub);
            let (mut source_peer, _source_scm) =
                register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
            let (mut replacement_peer, _replacement_scm) =
                register_test_worker(&mut hub.server, 8, 4096, 65536);
            let replacement_token = hub
                .server
                .get_active_worker_by_id(8)
                .expect("replacement")
                .token;
            if activation_requested {
                start_unacknowledged_replacement_activation(
                    &mut hub,
                    upgrade_client,
                    (7, 8),
                    &mut replacement_peer,
                );
            } else {
                hub.server
                    .retain_listener_handoff_replacement(7, 8, "paused".to_owned());
            }
            if protected {
                // Model the membership after the protected initialization
                // handshake, which uses a targeted Status and no startup membership.
                hub.server.startup_workers.remove(&8);
                hub.server.bootstrapping_workers.insert(8);
            }
            if stopped {
                assert_eq!(
                    hub.server
                        .close_worker_with(&replacement_token, |_| Err(Errno::EPERM)),
                    WorkerTermination::Unconfirmed(Errno::EPERM)
                );
                hub.fail_in_flight_requests_of_worker(8);
            }

            let state_before = hub.server.state.hash_state();
            let (server, client) = hub.get_client_mut(&client_token).expect("client");
            server.handle_client_request(client, request.to_owned().into());
            let mut targets = Vec::new();
            for (id, peer) in [(7, &mut source_peer), (8, &mut replacement_peer)] {
                for order in drain_worker_requests(&mut hub.server, peer) {
                    assert_eq!(
                        std::mem::discriminant(&order.content.request_type.expect("order")),
                        std::mem::discriminant(&request)
                    );
                    targets.push(id);
                    hub.handle_worker_response(id, status_answer(&order.id, ResponseStatus::Ok));
                }
            }
            hub.finish_ready_tasks(Instant::now());
            flush_client_responses(&mut hub, client_token, &mut client_peer);
            let responses = crate::command::sessions::extract_messages(&mut client_peer);
            assert_eq!(hub.server.state.hash_state(), state_before);
            observed.push((
                name,
                targets,
                responses
                    .iter()
                    .map(|reply| reply.status())
                    .collect::<Vec<_>>(),
            ));
        }
        let refused = vec![ResponseStatus::Failure];
        let completed = vec![ResponseStatus::Processing, ResponseStatus::Ok];
        assert_eq!(
            observed,
            [
                (
                    "headerless with an unconfirmed kill",
                    vec![],
                    refused.to_owned()
                ),
                (
                    "protected with an unconfirmed kill",
                    vec![],
                    refused.to_owned()
                ),
                (
                    "protected and awaiting the activation reply",
                    vec![],
                    refused
                ),
                (
                    "headerless and awaiting the activation reply",
                    vec![7, 8],
                    completed.to_owned()
                ),
                ("protected while still paused", vec![7], completed),
            ],
            "{request:?} must refuse before dispatch if a potentially serving replacement would be omitted"
        );
    }

    #[test]
    fn reversible_ops_close_sessions_requires_complete_fanout() {
        use sozu_command_lib::proto::command::CloseSessions;
        assert_reversible_operation_coverage(RequestType::CloseSessions(CloseSessions {
            cluster_id: "service".to_owned(),
            ..Default::default()
        }));
    }

    #[test]
    fn reversible_ops_metric_detail_requires_complete_fanout() {
        use sozu_command_lib::proto::command::{MetricDetail, SetMetricDetail};
        assert_reversible_operation_coverage(RequestType::SetMetricDetail(SetMetricDetail {
            client_id: "dashboard".to_owned(),
            detail: Some(MetricDetail::DetailBackend.into()),
            ttl_seconds: Some(60),
            ..Default::default()
        }));
    }

    fn cold_ready_notifications() -> usize {
        crate::command::requests::READY_NOTIFICATIONS.with(|count| count.get())
    }

    /// One event-loop sweep, as `CommandHub::turn` runs it.
    fn cold_ready_sweep(hub: &mut CommandHub) {
        hub.finish_ready_tasks(Instant::now());
        hub.announce_cold_ready();
    }

    /// The cold `READY=1` is the end of startup, not the end of queueing it:
    /// every worker must have answered its initial `Status` and every startup
    /// task must be terminal, and it is announced once.
    #[test]
    fn cold_ready_waits_for_every_worker_and_startup_task_then_fires_once() {
        let mut hub = create_test_hub();
        // `Config::default()` is zero and would expire the readiness tasks in
        // the first synthetic sweep, fencing a stand-in worker with PID 0.
        hub.server.config.worker_timeout = 60;
        hub.server.config.worker_count = 2;
        let (_side_1, _scm_1) = register_test_worker(&mut hub.server, 1, 4096, 65536);
        let (_side_2, _scm_2) = register_test_worker(&mut hub.server, 2, 4096, 65536);
        for worker_id in [1, 2] {
            hub.server.begin_worker_initialization(
                worker_id,
                Box::new(WorkerReadinessTask::new(worker_id)),
            );
        }
        let status_id = |hub: &CommandHub, worker_id: WorkerId| {
            let prefix = format!("{worker_id}-");
            hub.server
                .in_flight
                .keys()
                .find(|id| id.starts_with(&prefix) && id.ends_with("-0"))
                .cloned()
                .expect("the initial Status of the worker is in flight")
        };
        let (id_1, id_2) = (status_id(&hub, 1), status_id(&hub, 2));
        assert_eq!(cold_ready_notifications(), 0);

        hub.arm_cold_ready();
        cold_ready_sweep(&mut hub);
        assert_eq!(
            cold_ready_notifications(),
            0,
            "pending readiness tasks and NotAnswering workers"
        );

        hub.handle_worker_response(1, status_answer(&id_1, ResponseStatus::Ok));
        cold_ready_sweep(&mut hub);
        assert_eq!(worker_state(&hub.server, 1), Some(RunState::Running));
        assert_eq!(worker_state(&hub.server, 2), Some(RunState::NotAnswering));
        assert_eq!(cold_ready_notifications(), 0, "worker 2 never answered");

        hub.handle_worker_response(2, status_answer(&id_2, ResponseStatus::Ok));
        assert_eq!(
            cold_ready_notifications(),
            0,
            "the task is not terminal until the sweep"
        );
        cold_ready_sweep(&mut hub);
        assert_eq!(worker_state(&hub.server, 2), Some(RunState::Running));
        assert_eq!(cold_ready_notifications(), 1);

        cold_ready_sweep(&mut hub);
        cold_ready_sweep(&mut hub);
        assert_eq!(cold_ready_notifications(), 1, "the gate is one-shot");
    }

    #[test]
    fn cold_ready_stays_zero_for_a_missing_worker_or_an_unresolved_protected_bootstrap() {
        let mut hub = create_test_hub();
        hub.server.config.worker_count = 2;
        let (_side_1, _scm_1) = register_test_worker(&mut hub.server, 1, 4096, 65536);
        for worker in hub.server.workers.values_mut() {
            worker.run_state = RunState::Running;
        }
        assert_eq!(cold_ready_notifications(), 0);

        hub.arm_cold_ready();
        cold_ready_sweep(&mut hub);
        assert_eq!(
            cold_ready_notifications(),
            0,
            "one of the two configured workers is missing"
        );

        let (_side_2, _scm_2) = register_test_worker(&mut hub.server, 2, 4096, 65536);
        for worker in hub.server.workers.values_mut() {
            worker.run_state = RunState::Running;
        }
        hub.server.bootstrapping_workers.insert(2);
        cold_ready_sweep(&mut hub);
        assert_eq!(
            cold_ready_notifications(),
            0,
            "a protected bootstrap or fence is unresolved"
        );

        hub.server.bootstrapping_workers.clear();
        cold_ready_sweep(&mut hub);
        assert_eq!(cold_ready_notifications(), 1);
    }

    /// Cold start: the initial `Status` is queued on the ordered channel of a
    /// `startup_workers` child before the static configuration. A restarted
    /// child is not admitted, a `Running` one always is.
    #[test]
    fn cold_start_worker_gets_config_behind_its_status_but_a_restarted_one_does_not() {
        let mut server = create_test_server();
        let (mut cold_side, _cold_scm) = register_test_worker(&mut server, 1, 4096, 65536);
        let (mut restarted_side, _restarted_scm) =
            register_test_worker(&mut server, 2, 4096, 65536);
        let (mut running_side, _running_scm) = register_test_worker(&mut server, 3, 4096, 65536);
        for worker in server.workers.values_mut() {
            if worker.id == 3 {
                // Modelled as already confirmed ready.
                worker.run_state = RunState::Running;
            }
        }
        server.startup_workers.insert(1);
        for worker_id in [1, 2] {
            let task_id = server.new_task(
                Box::new(WorkerReadinessTask::new(worker_id)),
                Timeout::Default,
            );
            server.scatter_on_matching(RequestType::Status(Status {}).into(), task_id, 0, &|w| {
                w.id == worker_id && w.run_state == RunState::NotAnswering
            });
        }

        let config_task = server.new_task(Box::new(WorkerReadinessTask::new(99)), Timeout::None);
        server.scatter_on(
            RequestType::AddCluster(Cluster {
                cluster_id: "cold-cluster".to_owned(),
                ..Default::default()
            })
            .into(),
            config_task,
            1,
            None,
        );

        let kinds = |requests: Vec<WorkerRequest>| {
            requests
                .into_iter()
                .map(|request| match request.content.request_type {
                    Some(RequestType::Status(_)) => "Status",
                    Some(RequestType::AddCluster(_)) => "AddCluster",
                    _ => "other",
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            kinds(drain_worker_requests(&mut server, &mut cold_side)),
            ["Status", "AddCluster"],
            "FIFO: the initial Status precedes the cold-start configuration"
        );
        assert_eq!(
            kinds(drain_worker_requests(&mut server, &mut restarted_side)),
            ["Status"],
            "a restarted NotAnswering worker gets no ordinary fan-out"
        );
        assert_eq!(
            kinds(drain_worker_requests(&mut server, &mut running_side)),
            ["AddCluster"]
        );
    }

    /// The main process has no descriptor left when a client comes. Mio says once that the
    /// client waits, which only the arrival of another one repeats.
    ///
    /// TO SEE THIS RED: in [`CommandHub::accept_all`], note nothing in `unaccepted`.
    #[test]
    fn a_client_that_could_not_be_accepted_is_accepted_later() {
        let dir = tempfile::tempdir().expect("Could not create temp dir");
        let (commands, events) = (dir.path().join("sozu.sock"), dir.path().join("events.sock"));
        let bind = |path| UnixListener::bind(path).expect("Could not bind socket");
        let mut hub = CommandHub::new(
            bind(&commands),
            Some(bind(&events)),
            Config {
                events_socket_max_readers: 1,
                ..Default::default()
            },
            "sozu".to_owned(),
        )
        .expect("Could not create the hub");
        let _clients = [&commands, &events]
            .map(|path| std::os::unix::net::UnixStream::connect(path).expect("Could not connect"));

        // `accept(2)` fails on a socket that does not listen, as it does without descriptors.
        let deaf = || {
            let (socket, _) = UnixStream::pair().expect("a pair of sockets");
            // SAFETY: the descriptor comes from the socket that gives it up here.
            unsafe { UnixListener::from_raw_fd(socket.into_raw_fd()) }
        };
        let commands = std::mem::replace(&mut hub.server.unix_listener, deaf());
        let events = hub.events_listener.replace(deaf());
        assert_eq!(hub.turn(), ControlFlow::Continue(()));
        assert_eq!((hub.clients.len(), hub.event_readers.len()), (0, 0));
        assert_eq!(
            hub.unaccepted.len(),
            2,
            "the next turn tries both sockets again"
        );

        hub.server.unix_listener = commands;
        hub.events_listener = events;
        assert_eq!(hub.turn(), ControlFlow::Continue(()));
        assert_eq!((hub.clients.len(), hub.event_readers.len()), (1, 1));
        assert!(hub.unaccepted.is_empty(), "nobody waits any more");
    }

    /// A main process starts its workers, then sends them the static
    /// configuration, then the saved state. systemd hears that it is ready once
    /// they have applied everything.
    ///
    /// TO SEE THIS RED: in [`CommandHub::boot`], load the saved state before the
    /// static configuration, or do not call [`CommandHub::arm_cold_ready`].
    #[test]
    fn a_main_process_boots_its_workers_then_its_configuration_then_its_saved_state() {
        use sozu_command_lib::proto::command::HttpListenerConfig;

        use crate::command::system::tests::scripted_hub;

        let dir = tempfile::tempdir().expect("Could not create temp dir");
        let saved_state = dir.path().join("saved.state");
        let mut saved = ConfigState::new();
        saved
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: "saved-cluster".to_owned(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("the saved state holds the cluster");
        saved
            .write_requests_to_file(&mut File::create(&saved_state).expect("a state file"))
            .expect("the state is saved");

        let (system, mut hub) = scripted_hub(Config {
            worker_count: 2,
            worker_timeout: 10,
            http_listeners: vec![HttpListenerConfig::default()],
            saved_state: Some(saved_state.display().to_string()),
            ..Config::default()
        });
        hub.boot().expect("the system launches the workers");
        assert_eq!(system.launched.borrow().len(), 2);
        assert_eq!(hub.turn(), ControlFlow::Continue(()));

        for (worker_side, _scm) in system.launched.borrow_mut().iter_mut() {
            worker_side.handle_events(Ready::READABLE);
            let requests = crate::command::sessions::extract_messages(worker_side);
            let kinds: Vec<_> = requests
                .iter()
                .map(|request| match request.content.request_type {
                    Some(RequestType::Status(_)) => "Status",
                    Some(RequestType::AddHttpListener(_)) => "AddHttpListener",
                    Some(RequestType::AddCluster(_)) => "AddCluster",
                    _ => "other",
                })
                .collect();
            assert_eq!(kinds, ["Status", "AddHttpListener", "AddCluster"]);
            for request in requests {
                worker_side
                    .write_message(&status_answer(&request.id, ResponseStatus::Ok))
                    .expect("the answer is queued");
            }
            worker_side.handle_events(Ready::WRITABLE);
            worker_side.writable().expect("the answer leaves");
        }
        assert_eq!(hub.turn(), ControlFlow::Continue(()));
        assert_eq!(cold_ready_notifications(), 0, "the answers were just read");
        cold_ready_sweep(&mut hub);
        assert_eq!(cold_ready_notifications(), 1);
    }

    #[test]
    fn a_not_answering_worker_counts_toward_workers_to_spawn() {
        let mut hub = create_test_hub();
        let server = &mut hub.server;
        server.config.worker_automatic_restart = true;
        server.config.worker_count = 1;
        assert_eq!(server.workers_to_spawn(), 1);

        let worker = register_waitable_worker(&mut hub, 1);
        let server = &mut hub.server;
        server.workers.get_mut(&worker.token).unwrap().run_state = RunState::NotAnswering;
        assert_eq!(worker_state(server, 1), Some(RunState::NotAnswering));
        assert_eq!(
            server.workers_to_spawn(),
            0,
            "a worker awaiting its readiness answer is not replaced a second time"
        );

        assert_eq!(
            server.close_worker(&worker.token),
            WorkerTermination::KillRequested
        );
        assert_eq!(
            server.workers_to_spawn(),
            0,
            "a signalled worker keeps its slot"
        );
        observe_owned_exit(&mut hub, worker.token);
        assert_eq!(
            hub.server.workers_to_spawn(),
            1,
            "a reaped worker is refilled"
        );
    }

    /// A launch that fails (resource exhaustion in `fork`, the descriptor
    /// table, the state file) used to be retried by the very next event-loop
    /// iteration, with a zero `poll` timeout, for as long as the failure
    /// lasted. It now ends the round and holds the next one back for
    /// `SPAWN_RETRY_INTERVAL`.
    #[test]
    fn a_failed_automatic_launch_holds_the_next_round_back() {
        let mut server = create_test_server();
        server.config.worker_automatic_restart = true;
        server.config.worker_count = 3;
        assert_eq!(
            server.paced_workers_to_spawn(Instant::now()),
            (3, None),
            "no failed launch, no delay"
        );

        let mut attempts = 0;
        server.automatic_worker_spawn_with(3, |_| {
            attempts += 1;
            Err(ServerError::WorkerNotFound)
        });
        assert_eq!(
            attempts, 1,
            "the first failure ends the round: the others share its cause"
        );

        let (count, wait) = server.paced_workers_to_spawn(Instant::now());
        assert_eq!(count, 0, "the delay holds every spawn back");
        let wait = wait.expect("the event loop must learn when to wake up");
        assert!(
            wait > Duration::ZERO && wait <= SPAWN_RETRY_INTERVAL,
            "the time left lies inside the delay: {wait:?}"
        );

        assert_eq!(
            server.paced_workers_to_spawn(Instant::now() + SPAWN_RETRY_INTERVAL),
            (3, None),
            "the delay over, the missing workers are launched again"
        );
    }

    /// The delay bounds how long `poll` blocks only when a spawn is waiting
    /// for it, and a launch that succeeds ends it.
    #[test]
    fn the_spawn_delay_only_matters_while_a_worker_is_missing_and_ends_with_a_launch() {
        let mut server = create_test_server();
        server.config.worker_automatic_restart = true;
        server.config.worker_count = 1;
        server.automatic_worker_spawn_with(1, |_| Err(ServerError::WorkerNotFound));
        assert!(server.paced_workers_to_spawn(Instant::now()).1.is_some());

        server.config.worker_automatic_restart = false;
        assert_eq!(
            server.paced_workers_to_spawn(Instant::now()),
            (0, None),
            "with nothing to spawn the delay must not wake the loop"
        );

        server.config.worker_automatic_restart = true;
        server.automatic_worker_spawn_with(1, |_| Ok(()));
        assert_eq!(
            server.paced_workers_to_spawn(Instant::now()),
            (1, None),
            "a launch that succeeded ended the delay"
        );
    }

    /// The command channel's stream is registered beforehand, so registering
    /// it again fails with `AlreadyExists`.
    fn fail_worker_registration(
        server: &mut Server,
        pid: pid_t,
    ) -> (Result<(), ServerError>, std::os::unix::net::UnixStream) {
        let (mut main_sock, _worker_sock) =
            UnixStream::pair().expect("could not create a socket pair");
        server
            .poll
            .registry()
            .register(&mut main_sock, Token(usize::MAX - 1), Interest::READABLE)
            .expect("could not register the stream beforehand");
        let channel: Channel<WorkerRequest, WorkerResponse> = Channel::new(main_sock, 4096, 65536);
        let (scm_main, scm_peer) =
            std::os::unix::net::UnixStream::pair().expect("could not create an scm pair");
        scm_peer
            .set_nonblocking(true)
            .expect("could not make the SCM peer non-blocking");
        let scm_socket =
            ScmSocket::new(scm_main.into_raw_fd()).expect("could not create scm socket");

        let registered = server
            .register_worker(1, pid, channel, scm_socket)
            .map(|_| ());
        (registered, scm_peer)
    }

    /// The SCM socket has no `Drop`, so registration must close it when no
    /// session was made to own it.
    #[test]
    fn a_failed_worker_registration_closes_the_scm_socket() {
        let mut server = create_test_server();
        let (registered, mut scm_peer) = fail_worker_registration(&mut server, 0);
        assert!(
            matches!(registered, Err(ServerError::RegisterChannel(_))),
            "registering a stream twice must fail"
        );
        assert!(server.workers.is_empty(), "no session was made");

        let scm_eof = wait_for_eof(&mut scm_peer, "the SCM socket of the failed registration");
        assert!(scm_eof.is_ok(), "{scm_eof:?}");
    }

    #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
    #[test]
    fn a_failed_worker_registration_reaps_the_child() {
        use std::process::{Command, Stdio};

        use nix::{
            sys::{
                signal::signal,
                wait::{Id, waitid},
            },
            unistd::{ForkResult, fork},
        };

        const ISOLATED: &str = "SOZU_TEST_REGISTRATION_REAP";
        if std::env::var_os(ISOLATED).is_none() {
            let mut child = Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "command::server::tests::a_failed_worker_registration_reaps_the_child",
                ])
                .env(ISOLATED, "1")
                .stdout(Stdio::piped())
                .spawn()
                .expect("start isolated registration test");
            let mut stdout = String::new();
            child
                .stdout
                .take()
                .expect("piped test output")
                .read_to_string(&mut stdout)
                .expect("read isolated test output");
            let passed = match child.wait() {
                Ok(status) => status.success(),
                // If this harness inherited SIG_IGN, the kernel can reap the
                // subprocess. In that case its test summary is the verdict.
                Err(error) if error.raw_os_error() == Some(libc::ECHILD) => true,
                Err(error) => panic!("wait for isolated registration test: {error}"),
            };
            assert!(
                passed && stdout.contains("test result: ok. 1 passed;"),
                "{stdout}"
            );
            return;
        }

        // SAFETY: this subprocess runs only this test and owns the disposition.
        unsafe { signal(Signal::SIGCHLD, SigHandler::SigIgn) }.expect("ignore SIGCHLD");
        crate::util::ensure_waitable_children().expect("make the stand-in worker waitable");

        let mut server = create_test_server();
        // SAFETY: the child calls only the async-signal-safe `_exit`.
        let pid = match unsafe { fork() }.expect("could not fork the stand-in worker") {
            ForkResult::Parent { child } => child,
            // SAFETY: `_exit` takes no pointer and never returns.
            ForkResult::Child => unsafe { libc::_exit(0) },
        };
        // Wait for exit while leaving the child waitable. This also checks
        // that SIGCHLD did not cause the kernel to reap it automatically.
        assert_eq!(
            waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT),
            Ok(WaitStatus::Exited(pid, 0))
        );

        let (registered, _scm_peer) = fail_worker_registration(&mut server, pid.as_raw());
        // On regression this probe collects the zombie before failing.
        let status = waitpid(pid, Some(WaitPidFlag::WNOHANG));
        assert!(
            matches!(registered, Err(ServerError::RegisterChannel(ref error))
                if error.kind() == ErrorKind::AlreadyExists),
            "the duplicate channel must fail mio registration: {registered:?}"
        );
        assert!(server.workers.is_empty(), "no session was made");
        assert_eq!(
            status,
            Err(Errno::ECHILD),
            "failed registration left a waitable child"
        );
    }

    /// Regression (sozu#1430): the command-socket client channel is sized at
    /// `CLIENT_CHANNEL_INITIAL_BUFFER_SIZE`, never at the global
    /// `command_buffer_size`, and the two are deliberately independent.
    ///
    /// `command_buffer_size` sizes the one-or-few channel kinds — the
    /// supervisor↔worker channels and the CLI's own end of this very
    /// connection. This kind is many-per-process: `CommandHub::turn`'s accept
    /// loop registers one client per `accept()` and caps nothing. The value is
    /// an address-space floor per client, and a resident one for every page a
    /// client touches, because `try_shrink_front_buf` / `try_shrink_back_buf`
    /// never shrink below it. `CLIENT_CHANNEL_INITIAL_BUFFER_SIZE` carries the
    /// measurements and the argument; this test only pins the wiring.
    ///
    /// A future change may still decide to follow the global; it then has to
    /// delete this test and argue the memory it costs, rather than move the
    /// per-client floor by two orders of magnitude in passing.
    #[test]
    fn client_channel_initial_capacity_is_independent_of_command_buffer_size() {
        let dir = tempfile::tempdir().expect("Could not create temp dir");
        let socket_path = dir.path().join("test.sock");
        let unix_listener = UnixListener::bind(&socket_path).expect("Could not bind socket");

        // Both keys are set EXPLICITLY, from the constants themselves. The
        // built-in defaults are applied by `ConfigBuilder::into_config`
        // (`crates/command/src/config.rs`), which this test never runs, and `Config`
        // derives `Default` — so `..Default::default()` alone would leave both
        // at `0` and the fixture would prove nothing. Naming the constants
        // instead of copying their values keeps the fixture the case the
        // decision is about (a deployment that omits both keys) even if either
        // default is changed.
        let config = Config {
            command_buffer_size: DEFAULT_COMMAND_BUFFER_SIZE,
            max_command_buffer_size: DEFAULT_MAX_COMMAND_BUFFER_SIZE,
            ..Default::default()
        };
        assert_ne!(
            config.command_buffer_size, CLIENT_CHANNEL_INITIAL_BUFFER_SIZE,
            "the fixture must separate the two values or this test proves nothing"
        );

        let mut hub = CommandHub::new(unix_listener, None, config, "sozu".to_owned())
            .expect("Could not create command hub");

        let (_client_side, accepted) =
            std::os::unix::net::UnixStream::pair().expect("could not create a socket pair");
        accepted
            .set_nonblocking(true)
            .expect("could not set the accepted stream nonblocking");
        hub.register_client(UnixStream::from_std(accepted));

        assert_eq!(
            hub.clients.len(),
            1,
            "register_client must have inserted exactly one client session"
        );
        let session = hub
            .clients
            .values()
            .next()
            .expect("the registered client session");

        assert_eq!(
            session.channel.front_buf.capacity() as u64,
            CLIENT_CHANNEL_INITIAL_BUFFER_SIZE,
            "client channel front buffer must start at the per-client floor"
        );
        assert_eq!(
            session.channel.back_buf.capacity() as u64,
            CLIENT_CHANNEL_INITIAL_BUFFER_SIZE,
            "client channel back buffer must start at the per-client floor"
        );
    }

    /// Regression (sozu#1301, sozu#1314): `handle_finishing_task` must forward
    /// its `timed_out` argument to `GatheringTask::on_finish`, not a hard-coded
    /// literal. A previous `false` literal made `timed_out` always false in
    /// every `on_finish` — neutralising `WorkerTask`'s rollback decision, which
    /// reads that flag, and leaving the audit `FanoutStatus::Timeout`/`result`
    /// branches unreachable (a timed-out command reported success).
    ///
    /// This is the propagation half of the sozu#1314 guarantee: a panicking
    /// worker emits no response and no `expected_responses` decrement, so the
    /// timeout path is the only way its rejection ever reaches
    /// `should_rollback_fanout` (crates/bin/src/command/rollback.rs), whose decision
    /// table is pinned by `rollback::predicate_tests`.
    #[test]
    fn handle_finishing_task_forwards_timed_out_flag() {
        use std::cell::Cell;
        use std::rc::Rc;

        #[derive(Debug)]
        struct RecordingTask {
            gatherer: DefaultGatherer,
            seen: Rc<Cell<Option<bool>>>,
        }
        impl GatheringTask for RecordingTask {
            fn client_token(&self) -> Option<Token> {
                None
            }
            fn get_gatherer(&mut self) -> &mut dyn Gatherer {
                &mut self.gatherer
            }
            fn snapshot(
                &self,
                _timing: TaskSnapshotTiming,
            ) -> Result<TaskSnapshot, TaskSnapshotError> {
                Err(TaskSnapshotError::UnsupportedTestTask("RecordingTask"))
            }
            fn on_finish(
                self: Box<Self>,
                _server: &mut Server,
                _client: &mut OptionalClient,
                timed_out: bool,
            ) {
                self.seen.set(Some(timed_out));
            }
        }

        for expected in [false, true] {
            let mut hub = create_test_hub();
            let seen = Rc::new(Cell::new(None));
            let task = TaskContainer {
                job: Box::new(RecordingTask {
                    gatherer: DefaultGatherer::default(),
                    seen: seen.clone(),
                }),
                timeout: None,
            };
            // task_id 0 is fine: `handle_finishing_task` takes the task by value
            // and only uses the id to purge in-flight entries (none exist here).
            hub.handle_finishing_task(0, task, expected);
            assert_eq!(
                seen.get(),
                Some(expected),
                "handle_finishing_task must forward timed_out={expected} to on_finish"
            );
        }
    }

    #[test]
    fn update_counts_reflects_state() {
        let mut server = create_test_server();

        // initially empty
        server.update_counts();
        assert_eq!(read_gauge(names::configuration::CLUSTERS), Some(0));
        assert_eq!(read_gauge(names::configuration::BACKENDS), Some(0));
        assert_eq!(read_gauge(names::configuration::FRONTENDS), Some(0));

        // add a cluster
        server
            .state
            .dispatch(
                &RequestType::AddCluster(Cluster {
                    cluster_id: String::from("cluster_1"),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not add cluster");

        // add backends
        for i in 0..3 {
            server
                .state
                .dispatch(
                    &RequestType::AddBackend(AddBackend {
                        cluster_id: String::from("cluster_1"),
                        backend_id: format!("cluster_1-{i}"),
                        address: SocketAddress::new_v4(127, 0, 0, 1, 1026 + i as u16),
                        ..Default::default()
                    })
                    .into(),
                )
                .expect("Could not add backend");
        }

        // add an HTTP frontend
        server
            .state
            .dispatch(
                &RequestType::AddHttpFrontend(RequestHttpFrontend {
                    cluster_id: Some(String::from("cluster_1")),
                    hostname: String::from("example.com"),
                    path: PathRule::prefix(String::from("/")),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
                    position: RulePosition::Tree.into(),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not add frontend");

        // add a TCP frontend
        server
            .state
            .dispatch(
                &RequestType::AddTcpFrontend(RequestTcpFrontend {
                    cluster_id: String::from("cluster_1"),
                    address: SocketAddress::new_v4(0, 0, 0, 0, 5432),
                    ..Default::default()
                })
                .into(),
            )
            .expect("Could not add TCP frontend");

        // gauges are still stale until update_counts() is called
        assert_eq!(read_gauge(names::configuration::CLUSTERS), Some(0));

        // update_counts should refresh gauges
        server.update_counts();
        assert_eq!(read_gauge(names::configuration::CLUSTERS), Some(1));
        assert_eq!(read_gauge(names::configuration::BACKENDS), Some(3));
        assert_eq!(read_gauge(names::configuration::FRONTENDS), Some(2));
    }
    /// Register a worker whose channel is capped at `max_buffer_size`, so the
    /// test controls exactly when a queued request stops fitting.
    fn register_test_worker(
        server: &mut Server,
        worker_id: WorkerId,
        buffer_size: u64,
        max_buffer_size: u64,
    ) -> (
        Channel<WorkerResponse, WorkerRequest>,
        std::os::unix::net::UnixStream,
    ) {
        let (main_sock, worker_sock) = UnixStream::pair().expect("could not create a socket pair");
        let main_side: Channel<WorkerRequest, WorkerResponse> =
            Channel::new(main_sock, buffer_size, max_buffer_size);
        // The worker end reads with a comfortable ceiling: only the master's
        // back buffer is under test here.
        let worker_side: Channel<WorkerResponse, WorkerRequest> =
            Channel::new(worker_sock, 4096, 65536);
        // `ScmSocket` takes the descriptor, which the main process closes; the
        // stream that is returned is another copy.
        let (scm_main, _scm_worker) =
            std::os::unix::net::UnixStream::pair().expect("could not create an scm pair");
        let scm_copy = scm_main.try_clone().expect("could not copy the scm end");
        let scm_socket =
            ScmSocket::new(scm_copy.into_raw_fd()).expect("could not create scm socket");
        server
            .register_worker(worker_id, 0, main_side, scm_socket)
            .expect("could not register the test worker");
        (worker_side, scm_main)
    }

    /// `register_test_worker` for a fixture that models a worker which already
    /// answered its initial `Status`: a session is registered `NotAnswering`,
    /// and an ordinary fan-out skips it.
    fn register_ready_test_worker(
        server: &mut Server,
        worker_id: WorkerId,
        buffer_size: u64,
        max_buffer_size: u64,
    ) -> (
        Channel<WorkerResponse, WorkerRequest>,
        std::os::unix::net::UnixStream,
    ) {
        let registered = register_test_worker(server, worker_id, buffer_size, max_buffer_size);
        for worker in server.workers.values_mut().filter(|w| w.id == worker_id) {
            worker.run_state = RunState::Running;
        }
        registered
    }

    /// Only the connection that took a lease on the detail of the metrics may release it: a
    /// worker compares `peer_pid` and `peer_session_ulid`. The main process writes them, over
    /// what the client says there.
    ///
    /// To SEE THIS RED, have `set_metric_detail_request`
    /// (`crates/bin/src/command/requests.rs`) keep one of the two when the client set it.
    #[test]
    fn a_client_cannot_sign_a_lease_with_the_name_of_another() {
        use sozu_command_lib::proto::command::{MetricDetail, SetMetricDetail};

        let mut hub = create_test_hub();
        let (mut worker, _scm) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);
        let (owner, _owner_peer) = register_observable_client(&mut hub);
        let (other, _other_peer) = register_observable_client(&mut hub);
        let mut sign = |token, pid| {
            let client = hub.clients.get_mut(token).expect("the client");
            client.identity.actor_pid = Some(pid);
            (Some(pid), Some(client.session_ulid.to_string()))
        };
        let (owner, own) = (sign(&owner, 1), sign(&other, 2));
        for clear in [false, true] {
            let order = SetMetricDetail {
                client_id: "top:1:cafe".to_owned(),
                detail: Some(MetricDetail::DetailBackend.into()),
                clear: Some(clear),
                peer_pid: owner.0,
                peer_session_ulid: owner.1.to_owned(),
                ..SetMetricDetail::default()
            };
            let (server, client) = hub.get_client_mut(&other).expect("the client");
            server.handle_client_request(client, RequestType::SetMetricDetail(order).into());
            let [sent] = drain_worker_requests(&mut hub.server, &mut worker)
                .try_into()
                .expect("one order for the worker");
            let Some(RequestType::SetMetricDetail(sent)) = sent.content.request_type else {
                panic!("the worker is sent {sent:?}");
            };
            assert_eq!((sent.peer_pid, sent.peer_session_ulid), own);
        }
    }

    #[test]
    fn replacement_fence_requires_process_exit_after_signal_delivery() {
        let mut server = create_test_server();
        let (_peer, _scm) = register_test_worker(&mut server, 3, 4096, 65536);
        let token = *server
            .workers
            .keys()
            .next()
            .expect("registered replacement");
        let mut child = OwnedChild(
            std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn waitable replacement"),
        );
        let pid = child.0.id() as pid_t;
        server.workers.get_mut(&token).expect("replacement").pid = pid;
        // Model successful signal delivery while the child is still alive.
        assert_eq!(
            server.close_worker_with(&token, |_| Ok(())),
            WorkerTermination::KillRequested,
        );
        let early_fence = server.replacement_has_exited(3, true);
        child.0.kill().expect("terminate test replacement");
        let deadline = Instant::now() + Duration::from_secs(2);
        let reaped = loop {
            if server.replacement_has_exited(3, true) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::yield_now();
        };
        let cleanup = child.0.wait();
        assert!(reaped, "the replacement's exit must be observed");
        assert_eq!(
            cleanup
                .expect_err("the supervisor already reaped the child")
                .raw_os_error(),
            Some(libc::ECHILD)
        );
        assert!(!early_fence, "signal delivery must not prove exit");
        assert_eq!(
            server.workers[&token].pid, 0,
            "PID must never be reaped again"
        );
    }

    #[test]
    fn replacement_fence_retires_a_pid_when_waitable_identity_is_lost() {
        let mut server = create_test_server();
        let (_peer, _scm) = register_test_worker(&mut server, 3, 4096, 65536);
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn test replacement");
        let pid = child.id() as pid_t;
        child.wait().expect("reap outside the supervisor");
        let replacement = server.workers.values_mut().next().expect("replacement");
        replacement.pid = pid;
        replacement.run_state = RunState::Stopped;

        assert!(
            !server.replacement_has_exited(3, true),
            "ECHILD proves no exit"
        );
        assert_eq!(server.workers.values().next().expect("replacement").pid, 0);
        assert!(
            !server.replacement_has_exited(3, true),
            "the retired PID cannot be retried"
        );
    }

    /// `close_worker` reports whether the process is proven unable to act: a
    /// signal result alone cannot prove exit, while the routing fence applies
    /// regardless of the outcome.
    #[test]
    fn close_worker_classifies_the_kill_outcome() {
        for (outcome, expected) in [
            (Ok(()), WorkerTermination::KillRequested),
            (
                Err(Errno::ESRCH),
                WorkerTermination::Unconfirmed(Errno::ESRCH),
            ),
            (
                Err(Errno::EPERM),
                WorkerTermination::Unconfirmed(Errno::EPERM),
            ),
        ] {
            let mut hub = create_test_hub();
            let worker = register_waitable_worker(&mut hub, 3);
            let server = &mut hub.server;
            let mut signalled = Vec::new();

            let termination = server.close_worker_with(&worker.token, |pid| {
                signalled.push(pid);
                outcome
            });

            assert_eq!(termination, expected);
            assert_eq!(
                signalled,
                vec![worker.pid as pid_t],
                "exactly the worker's pid is signalled"
            );
            assert!(!termination.is_proven());
            assert!(server.workers[&worker.token].stop_is_unconfirmed());
        }
        let mut server = create_test_server();
        assert_eq!(
            server.close_worker_with(&Token(9999), |_| unreachable!("no session, no signal")),
            WorkerTermination::NoSuchWorker
        );
        assert!(
            !server.fence_worker(77),
            "an unregistered worker is not fenced"
        );
    }

    /// A pid that is not strictly positive addresses a process group or every
    /// process to `kill(2)`: it never becomes a signal target.
    #[test]
    fn a_worker_pid_that_names_a_process_group_is_never_a_signal_target() {
        for pid in [0, -1, -4242, pid_t::MIN] {
            assert_eq!(signal_target(pid), Err(Errno::EINVAL), "pid {pid}");
        }
        assert_eq!(signal_target(4242), Ok(Pid::from_raw(4242)));
    }

    #[test]
    fn closing_an_already_stopped_worker_never_signals_its_saved_pid_again() {
        let mut server = create_test_server();
        let (_worker_side, _scm_owner) = register_test_worker(&mut server, 7, 4096, 65536);
        let token = server
            .workers
            .iter_mut()
            .find_map(|(token, worker)| {
                (worker.id == 7).then(|| {
                    worker.run_state = RunState::Stopped;
                    worker.pid = 4242;
                    *token
                })
            })
            .expect("test worker should be registered");
        let mut signalled = Vec::new();

        server.close_worker_with(&token, |pid| {
            signalled.push(pid);
            Ok(())
        });

        assert!(
            signalled.is_empty(),
            "a restored Stopped session must not signal a PID that may have been reused"
        );
        assert_eq!(server.workers[&token].run_state, RunState::Stopped);
    }

    /// A child the test owns, killed and reaped when the guard drops, also
    /// when an assertion failed first.
    struct OwnedChild(std::process::Child);

    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    impl OwnedChild {
        /// Look for the child's exit at most `polls + 1` times, yielding the
        /// thread in between, and never block: `None` means still running.
        fn observe_exit(&mut self, polls: u32) -> Option<std::process::ExitStatus> {
            for _ in 0..polls {
                if let Some(status) = self.0.try_wait().expect("try_wait") {
                    return Some(status);
                }
                std::thread::yield_now();
            }
            self.0.try_wait().expect("try_wait")
        }
    }

    #[test]
    fn an_owned_child_observation_never_blocks_on_a_live_child() {
        let mut child = OwnedChild(
            std::process::Command::new("sleep")
                .arg("120")
                .spawn()
                .expect("could not spawn the stand-in worker process"),
        );
        assert!(
            child.observe_exit(0).is_none(),
            "a live child is reported as still running at once"
        );
    }

    /// A kill that could not be delivered leaves the session `Stopped` for
    /// routing, but the process may still run: fencing it again must neither
    /// read the `Stopped` state as a proof of death nor signal the saved pid a
    /// second time, which may have been reused.
    ///
    /// To SEE THIS RED: let `close_worker_with` answer `AlreadyGone` for any
    /// `Stopped` session again — the second fence reports a proof while the
    /// owned child is alive.
    #[test]
    fn an_unconfirmed_kill_is_not_proven_by_fencing_the_stopped_session_again() {
        let mut server = create_test_server();
        let (_worker_side, _scm_owner) = register_test_worker(&mut server, 5, 4096, 65536);
        let mut child = OwnedChild(
            std::process::Command::new("sleep")
                .arg("120")
                .spawn()
                .expect("could not spawn the stand-in worker process"),
        );
        let pid = child.0.id() as pid_t;
        assert!(pid > 0, "the signalled pid is a single process");
        let token = *server.workers.keys().next().expect("a registered worker");
        server.workers.get_mut(&token).expect("worker").pid = pid;
        let alive = |child: &mut OwnedChild| child.0.try_wait().expect("try_wait").is_none();

        let mut signalled = Vec::new();
        let first = server.close_worker_with(&token, |pid| {
            signalled.push(pid);
            Err(Errno::EPERM)
        });
        assert_eq!(first, WorkerTermination::Unconfirmed(Errno::EPERM));
        assert!(!first.is_proven());
        assert_eq!(server.workers[&token].run_state, RunState::Stopped);
        assert!(!server.is_worker_reachable(5), "stopped for routing");
        assert!(alive(&mut child), "nothing was delivered to the child");

        assert!(
            !server.fence_worker(5),
            "a stopped session whose kill was never proven is not fenced"
        );
        assert!(alive(&mut child), "fencing again signalled the saved pid");

        let second = server.close_worker_with(&token, |pid| {
            signalled.push(pid);
            Ok(())
        });
        assert!(
            !second.is_proven(),
            "a repeated close proved nothing: {second:?}"
        );
        assert_eq!(
            signalled,
            vec![pid],
            "the saved pid is never signalled again"
        );
        assert_eq!(server.workers[&token].run_state, RunState::Stopped);
        assert!(alive(&mut child), "the child outlives every fence attempt");
    }

    /// The end of a worker is an event of `sozu events` when nothing asked for it:
    /// once, however many times its channel is reported closed, and never for a
    /// worker told to stop, nor while the whole proxy stops.
    ///
    /// TO SEE THIS RED: drop the call to `announce_dead_worker` from
    /// `close_worker_with`, or any one of its three conditions
    /// (`crates/bin/src/command/server/workers.rs`).
    #[test]
    fn only_a_worker_that_was_not_told_to_stop_is_announced_dead() {
        let mut server = create_test_server();
        let mut peers = Vec::new();
        for worker_id in 5..8 {
            peers.push(register_ready_test_worker(
                &mut server,
                worker_id,
                4096,
                65536,
            ));
        }
        let task = server.new_task(
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: Rc::default(),
            }),
            Timeout::None,
        );
        server.scatter_on(RequestType::SoftStop(SoftStop {}).into(), task, 0, Some(6));

        let close = |server: &mut Server, worker_id: WorkerId| {
            let token = server
                .workers
                .iter()
                .find_map(|(token, worker)| (worker.id == worker_id).then_some(*token))
                .expect("a registered worker");
            server.close_worker_with(&token, |_| Ok(()));
        };
        for worker_id in [5, 6, 5] {
            close(&mut server, worker_id);
        }
        server.run_state = ServerState::WorkersStopping;
        close(&mut server, 7);

        let announced: Vec<_> = server
            .pending_audit_events
            .iter()
            .map(|event| (event.kind(), event.worker_id))
            .collect();
        assert_eq!(announced, [(EventKind::WorkerKilled, Some(5))]);
    }

    #[test]
    fn restored_stopped_worker_is_retained_for_a_task_then_closes_both_descriptors() {
        #[derive(Debug)]
        struct RetainsWorkerTask {
            worker_token: Token,
            gatherer: DefaultGatherer,
        }

        impl GatheringTask for RetainsWorkerTask {
            fn client_token(&self) -> Option<Token> {
                None
            }

            fn get_gatherer(&mut self) -> &mut dyn Gatherer {
                &mut self.gatherer
            }

            fn snapshot(
                &self,
                _timing: TaskSnapshotTiming,
            ) -> Result<TaskSnapshot, TaskSnapshotError> {
                Err(TaskSnapshotError::UnsupportedTestTask("RetainsWorkerTask"))
            }

            fn retained_worker_token(&self) -> Option<Token> {
                Some(self.worker_token)
            }

            fn on_finish(
                self: Box<Self>,
                _server: &mut Server,
                _client: &mut OptionalClient,
                _timed_out: bool,
            ) {
            }
        }

        let mut hub = create_test_hub();
        let (main_sock, worker_sock) = UnixStream::pair().expect("could not create channel pair");
        let main_side: Channel<WorkerRequest, WorkerResponse> =
            Channel::new(main_sock, 4096, 65536);
        let mut worker_side: Channel<WorkerResponse, WorkerRequest> =
            Channel::new(worker_sock, 4096, 65536);
        let (scm_owner, mut scm_peer) =
            std::os::unix::net::UnixStream::pair().expect("could not create scm pair");
        scm_peer
            .set_nonblocking(true)
            .expect("could not make the scm peer nonblocking");
        let scm_socket =
            ScmSocket::new(scm_owner.as_raw_fd()).expect("could not create scm socket");
        hub.server
            .register_worker(7, 0, main_side, scm_socket)
            .expect("test worker should register");
        let token = *hub.server.workers.keys().next().expect("registered worker");
        // This descriptor-only snapshot fixture models an already-reaped worker.
        let worker = hub.server.workers.get_mut(&token).unwrap();
        worker.run_state = RunState::Stopped;
        worker.process_stop_proven = true;
        let mut worker = hub.server.workers.remove(&token).expect("worker session");
        hub.server
            .poll
            .registry()
            .deregister(&mut worker.channel)
            .unwrap();
        let wire = serde_json::to_vec(&worker.snapshot()).expect("encode worker snapshot");
        let snapshot = serde_json::from_slice(&wire).expect("decode worker snapshot");
        let mut paused = WorkerSession::restore_paused(
            worker.channel.sock,
            scm_owner.into(),
            snapshot,
            4096,
            65536,
        )
        .expect("pause worker snapshot");
        paused
            .register(hub.server.poll.registry())
            .expect("register restored worker");
        hub.server
            .workers
            .insert(token, paused.resume().expect("resume restored worker"));
        assert!(hub.server.workers[&token].process_stop_proven);
        hub.restored_worker_tokens.insert(token);
        hub.restored_session_ticks.insert(token);
        hub.tasks.insert(
            1,
            TaskContainer {
                job: Box::new(RetainsWorkerTask {
                    worker_token: token,
                    gatherer: DefaultGatherer {
                        expected_responses: 1,
                        ..DefaultGatherer::default()
                    },
                }),
                timeout: None,
            },
        );

        hub.collect_unreferenced_restored_stopped_workers();
        assert!(
            hub.server.workers.contains_key(&token),
            "UpgradeWorker phase one must retain its stopped worker SCM socket"
        );

        hub.tasks.remove(&1);
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(!hub.server.workers.contains_key(&token));
        assert!(!hub.restored_worker_tokens.contains(&token));
        assert!(!hub.restored_session_ticks.contains(&token));

        // A concurrent fork may retain CLOEXEC descriptors until its exec.
        // Observe both endpoint identities before asserting either result;
        // the bound still fails on a durable duplicate instead of accepting
        // WouldBlock as successful cleanup.
        let channel_eof = wait_for_eof(&mut worker_side.sock, "restored worker channel");
        let scm_eof = wait_for_eof(&mut scm_peer, "restored worker SCM socket");
        assert!(
            channel_eof.is_ok() && scm_eof.is_ok(),
            "channel: {channel_eof:?}; SCM: {scm_eof:?}"
        );
    }

    /// A task that records its final tally, so a test can assert what the
    /// gatherer accounted without reaching into a boxed `dyn GatheringTask`.
    #[derive(Debug)]
    struct TallyTask {
        gatherer: DefaultGatherer,
        seen: std::rc::Rc<std::cell::Cell<(usize, usize, usize)>>,
    }

    impl GatheringTask for TallyTask {
        fn client_token(&self) -> Option<Token> {
            None
        }
        fn get_gatherer(&mut self) -> &mut dyn Gatherer {
            &mut self.gatherer
        }
        fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
            Err(TaskSnapshotError::UnsupportedTestTask("TallyTask"))
        }
        fn on_finish(
            self: Box<Self>,
            _server: &mut Server,
            _client: &mut OptionalClient,
            _timed_out: bool,
        ) {
            self.seen.set((
                self.gatherer.ok,
                self.gatherer.errors,
                self.gatherer.expected_responses,
            ));
        }
    }

    /// Worker-backed task used to observe the command loop's real poll wakeup.
    #[derive(Debug)]
    struct TimeoutProbeTask {
        gatherer: DefaultGatherer,
        finished_at: std::rc::Rc<std::cell::Cell<Option<Instant>>>,
        stop_server: bool,
    }

    impl GatheringTask for TimeoutProbeTask {
        fn client_token(&self) -> Option<Token> {
            None
        }

        fn get_gatherer(&mut self) -> &mut dyn Gatherer {
            &mut self.gatherer
        }

        fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
            Err(TaskSnapshotError::UnsupportedTestTask("TimeoutProbeTask"))
        }

        fn on_finish(
            self: Box<Self>,
            server: &mut Server,
            _client: &mut OptionalClient,
            timed_out: bool,
        ) {
            assert!(
                timed_out,
                "the silent worker must leave the task to time out"
            );
            self.finished_at.set(Some(Instant::now()));
            if self.stop_server {
                server.run_state = ServerState::Stopping;
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn listener_forward_fixture(
        hub: &mut CommandHub,
        count: u16,
    ) -> (
        Token,
        OwnedListeners,
        std::os::unix::net::UnixStream,
        std::os::unix::net::UnixStream,
        Channel<WorkerResponse, WorkerRequest>,
    ) {
        use std::net::{Ipv6Addr, SocketAddr};

        let (replacement_command, replacement_command_peer) =
            UnixStream::pair().expect("replacement command pair");
        let (sender, replacement_scm) =
            std::os::unix::net::UnixStream::pair().expect("replacement SCM pair");
        nix::sys::socket::setsockopt(&sender, nix::sys::socket::sockopt::SndBuf, &1024)
            .expect("use a small SCM send buffer");
        // The main process closes its own copy.
        let copy = sender.try_clone().expect("another copy").into_raw_fd();
        let scm = ScmSocket::new(copy).expect("replacement SCM socket");
        let token = hub
            .server
            .register_worker(8, 0, Channel::new(replacement_command, 4096, 65536), scm)
            .expect("register replacement")
            .token;

        let listener = std::net::TcpListener::bind("[::1]:0").expect("listen on an ephemeral port");
        let listeners = OwnedListeners(Listeners {
            tcp: (1..=count)
                .map(|port| {
                    (
                        SocketAddr::new(Ipv6Addr::LOCALHOST.into(), port).into(),
                        listener
                            .try_clone()
                            .expect("clone listener FD")
                            .into_raw_fd(),
                    )
                })
                .collect(),
            ..Default::default()
        });
        (
            token,
            listeners,
            sender,
            replacement_scm,
            Channel::new(replacement_command_peer, 4096, 65536),
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stalled_listener_forward_does_not_delay_unrelated_status_timeout() {
        #[derive(Debug)]
        struct StartForward {
            gatherer: DefaultGatherer,
            worker: Token,
            listeners: OwnedListeners,
        }

        impl GatheringTask for StartForward {
            fn client_token(&self) -> Option<Token> {
                None
            }

            fn get_gatherer(&mut self) -> &mut dyn Gatherer {
                &mut self.gatherer
            }

            fn snapshot(
                &self,
                _timing: TaskSnapshotTiming,
            ) -> Result<TaskSnapshot, TaskSnapshotError> {
                Err(TaskSnapshotError::UnsupportedTestTask("StartForward"))
            }

            fn on_finish(
                self: Box<Self>,
                server: &mut Server,
                _client: &mut OptionalClient,
                _timed_out: bool,
            ) {
                let worker_id = server.workers[&self.worker].id;
                let _ = server.start_worker_initialization(
                    self.worker,
                    Some((self.listeners, 7, "stalled-forward")),
                    Box::new(WorkerReadinessTask::new(worker_id)),
                );
            }
        }

        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 3;
        let (_status_peer, _status_scm) =
            register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let (token, listeners, _sender, replacement_scm, _replacement_command_peer) =
            listener_forward_fixture(&mut hub, 800);
        let sent_at = Instant::now();
        let finished_at = std::rc::Rc::new(std::cell::Cell::new(None));
        hub.server.new_task(
            Box::new(StartForward {
                gatherer: DefaultGatherer::default(),
                worker: token,
                listeners,
            }),
            Timeout::None,
        );
        hub.server.scatter(
            RequestType::Status(Status {}).into(),
            Box::new(TimeoutProbeTask {
                gatherer: DefaultGatherer::default(),
                finished_at: finished_at.clone(),
                stop_server: true,
            }),
            Timeout::Custom(Duration::from_millis(100)),
            Some(7),
        );

        assert!(
            !hub.run(),
            "the unrelated Status deadline stops the test loop"
        );
        let elapsed = finished_at.get().expect("Status timed out") - sent_at;
        assert!(
            elapsed < Duration::from_secs(2),
            "the unrelated Status timeout was delayed by stalled SCM forwarding: {elapsed:?}"
        );
        // The replacement remained connected and unread through the probe.
        drop(replacement_scm);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn listener_forward_resumes_after_backpressure_and_releases_startup_fifo() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 3;
        let (token, listeners, _sender, peer, mut command) =
            listener_forward_fixture(&mut hub, 800);
        hub.server
            .start_worker_initialization(
                token,
                Some((listeners, 7, "backpressured-forward")),
                Box::new(WorkerReadinessTask::new(8)),
            )
            .expect("schedule listener transfer");
        let initial_task = hub.server.listener_forwards[&token].initialization;
        assert!(hub.server.queued_tasks[&initial_task].timeout.is_none());
        while hub.server.listener_forwards[&token].writable {
            assert!(
                !hub.advance_listener_forwards(),
                "SCM queue must back up before the peer reads"
            );
        }
        assert!(hub.server.workers[&token].channel.back_buf.available_data() > 0);

        let finished_at = std::rc::Rc::new(std::cell::Cell::new(None));
        let later_task = hub.server.new_task(
            Box::new(TimeoutProbeTask {
                gatherer: DefaultGatherer::default(),
                finished_at,
                stop_server: true,
            }),
            Timeout::Custom(Duration::from_secs(1)),
        );
        hub.server
            .scatter_on(RequestType::Status(Status {}).into(), later_task, 1, None);

        let replacement = std::thread::spawn(move || {
            peer.set_read_timeout(Some(Duration::from_secs(3)))
                .expect("bound SCM reads");
            let scm = ScmSocket::new(peer.as_raw_fd()).expect("replacement SCM socket");
            let received = OwnedListeners(
                scm.receive_listener_batches()
                    .expect("receive frames and terminator"),
            );
            assert_eq!(received.0.tcp.len(), 800);
            assert!(
                received
                    .0
                    .tcp
                    .iter()
                    .map(|(_, fd)| fd)
                    .collect::<HashSet<_>>()
                    .len()
                    == 800
            );

            command.blocking().expect("set blocking command mode");
            let initial = command
                .read_message_blocking_timeout(Some(Duration::from_secs(2)))
                .expect("initial Status after the SCM terminator");
            assert_eq!(
                parse_scatter_request_id(&initial.id),
                Some((8, initial_task, 0))
            );
            assert!(matches!(
                initial.content.request_type,
                Some(RequestType::Status(_))
            ));
            command
                .write_message(&status_answer(&initial.id, ResponseStatus::Ok))
                .expect("acknowledge startup");
            let later = command
                .read_message_blocking_timeout(Some(Duration::from_secs(2)))
                .expect("later Status follows the initial order");
            assert_eq!(
                parse_scatter_request_id(&later.id),
                Some((8, later_task, 1))
            );
            command
        });
        assert!(!hub.run());
        let _replacement_command = replacement.join().expect("replacement completes");
        assert!(hub.server.listener_forwards.is_empty());
        assert_eq!(hub.server.workers[&token].run_state, RunState::Running);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn zero_worker_timeout_allows_batched_listener_forwarding() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 0;
        let (token, listeners, _sender, peer, _command) = listener_forward_fixture(&mut hub, 0);
        hub.server
            .start_worker_initialization(
                token,
                Some((listeners, 7, "empty-forward")),
                Box::new(WorkerReadinessTask::new(8)),
            )
            .expect("schedule empty listener transfer");
        let initial_task = hub.server.listener_forwards[&token].initialization;
        assert!(hub.advance_listener_forwards());
        assert!(hub.server.listener_forwards.is_empty());
        assert!(hub.server.queued_tasks[&initial_task].timeout.is_some());
        peer.set_read_timeout(Some(Duration::from_secs(1)))
            .expect("bound SCM reads");
        let scm = ScmSocket::new(peer.as_raw_fd()).expect("replacement SCM socket");
        assert!(
            scm.receive_listener_batch()
                .expect("receive terminator")
                .is_empty()
        );
    }

    /// Run the actual command event loop with worker-backed tasks and a worker
    /// whose connected channel remains open but never answers.
    fn run_silent_deadline_probe(deadlines: &[(Duration, bool)]) -> (Duration, usize, usize) {
        let mut hub = create_test_hub();
        let (_silent_worker, _scm) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);
        let started_at = Instant::now();
        let finished_at = std::rc::Rc::new(std::cell::Cell::new(None));

        for (index, (timeout, stop_server)) in deadlines.iter().copied().enumerate() {
            let task_id = hub.server.new_task(
                Box::new(TimeoutProbeTask {
                    gatherer: DefaultGatherer::default(),
                    finished_at: finished_at.clone(),
                    stop_server,
                }),
                Timeout::Custom(timeout),
            );
            hub.server.scatter_on(
                RequestType::Status(Status {}).into(),
                task_id,
                index + 1,
                None,
            );
        }

        assert_eq!(
            hub.server.queued_tasks.len(),
            deadlines.len(),
            "every probe task must be admitted before the event loop starts"
        );
        assert_eq!(
            hub.server.in_flight.len(),
            deadlines.len(),
            "every probe task must wait for one answer from the silent worker"
        );

        assert!(
            !hub.run(),
            "the probe stops normally; it is not a main-upgrade handoff"
        );
        let elapsed = finished_at
            .get()
            .expect("the designated early task must have timed out")
            .duration_since(started_at);
        (elapsed, hub.tasks.len(), hub.server.in_flight.len())
    }

    /// Regression (sozu#1826): one later task must not extend the poll sleep
    /// past an earlier task's deadline.
    ///
    /// The first run is a positive witness for the same event loop, worker
    /// channel and timeout callback with only A pending. The second admits A
    /// and B (`A < B`) against one connected worker that never answers. With no
    /// client traffic, worker reply or worker spawn, the poll deadline is the
    /// only wakeup. The failure bound sits halfway between A and B so normal
    /// scheduling latitude cannot make waiting until B look like waiting for A.
    ///
    /// To see this pass under a controlled mutation, select the minimum task
    /// deadline at the `CommandHub::turn` poll calculation. Restore the maximum
    /// selector to see the A+B run stop around B and leave no B task pending.
    #[test]
    fn poll_wakes_for_the_earliest_silent_worker_task_deadline() {
        let early = Duration::from_millis(100);
        let late = Duration::from_secs(2);
        let failure_bound = Duration::from_secs(1);

        let (witness_elapsed, witness_remaining, witness_routes) =
            run_silent_deadline_probe(&[(early, true)]);
        assert_eq!(
            witness_remaining, 0,
            "the one-task witness must finish its only task"
        );
        assert_eq!(
            witness_routes, 0,
            "the one-task witness must retire its worker-response route"
        );
        assert!(
            witness_elapsed < failure_bound,
            "positive witness: A alone must finish before {failure_bound:?}, got {witness_elapsed:?}"
        );

        // Insert B first so neither insertion order nor task id accidentally
        // makes the earlier deadline look privileged.
        let (paired_elapsed, paired_remaining, paired_routes) =
            run_silent_deadline_probe(&[(late, false), (early, true)]);
        assert!(
            paired_elapsed < failure_bound,
            "A must finish before {failure_bound:?} even while B is pending; got {paired_elapsed:?}"
        );
        assert_eq!(
            paired_remaining, 1,
            "B must remain pending when A's earlier deadline wakes the loop"
        );
        assert_eq!(
            paired_routes, 1,
            "A's route must be retired while B's route remains owned by B"
        );
    }

    /// Task whose completion raises an audit event, as `WorkerTask::on_finish`
    /// and `LoadStateTask::on_finish` do through `audit_emit`, which only
    /// queues it with [`Server::push_audit_event`]. The task with
    /// `stop_server` raises nothing: it ends the loop at its own deadline.
    #[derive(Debug)]
    struct AuditOnFinishTask {
        gatherer: DefaultGatherer,
        stop_server: bool,
    }

    impl GatheringTask for AuditOnFinishTask {
        fn client_token(&self) -> Option<Token> {
            None
        }

        fn get_gatherer(&mut self) -> &mut dyn Gatherer {
            &mut self.gatherer
        }

        fn snapshot(&self, _timing: TaskSnapshotTiming) -> Result<TaskSnapshot, TaskSnapshotError> {
            Err(TaskSnapshotError::UnsupportedTestTask("AuditOnFinishTask"))
        }

        fn on_finish(
            self: Box<Self>,
            server: &mut Server,
            _client: &mut OptionalClient,
            _timed_out: bool,
        ) {
            if self.stop_server {
                server.run_state = ServerState::Stopping;
            } else {
                server.push_audit_event(Event {
                    kind: EventKind::StateLoaded as i32,
                    ..Event::default()
                });
            }
        }
    }

    /// Regression (s15-A6): an audit event raised when a task completes must
    /// reach the subscribers when the task ends, not at the next client
    /// request.
    ///
    /// `audit_emit` only queues the event on `Server::pending_audit_events`;
    /// the subscribers are served by `CommandHub::flush_pending_audit_events`,
    /// which the event loop called only after a handled client request. The
    /// completion line of `WorkerTask` and `LoadStateTask` (and
    /// `STATE_LOADED`, which a successful `load_state` raises at no other
    /// time) is raised by `finish_ready_tasks`, outside any request handler,
    /// so on a quiet control plane the subscriber never got it. The loop now
    /// also serves the queue right after that sweep.
    ///
    /// The real event loop runs two tasks against one worker that never
    /// answers: A (early deadline) raises the event, B (late deadline) stops
    /// the loop. No client sends a request, so the only way the subscriber can
    /// get the event is for the loop to serve the queue itself.
    ///
    /// TO SEE THIS RED: delete the call to `flush_pending_audit_events` right
    /// after `self.finish_ready_tasks(now)` in `CommandHub::turn`: the
    /// assertion "subscriber never received ..." fires.
    #[test]
    fn task_completion_audit_event_reaches_subscribers_without_a_later_request() {
        let mut hub = create_test_hub();
        let (_silent_worker, _scm) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);
        let (subscriber, mut peer) = register_observable_client(&mut hub);
        hub.server.event_subscribers.insert(subscriber);

        for (index, (timeout, stop_server)) in [
            (Duration::from_millis(50), false),
            (Duration::from_millis(600), true),
        ]
        .into_iter()
        .enumerate()
        {
            let task_id = hub.server.new_task(
                Box::new(AuditOnFinishTask {
                    gatherer: DefaultGatherer::default(),
                    stop_server,
                }),
                Timeout::Custom(timeout),
            );
            hub.server.scatter_on(
                RequestType::Status(Status {}).into(),
                task_id,
                index + 1,
                None,
            );
        }
        assert_eq!(
            hub.server.queued_tasks.len(),
            2,
            "both tasks must be admitted before the event loop starts"
        );

        assert!(
            !hub.run(),
            "the probe stops normally; it is not a main-upgrade handoff"
        );

        // The loop is over and the subscriber session with it: whatever the
        // main wrote to the socket is still there to read.
        peer.handle_events(Ready::READABLE);
        let _ = peer.run();
        let mut events = Vec::new();
        while let Ok(response) = peer.read_message() {
            if let Some(ResponseContent {
                content_type: Some(ContentType::Event(event)),
            }) = response.content
            {
                events.push(event);
            }
        }
        assert!(
            events
                .iter()
                .any(|event| event.kind == EventKind::StateLoaded as i32),
            "subscriber never received the audit event raised when task A completed, \
             and no client request came to carry it; received {events:?}, \
             still queued: {:?}",
            hub.server.pending_audit_events
        );
        assert!(
            hub.server.pending_audit_events.is_empty(),
            "the completion event is delivered, not left queued: {:?}",
            hub.server.pending_audit_events
        );
    }

    /// Regression (s15-A5): a main that is `Stopping` must not wait without
    /// bound for a client that holds unflushed bytes and never reads.
    ///
    /// `CommandHub::run` kept, while `Stopping`, every client whose
    /// `back_buf` held data, and returned only once no client was left. A
    /// write that hits `WouldBlock` leaves the bytes in `back_buf` and drops
    /// the writable readiness, nothing retries, and the peer is neither in
    /// error nor hung up: a subscriber that stopped reading with a full socket
    /// buffer kept the main alive after its workers were gone, until the
    /// service manager killed it. The wait now ends one `worker_timeout`
    /// after the loop first sees `Stopping`, and not before: an owed response
    /// is given that long to leave.
    ///
    /// The client is registered through `register_client`, its kernel socket
    /// buffer is filled so the response queued next cannot be written, and the
    /// main is stopped as `SIGTERM` stops it, with no worker: the loop starts
    /// `Stopping` with no worker and no task. The peer socket is
    /// held by a helper thread that closes it after `HELPER_RELEASES_PEER`: a
    /// hang-up is the one thing that frees a stuck client today, so the helper
    /// bounds the test and, by being the one to set `released`, tells a main
    /// that gave up from one that was let go. `worker_timeout` is one second,
    /// the deadline the audit proposes for the flush.
    ///
    /// TO SEE THIS RED: make the `Stopping` branch of `CommandHub::turn`
    /// retain every client with `back_buf` data again regardless of its
    /// deadline: "the main was still waiting ..." fires after 5 seconds. For
    /// the lower bound, make that `retain` closure return `false` for every
    /// client, so the main drops it the moment it sees `Stopping`: "the main
    /// gave up ..." fires.
    #[test]
    fn stopping_main_does_not_wait_forever_for_a_client_that_never_reads() {
        const HELPER_RELEASES_PEER: Duration = Duration::from_secs(5);

        let dir = tempfile::tempdir().expect("could not create temp dir");
        let listener =
            UnixListener::bind(dir.path().join("stuck-client.sock")).expect("could not bind");
        let config = Config {
            worker_timeout: 1,
            command_buffer_size: DEFAULT_COMMAND_BUFFER_SIZE,
            max_command_buffer_size: DEFAULT_MAX_COMMAND_BUFFER_SIZE,
            ..Config::default()
        };
        let flush_deadline = Duration::from_secs(u64::from(config.worker_timeout));
        let mut hub = CommandHub::new(listener, None, config, "sozu".to_owned())
            .expect("could not create Hub");

        let (peer, accepted) =
            std::os::unix::net::UnixStream::pair().expect("could not create client pair");
        accepted
            .set_nonblocking(true)
            .expect("could not make client nonblocking");
        hub.register_client(UnixStream::from_std(accepted));
        let token = *hub.clients.keys().next().expect("registered client token");

        // Fill the kernel buffer the way a client that stopped reading does,
        // then queue one more response: it cannot leave `back_buf`.
        {
            let client = hub.clients.get_mut(&token).expect("registered client");
            let chunk = [0_u8; 4096];
            loop {
                match std::io::Write::write(&mut client.channel.sock, &chunk) {
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => panic!("could not fill the client socket: {error}"),
                }
            }
            client.return_processing("response the client never reads");
            client.update_readiness(Ready::WRITABLE);
            assert!(matches!(client.ready(), ClientResult::NothingToDo));
            assert!(
                client.channel.back_buf.available_data() > 0,
                "the response must be stuck in the back buffer"
            );
            assert!(
                !wants_to_tick(&client.channel),
                "a stuck client must not ask for a retry: nothing wakes the loop for it"
            );
        }

        let (loop_over, helper_wakes) = std::sync::mpsc::channel::<()>();
        let helper = std::thread::spawn(move || {
            let released = matches!(
                helper_wakes.recv_timeout(HELPER_RELEASES_PEER),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            );
            drop(peer);
            released
        });

        // Enter `Stopping` the way `SIGTERM` does, through `begin_stop` and
        // `StopTask::on_finish`: with no worker the stop task is finished at
        // once, so a fix that dates the stop where the state changes sees it.
        begin_stop(&mut hub.server, None, false);
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(
            hub.run_state,
            ServerState::Stopping,
            "with no worker to wait for, the stop task must end at once"
        );
        let stuck_bytes = hub.clients[&token].channel.back_buf.available_data();
        let started_at = Instant::now();
        let upgrading = hub.run();
        let elapsed = started_at.elapsed();
        let _ = loop_over.send(());
        let released = helper.join().expect("helper thread");

        assert!(!upgrading, "the loop stops normally");
        assert!(
            !released,
            "the main was still waiting {elapsed:?} after it began stopping, for a client \
             that holds {stuck_bytes} unflushed bytes and never reads: it returned only \
             because the peer hung up"
        );
        // The deadline is dated inside `run`, after `started_at`: exact, not
        // load-sensitive.
        assert!(
            elapsed >= flush_deadline,
            "the main gave up after {elapsed:?} on a client that holds {stuck_bytes} \
             unflushed bytes, before its {flush_deadline:?} flush deadline"
        );
    }

    /// Regression (sozu#1313): a request that can NEVER be delivered on a
    /// worker channel must be accounted as a `Failure` for the owning task.
    ///
    /// `scatter_on` counted every targeted worker in `expected_responses`
    /// whether or not the write succeeded, and `WorkerSession::send` only
    /// logged the error. `ok + errors` could therefore never reach `expected`,
    /// `has_finished` never fired, and on the bulk replay paths — which
    /// scattered with `Timeout::None` — the task and the client waiting on it
    /// hung forever, which is the "no responses at all" half of the incident.
    ///
    /// The frame here is larger than the channel ceiling itself, so no amount
    /// of draining will ever admit it: unlike a transient overflow it is NOT
    /// parked in `pending` (parking it would hang the task just as thoroughly),
    /// it fails immediately. See `sessions.rs::is_transient_overflow`.
    ///
    /// To SEE THIS RED: make `WorkerSession::send` swallow the error again
    /// (`return Ok(())` instead of `Err(e)`), or drop the synthetic-failure
    /// block at the end of `scatter_on` — `has_finished` is then false and the
    /// tally stays `(0, 0, 1)`.
    #[test]
    fn a_request_that_cannot_be_queued_is_accounted_as_a_failure() {
        let mut hub = create_test_hub();
        // An 8-byte ceiling cannot hold even the length prefix plus payload of
        // the smallest request, at any time.
        let (_worker_side, _scm) = register_ready_test_worker(&mut hub.server, 0, 8, 8);

        let seen = std::rc::Rc::new(std::cell::Cell::new((0, 0, 0)));
        let task_id = hub.server.new_task(
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: seen.clone(),
            }),
            Timeout::None,
        );
        hub.server
            .scatter_on(RequestType::Status(Status {}).into(), task_id, 1, None);

        assert!(
            hub.server.in_flight.is_empty(),
            "a request that never left the master must register no in-flight entry"
        );
        let mut container = hub
            .server
            .queued_tasks
            .remove(&task_id)
            .expect("the task must still be queued");
        assert!(
            container.job.get_gatherer().has_finished(),
            "a write failure must complete the fan-out instead of hanging it"
        );
        hub.handle_finishing_task(task_id, container, false);
        assert_eq!(
            seen.get(),
            (0, 1, 1),
            "the unqueueable request must be accounted as exactly one failure"
        );
    }

    #[test]
    fn only_the_destination_worker_can_answer_a_scattered_request() {
        let mut hub = create_test_hub();
        let (mut destination, _destination_scm) =
            register_ready_test_worker(&mut hub.server, 0, 4096, 65536);
        let (_other, _other_scm) = register_ready_test_worker(&mut hub.server, 1, 4096, 65536);
        let seen = std::rc::Rc::new(std::cell::Cell::new((0, 0, 0)));
        let task_id = hub.server.new_task(
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: seen.clone(),
            }),
            Timeout::None,
        );
        hub.server
            .scatter_on(RequestType::Status(Status {}).into(), task_id, 0, Some(0));
        let requests = drain_worker_requests(&mut hub.server, &mut destination);
        assert_eq!(requests.len(), 1);
        let id = &requests[0].id;

        hub.handle_worker_response(1, status_answer(id, ResponseStatus::Failure));
        assert_eq!(
            hub.server.in_flight.get(id),
            Some(&task_id),
            "a response from a different worker must leave the route in flight"
        );
        assert!(
            !hub.server
                .queued_tasks
                .get_mut(&task_id)
                .expect("the task must still be queued")
                .job
                .get_gatherer()
                .has_finished(),
            "a different worker must not advance the task"
        );

        hub.handle_worker_response(0, status_answer(id, ResponseStatus::Ok));
        assert!(!hub.server.in_flight.contains_key(id));
        let mut task = hub.server.queued_tasks.remove(&task_id).expect("the task");
        assert!(task.job.get_gatherer().has_finished());
        hub.handle_finishing_task(task_id, task, false);
        assert_eq!(seen.get(), (1, 0, 1));
    }

    /// Regression (sozu#1313): closing a worker must only fail the requests
    /// that are STILL in flight on it, never the ones it already answered.
    ///
    /// `in_flight` was purged only when the whole task finished, so a worker
    /// that answered the first entries of a bulk replay and then crashed had
    /// EVERY one of its ids re-fed as a synthetic `Failure`. A replay the fleet
    /// actually applied was then reported to the client — and to the audit
    /// trail — as failed, and the per-entry rollback saw phantom rejections.
    ///
    /// To SEE THIS RED: drop the terminal-response `in_flight.remove` from
    /// `handle_worker_response` — the tally below becomes `(1, 1, 2)` and the
    /// task reports itself finished before worker 1 ever answered.
    #[test]
    fn closing_a_worker_only_fails_its_unanswered_requests() {
        let mut hub = create_test_hub();
        let (_worker_0, _scm_0) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);
        let (_worker_1, _scm_1) = register_ready_test_worker(&mut hub.server, 1, 4096, 65536);

        let seen = std::rc::Rc::new(std::cell::Cell::new((0, 0, 0)));
        let task_id = hub.server.new_task(
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: seen.clone(),
            }),
            Timeout::None,
        );
        hub.server
            .scatter_on(RequestType::Status(Status {}).into(), task_id, 1, None);
        assert_eq!(
            hub.server.in_flight.len(),
            2,
            "the entry must be in flight on both workers"
        );

        // Worker 0 applies the entry...
        hub.handle_worker_response(
            0,
            WorkerResponse {
                id: format!("0-{task_id}-1"),
                status: ResponseStatus::Ok.into(),
                message: String::new(),
                content: None,
            },
        );
        assert_eq!(
            hub.server.in_flight.len(),
            1,
            "an answered request must leave the in-flight map immediately"
        );
        // ...and then dies. Only worker 1 is still owed an answer.
        hub.fail_in_flight_requests_of_worker(0);

        let mut container = hub
            .server
            .queued_tasks
            .remove(&task_id)
            .expect("the task must still be queued");
        assert!(
            !container.job.get_gatherer().has_finished(),
            "the task must still wait for the worker that has not answered"
        );
        hub.handle_finishing_task(task_id, container, false);
        assert_eq!(
            seen.get(),
            (1, 0, 2),
            "a dead worker's already-answered requests must not be re-counted as failures"
        );
    }

    /// Regression (sozu#1313): a bulk scatter larger than the channel back
    /// buffer must be delivered in full and in order, not truncated at the
    /// ceiling.
    ///
    /// `load_state` queues every saved entry onto every worker inside ONE
    /// event-loop iteration, with no flush in between. Past `max_buffer_size`
    /// (2 MB by default) `write_delimited_message` refused the frame and the
    /// entry was dropped — while still being counted in `expected_responses`,
    /// so the task hung. The overflow now goes to the per-worker `pending`
    /// queue and is drained from the WRITABLE path, which is exactly what this
    /// test drives: no synchronous flush, no sleep, no blocked event loop.
    ///
    /// To SEE THIS RED: make `WorkerSession::send` return the
    /// `MessageTooLarge` error instead of queueing (and drop `flush_pending`)
    /// — only the handful of requests that fit under the ceiling arrive.
    #[test]
    fn a_bulk_scatter_larger_than_the_back_buffer_is_fully_delivered() {
        const ENTRIES: usize = 500;

        let mut hub = create_test_hub();
        // 4 KiB ceiling: 500 queued requests overflow it many times over,
        // exactly as a large state file overflows the 2 MB default.
        let (mut worker_side, _scm) = register_ready_test_worker(&mut hub.server, 0, 512, 4096);

        let seen = std::rc::Rc::new(std::cell::Cell::new((0, 0, 0)));
        let task_id = hub.server.new_task(
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: seen.clone(),
            }),
            Timeout::None,
        );
        for request_id in 1..=ENTRIES {
            hub.server.scatter_on(
                RequestType::Status(Status {}).into(),
                task_id,
                request_id,
                None,
            );
        }

        assert_eq!(
            hub.server.in_flight.len(),
            ENTRIES,
            "every entry must be accepted for delivery, none dropped at the ceiling"
        );

        // Drive the event loop's WRITABLE path: `ready()` drains the back
        // buffer onto the socket and refills it from `pending`, exactly as the
        // supervisor does on each mio writability event. The worker end reads
        // in between, as a live worker would.
        let mut received = vec![];
        for _ in 0..(ENTRIES * 4) {
            for worker in hub.server.workers.values_mut() {
                worker.update_readiness(Ready::WRITABLE);
                let _ = worker.ready();
            }
            worker_side.handle_events(Ready::READABLE);
            received.extend(crate::command::sessions::extract_messages(&mut worker_side));
            if received.len() == ENTRIES {
                break;
            }
        }

        let ids: Vec<String> = received.into_iter().map(|request| request.id).collect();
        let expected: Vec<String> = (1..=ENTRIES)
            .map(|request_id| format!("0-{task_id}-{request_id}"))
            .collect();
        assert_eq!(
            ids, expected,
            "every scattered entry must reach the worker, in order, past the back buffer ceiling"
        );
    }

    /// Regression (sozu#1826): the event loop must wake up for the EARLIEST
    /// task deadline, not the latest one.
    ///
    /// Two worker-backed tasks are scattered to a worker that never answers,
    /// with deadlines A (50 ms) < B (60 s). Nothing else produces readiness,
    /// so the `poll` timeout is the only thing that brings the loop back to
    /// the sweep that reaps an expired task. That timeout must not outlast A.
    ///
    /// To SEE THIS RED: select the deadline with `.max()` in
    /// `TaskTable::next_deadline` (`crates/bin/src/command/tasks.rs`) and drop
    /// its assertion, which fires first — the loop then sleeps until B.
    #[test]
    fn poll_wakes_up_for_the_earliest_task_deadline() {
        let mut hub = create_test_hub();
        let (_silent_worker, _scm) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);

        let early = Duration::from_millis(50);
        let late = Duration::from_secs(60);
        let mut task_ids = vec![];
        for timeout in [late, early] {
            let task_id = hub.server.new_task(
                Box::new(TallyTask {
                    gatherer: DefaultGatherer::default(),
                    seen: Default::default(),
                }),
                Timeout::Custom(timeout),
            );
            hub.server
                .scatter_on(RequestType::Status(Status {}).into(), task_id, 1, None);
            task_ids.push(task_id);
        }
        // What the top of `turn` does once per iteration: queued tasks migrate
        // into the hub's task map.
        let queued = std::mem::take(&mut hub.server.queued_tasks);
        hub.tasks.extend(queued);
        assert_eq!(hub.tasks.len(), 2, "both tasks must be pending");
        assert_eq!(
            hub.server.in_flight.len(),
            2,
            "both tasks must still be owed an answer by the silent worker"
        );

        let poll_timeout = hub
            .next_poll_timeout(Instant::now())
            .expect("pending tasks with deadlines must bound the poll timeout");
        assert!(
            poll_timeout <= early,
            "the loop must wake up by the earliest deadline ({early:?}), got {poll_timeout:?}"
        );
    }

    /// Regression (sozu#1827): cancelling a task must retire every worker
    /// response route it registered, and only those.
    ///
    /// `cancel_task` dropped the queued task but left its `in_flight` routes.
    /// A late worker answer then resolved to a task that no longer exists, and
    /// a worker closing re-fed every leftover route as a synthetic failure for
    /// it; each failed state replay (`load_state`'s parse-error branch, the
    /// only caller) leaked its routes for the life of the main process.
    ///
    /// To SEE THIS RED: drop the `retire_routes_of` from `TaskTable::cancel`
    /// (`crates/bin/src/command/tasks.rs`) — the cancelled task's two routes
    /// survive the cancellation.
    #[test]
    fn cancelling_a_task_retires_only_its_response_routes() {
        let mut hub = create_test_hub();
        let (_worker_0, _scm_0) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);
        let (_worker_1, _scm_1) = register_ready_test_worker(&mut hub.server, 1, 4096, 65536);

        let new_tally_task = |hub: &mut CommandHub, seen| {
            hub.server.new_task(
                Box::new(TallyTask {
                    gatherer: DefaultGatherer::default(),
                    seen,
                }),
                Timeout::None,
            )
        };
        let cancelled_seen = std::rc::Rc::new(std::cell::Cell::new((0, 0, 0)));
        let cancelled = new_tally_task(&mut hub, cancelled_seen.clone());
        hub.server
            .scatter_on(RequestType::Status(Status {}).into(), cancelled, 1, None);
        let kept_seen = std::rc::Rc::new(std::cell::Cell::new((0, 0, 0)));
        let kept = new_tally_task(&mut hub, kept_seen.clone());
        hub.server
            .scatter_on(RequestType::Status(Status {}).into(), kept, 1, Some(0));
        assert_eq!(
            hub.server.in_flight.len(),
            3,
            "2 + 1 routes before cancelling"
        );

        hub.server.cancel_task(cancelled);

        let routes: Vec<(RequestId, TaskId)> = hub
            .server
            .in_flight
            .iter()
            .map(|(id, task)| (id.clone(), *task))
            .collect();
        assert_eq!(
            routes,
            vec![(format!("0-{kept}-1"), kept)],
            "cancellation must retire the cancelled task's routes and keep the other task's"
        );

        // A late answer to the cancelled task finds no route at all...
        hub.handle_worker_response(
            1,
            WorkerResponse {
                id: format!("1-{cancelled}-1"),
                status: ResponseStatus::Ok.into(),
                message: String::new(),
                content: None,
            },
        );
        // ...and worker 0 closing fails only what is still owed on it: the
        // kept task's route, never the cancelled task's.
        hub.fail_in_flight_requests_of_worker(0);

        assert!(
            hub.server.in_flight.is_empty(),
            "no route may outlive the worker answers and closure that retire them"
        );
        let mut container = hub
            .server
            .queued_tasks
            .remove(&kept)
            .expect("the kept task must still be queued");
        assert!(
            container.job.get_gatherer().has_finished(),
            "worker 0 closing must complete the kept task"
        );
        hub.handle_finishing_task(kept, container, false);
        assert_eq!(
            kept_seen.get(),
            (0, 1, 1),
            "the kept task must account its own worker's closure as one failure"
        );
        assert!(
            hub.server.queued_tasks.is_empty() && hub.tasks.is_empty(),
            "the cancelled task must not be resurrected by a late answer"
        );
        assert_eq!(
            cancelled_seen.get(),
            (0, 0, 0),
            "a cancelled task never finishes"
        );
    }

    /// Regression: a `Stopping` worker that closes before answering fails
    /// its in-flight requests, so a task with no deadline waiting on it
    /// finishes and its client is answered.
    ///
    /// `upgrade --worker` marks the old worker `Stopping`, then waits for its
    /// `SoftStop` answer in a `Timeout::None` task. The close path only
    /// synthesised failures for an `is_active` worker, which `Stopping` is
    /// not: the task never finished and stayed in the hub, with its route in
    /// `in_flight`, until the main process restarted.
    ///
    /// The worker's pid is a child this test owns, so the real
    /// `close_worker` `SIGKILL` reaches it and not the test's process group.
    ///
    /// To SEE THIS RED: gate `on_worker_channel_closed`'s failure synthesis on
    /// `WorkerSession::is_active` again — the route stays in `in_flight` and
    /// the task stays unfinished.
    #[test]
    fn a_stopping_worker_closing_finishes_its_pending_task() {
        let mut hub = create_test_hub();
        let (_worker_0, _scm_0) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("could not spawn the stand-in worker process");
        let token = {
            let worker = hub
                .server
                .workers
                .values_mut()
                .find(|worker| worker.id == 0)
                .expect("worker 0 is registered");
            worker.pid = child.id() as pid_t;
            worker.run_state = RunState::Stopping;
            worker.token
        };

        let seen = std::rc::Rc::new(std::cell::Cell::new((0, 0, 0)));
        let soft_stop = hub.server.new_task(
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: seen.clone(),
            }),
            Timeout::None,
        );
        hub.server.scatter_on(
            RequestType::SoftStop(SoftStop {}).into(),
            soft_stop,
            0,
            Some(0),
        );
        let queued = std::mem::take(&mut hub.server.queued_tasks);
        hub.tasks.extend(queued);
        assert_eq!(
            hub.server.in_flight.len(),
            1,
            "the SoftStop must be owed an answer by the Stopping worker"
        );
        assert!(
            !hub.tasks
                .get_mut(&soft_stop)
                .expect("the SoftStop task is pending")
                .job
                .get_gatherer()
                .has_finished(),
            "the SoftStop task must wait for its worker"
        );

        // The old worker exits without answering its `SoftStop`.
        hub.on_worker_channel_closed(&token, 0);
        // The session stays registered, now `Stopped`, and may report
        // `CloseSession` again: that must not synthesise a second failure.
        // Issued before reaping, while the pid still names our zombie child.
        hub.on_worker_channel_closed(&token, 0);
        let status = child.wait().expect("could not reap the stand-in worker");
        assert!(!status.success(), "close_worker must have killed it");

        assert!(
            hub.server.in_flight.is_empty(),
            "the Stopping worker's close must retire its in-flight route"
        );
        let mut container = hub
            .tasks
            .remove(&soft_stop)
            .expect("the task is reaped by the next loop iteration");
        assert!(
            container.job.get_gatherer().has_finished(),
            "the Stopping worker's close must finish the SoftStop task"
        );
        hub.handle_finishing_task(soft_stop, container, false);
        assert_eq!(
            seen.get(),
            (0, 1, 1),
            "the unanswered SoftStop must be accounted as one failure"
        );
        assert!(hub.tasks.is_empty() && hub.server.queued_tasks.is_empty());
    }

    /// A worker the test fully owns the far end of: its command channel, its
    /// SCM socket and its process. The SCM descriptor is handed to the Hub
    /// (`ScmSocket` borrows it and has no `Drop`), so the peer reaching EOF
    /// proves the Hub closed it; the process is a real child, so the real
    /// `close_worker` `SIGKILL` reaches it and not the test's process group.
    struct DyingWorker {
        token: Token,
        pid: u32,
        child: OwnedChild,
        channel_peer: Channel<WorkerResponse, WorkerRequest>,
        scm_peer: std::os::unix::net::UnixStream,
    }

    /// Register worker 0 on `hub`, answered and `Running`, with a stand-in
    /// process that stays alive until the worker is closed.
    fn register_dying_worker(hub: &mut CommandHub) -> DyingWorker {
        register_waitable_worker(hub, 0)
    }

    fn observe_owned_exit(hub: &mut CommandHub, token: Token) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !hub.server.workers[&token].exit_is_confirmed() {
            hub.server.observe_unconfirmed_stopped_workers();
            assert!(
                Instant::now() < deadline,
                "the supervisor must observe worker exit"
            );
            std::thread::yield_now();
        }
    }

    fn register_waitable_worker(hub: &mut CommandHub, worker_id: WorkerId) -> DyingWorker {
        register_waitable_worker_with(hub, worker_id, |scm_peer| {
            scm_peer
                .set_nonblocking(true)
                .expect("could not make the scm peer nonblocking");
            OwnedChild(
                std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .expect("could not spawn the stand-in worker process"),
            )
        })
    }

    fn register_waitable_worker_with(
        hub: &mut CommandHub,
        worker_id: WorkerId,
        spawn: impl FnOnce(&std::os::unix::net::UnixStream) -> OwnedChild,
    ) -> DyingWorker {
        let (main_sock, worker_sock) = UnixStream::pair().expect("could not create channel pair");
        let main_side: Channel<WorkerRequest, WorkerResponse> =
            Channel::new(main_sock, 4096, 65536);
        let channel_peer: Channel<WorkerResponse, WorkerRequest> =
            Channel::new(worker_sock, 4096, 65536);
        let (scm_owner, scm_peer) =
            std::os::unix::net::UnixStream::pair().expect("could not create scm pair");
        let scm_socket =
            ScmSocket::new(scm_owner.as_raw_fd()).expect("could not create scm socket");
        let child = spawn(&scm_peer);
        let pid = child.0.id();
        hub.server
            .register_worker(worker_id, pid as pid_t, main_side, scm_socket)
            .expect("test worker should register");
        let token = hub
            .server
            .workers
            .values_mut()
            .find(|worker| worker.id == worker_id)
            .map(|worker| {
                worker.run_state = RunState::Running;
                worker.token
            })
            .expect("worker is registered");
        // ScmSocket borrows this descriptor; transfer ownership to the Hub so
        // the test observes its peer closing without a competing owner.
        let _scm_fd = scm_owner.into_raw_fd();
        DyingWorker {
            token,
            pid,
            child,
            channel_peer,
            scm_peer,
        }
    }

    fn retained_shutdown_child(hub: &mut CommandHub) -> DyingWorker {
        hub.server.config.worker_timeout = 1;
        let (upgrade_client, _upgrade_peer) = register_observable_client(hub);
        let source = register_waitable_worker(hub, 7);
        let mut replacement = register_dying_worker(hub);
        hub.server
            .workers
            .get_mut(&replacement.token)
            .expect("replacement")
            .run_state = RunState::NotAnswering;
        start_unacknowledged_replacement_activation(
            hub,
            upgrade_client,
            (7, 0),
            &mut replacement.channel_peer,
        );
        hub.on_worker_channel_closed(&source.token, 7);
        observe_owned_exit(hub, source.token);
        assert_eq!(
            hub.server.close_worker_with(&replacement.token, |pid| {
                assert_eq!(pid, replacement.pid as pid_t);
                Err(Errno::EPERM)
            }),
            WorkerTermination::Unconfirmed(Errno::EPERM)
        );
        replacement
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reversible_setup_failure_retains_the_unfenced_child_for_retry() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 2;
        let (client_token, _client_peer) = register_observable_client(&mut hub);
        let (mut source_peer, _source_scm) =
            register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let mut replacement = register_waitable_worker(&mut hub, 8);
        let token = replacement.token;
        let scm_fd = hub.server.workers[&token].scm_fd().expect("registered SCM");
        let scm_token = hub.server.next_session_token();
        hub.server
            .poll
            .registry()
            .register(&mut SourceFd(&scm_fd), scm_token, Interest::WRITABLE)
            .expect("pre-register SCM to make forwarding setup fail with EEXIST");
        // Leave a real waitable child in the state reported when SIGKILL fails.
        assert_eq!(
            hub.server.close_worker_with(&token, |pid| {
                assert_eq!(pid, replacement.pid as pid_t);
                Err(Errno::EPERM)
            }),
            WorkerTermination::Unconfirmed(Errno::EPERM)
        );
        let error = hub
            .server
            .start_worker_initialization(
                token,
                Some((OwnedListeners(Listeners::default()), 7, "failed-setup")),
                Box::new(WorkerReadinessTask::new(8)),
            )
            .expect_err("SCM forwarding setup must fail");
        assert!(matches!(
            error,
            ServerError::RegisterChannel(error) if error.kind() == ErrorKind::AlreadyExists
        ));
        hub.collect_unreferenced_restored_stopped_workers();
        let retained = hub
            .server
            .listener_handoff_replacements
            .get(&7)
            .expect("failed setup must retain the replacement under its source ID");
        assert_eq!(retained.worker_id, 8);
        assert_eq!(retained.transfer_id.as_deref(), Some("failed-setup"));
        assert!(!retained.activation_requested);
        assert_eq!(hub.server.workers[&token].pid, replacement.pid as pid_t);
        assert!(!hub.server.workers[&token].process_stop_proven);
        assert!(!hub.server.listener_forwards.contains_key(&token));
        assert_eq!(hub.live_task_count(), 0, "no startup order was queued");
        wait_for_eof(&mut replacement.scm_peer, "failed replacement SCM stream")
            .expect("a child waiting for its first listener batch must see EOF");
        assert!(drain_worker_requests(&mut hub.server, &mut source_peer).is_empty());

        let (server, client) = hub.get_client_mut(&client_token).expect("upgrade client");
        server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
        let deadline = Instant::now() + Duration::from_secs(3);
        while hub.server.listener_handoff_replacements.contains_key(&7) {
            assert!(Instant::now() < deadline, "retry did not reconcile exit");
            let delay = hub
                .next_poll_timeout(Instant::now())
                .expect("pending fence must have a deadline");
            std::thread::sleep(delay);
            hub.finish_ready_tasks(Instant::now());
        }
        let resume = next_listener_handoff_order(&mut hub, &mut source_peer);
        assert!(matches!(
            resume.content.request_type,
            Some(RequestType::ListenerHandoff(handoff))
                if handoff.resume() && handoff.transfer_id == "failed-setup"
        ));
        assert_eq!(hub.server.workers[&token].pid, 0, "reaped before resume");
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(!hub.server.workers.contains_key(&token));
    }

    #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
    #[test]
    fn reversible_setup_failure_releases_scm_when_half_close_fails() {
        use std::process::{Command, Stdio};

        use nix::sys::{
            socket::{MsgFlags, recv},
            wait::{Id, waitid},
        };

        for shutdown_error in [Errno::EPERM, Errno::EINTR, Errno::ENOTCONN] {
            let mut hub = create_test_hub();
            let (client_token, _client_peer) = register_observable_client(&mut hub);
            let (mut source_peer, _source_scm) =
                register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
            let peer_closed = shutdown_error == Errno::ENOTCONN;
            let DyingWorker {
                token,
                pid,
                mut child,
                channel_peer: _replacement_peer,
                scm_peer,
            } = register_waitable_worker_with(&mut hub, 8, |scm_peer| {
                // The stand-in reads until SCM EOF. In the disconnected case
                // a separate pipe keeps it alive after the SCM peer closes.
                let stdin = if peer_closed {
                    Stdio::piped()
                } else {
                    Stdio::from(OwnedFd::from(
                        scm_peer.try_clone().expect("duplicate SCM peer"),
                    ))
                };
                OwnedChild(
                    Command::new("cat")
                        .stdin(stdin)
                        .stdout(Stdio::null())
                        .spawn()
                        .expect("spawn bootstrap reader"),
                )
            });
            let scm_peer = if peer_closed {
                drop(scm_peer);
                None
            } else {
                Some(scm_peer)
            };
            let pid = Pid::from_raw(pid as pid_t);
            let scm_fd = hub.server.workers[&token].scm_fd().expect("registered SCM");
            let scm_token = hub.server.next_session_token();
            hub.server
                .poll
                .registry()
                .register(&mut SourceFd(&scm_fd), scm_token, Interest::WRITABLE)
                .expect("pre-register SCM to make forwarding setup fail with EEXIST");
            assert_eq!(
                hub.server.close_worker_with(&token, |target| {
                    assert_eq!(target, pid.as_raw());
                    Err(Errno::EPERM)
                }),
                WorkerTermination::Unconfirmed(Errno::EPERM)
            );
            let mut shutdown_attempted = false;
            let error = hub
                .server
                .start_worker_initialization_with_shutdown(
                    token,
                    Some((OwnedListeners(Listeners::default()), 7, "failed-scm-close")),
                    Box::new(WorkerReadinessTask::new(8)),
                    |fd| {
                        assert_eq!(fd, scm_fd);
                        shutdown_attempted = true;
                        Err(shutdown_error)
                    },
                )
                .expect_err("SCM forwarding setup must fail");
            assert!(matches!(
                error,
                ServerError::RegisterChannel(error) if error.kind() == ErrorKind::AlreadyExists
            ));
            assert!(shutdown_attempted);
            hub.collect_unreferenced_restored_stopped_workers();
            assert_eq!(hub.server.listener_handoff_replacements[&7].worker_id, 8);
            assert_eq!(hub.server.workers[&token].pid, pid.as_raw());
            assert!(!hub.server.workers[&token].process_stop_proven);
            assert!(drain_worker_requests(&mut hub.server, &mut source_peer).is_empty());
            assert!(hub.server.workers[&token].scm_fd().is_none());
            if scm_peer.is_none() {
                assert!(!hub.server.replacement_has_exited(8, false));
                drop(child.0.stdin.take().expect("stand-in exit pipe"));
            }

            // A concurrent fork can hold the main endpoint until exec.
            // The reader exiting successfully establishes that it saw EOF.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let status = waitid(
                    Id::Pid(pid),
                    WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG,
                )
                .expect("observe the bootstrap reader without reaping it");
                if status != WaitStatus::StillAlive {
                    assert_eq!(status, WaitStatus::Exited(pid, 0));
                    break;
                }
                assert!(Instant::now() < deadline, "bootstrap reader did not exit");
                std::thread::yield_now();
            }
            if let Some(scm_peer) = scm_peer {
                assert_eq!(
                    recv(scm_peer.as_raw_fd(), &mut [0], MsgFlags::MSG_DONTWAIT),
                    Ok(0),
                    "the SCM peer must see EOF after shutdown failed with {shutdown_error}"
                );
            }

            let (server, client) = hub.get_client_mut(&client_token).expect("upgrade client");
            server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
            let resume = next_listener_handoff_order(&mut hub, &mut source_peer);
            assert!(matches!(
                resume.content.request_type,
                Some(RequestType::ListenerHandoff(handoff))
                    if handoff.resume() && handoff.transfer_id == "failed-scm-close"
            ));
            assert_eq!(waitpid(pid, Some(WaitPidFlag::WNOHANG)), Err(Errno::ECHILD));
            hub.collect_unreferenced_restored_stopped_workers();
            assert!(!hub.server.workers.contains_key(&token));
        }
    }

    fn next_stop_response(
        hub: &mut CommandHub,
        token: Token,
        peer: &mut Channel<Request, Response>,
    ) -> Response {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            hub.finish_ready_tasks(Instant::now());
            flush_client_responses(hub, token, peer);
            if let Ok(response) = peer.read_message() {
                assert!(
                    peer.read_message().is_err(),
                    "a stop must answer exactly once"
                );
                return response;
            }
            assert!(
                Instant::now() < deadline,
                "stop did not give a terminal response"
            );
            let delay = hub
                .next_poll_timeout(Instant::now())
                .expect("exit check needs a deadline");
            std::thread::sleep(delay.max(Duration::from_millis(1)));
        }
    }

    fn submit_stop(hub: &mut CommandHub, request: RequestType) -> Channel<Request, Response> {
        let (token, mut peer) = register_observable_client(hub);
        let (server, client) = hub.get_client_mut(&token).expect("client");
        server.handle_client_request(client, request.into());
        flush_client_responses(hub, token, &mut peer);
        assert_eq!(
            peer.read_message().expect("progress").status(),
            ResponseStatus::Processing
        );
        assert!(
            peer.read_message().is_err(),
            "only progress before the stop settles"
        );
        peer
    }

    #[test]
    fn terra_regression_failed_stop_response_stays_a_failure_after_forced_exit() {
        use sozu_command_lib::proto::command::HardStop;

        for request in [
            RequestType::SoftStop(SoftStop {}),
            RequestType::HardStop(HardStop {}),
        ] {
            let mut hub = create_test_hub();
            let worker = register_dying_worker(&mut hub);
            let (token, mut peer) = register_observable_client(&mut hub);
            begin_stop(
                &mut hub.server,
                Some(token),
                matches!(request, RequestType::HardStop(_)),
            );
            assert_eq!(hub.server.in_flight.len(), 1);
            hub.on_worker_channel_closed(&worker.token, 0);
            assert!(hub.server.in_flight.is_empty());

            let deadline = Instant::now() + Duration::from_secs(3);
            while !Server::try_reap_worker(
                &Kernel::default(),
                hub.server.workers.get_mut(&worker.token).unwrap(),
                false,
            ) {
                assert!(
                    Instant::now() < deadline,
                    "wait for the worker killed on channel close"
                );
                std::thread::yield_now();
            }
            let reply = next_stop_response(&mut hub, token, &mut peer);
            assert_eq!(reply.status(), ResponseStatus::Failure, "{reply:?}");
            assert!(reply.message.contains("SIGKILL"), "{reply:?}");
            assert_eq!(hub.server.run_state, ServerState::Stopping);
        }
    }

    #[test]
    fn terra_regression_delivered_kill_retains_the_slot_routes_and_descriptors() {
        let mut hub = create_test_hub();
        hub.server.config.worker_automatic_restart = true;
        hub.server.config.worker_count = 1;
        let mut worker = register_dying_worker(&mut hub);
        hub.server.bootstrapping_workers.insert(0);
        let task = hub.server.new_task(
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: Default::default(),
            }),
            Timeout::None,
        );
        hub.server
            .scatter_on(RequestType::SoftStop(SoftStop {}).into(), task, 0, None);
        assert_eq!(hub.server.in_flight.len(), 1);

        // Simulate delivery without changing the owned child's liveness.
        let termination = hub.server.close_worker_with(&worker.token, |_| Ok(()));
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(hub.server.workers.contains_key(&worker.token));
        assert_eq!(hub.server.in_flight.len(), 1);
        assert_eq!(
            (
                termination.is_proven(),
                hub.server.worker_bootstrap_in_flight(),
                hub.server.unresolved_stopped_workers().count(),
                hub.server.workers_to_spawn()
            ),
            (false, true, 1, 0),
            "delivered SIGKILL must leave the bootstrap and restart gates in place"
        );

        let (client, mut peer) = register_observable_client(&mut hub);
        let (server, session) = hub.get_client_mut(&client).unwrap();
        server.handle_client_request(
            session,
            RequestType::SetMetricDetail(Default::default()).into(),
        );
        flush_client_responses(&mut hub, client, &mut peer);
        let response = peer.read_message().unwrap();
        assert_eq!(response.status(), ResponseStatus::Failure, "{response:?}");
        assert!(response.message.contains("unconfirmed"), "{response:?}");

        let mut byte = [0_u8; 1];
        for stream in [
            &mut worker.scm_peer as &mut dyn Read,
            &mut worker.channel_peer.sock,
        ] {
            assert_eq!(
                stream.read(&mut byte).unwrap_err().kind(),
                ErrorKind::WouldBlock
            );
        }
        hub.fail_in_flight_requests_of_worker(0);
        hub.finish_ready_tasks(Instant::now());
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(
            hub.server.workers.contains_key(&worker.token),
            "exit still pending after the route retires"
        );

        worker
            .child
            .0
            .kill()
            .expect("terminate the stand-in worker");
        let deadline = Instant::now() + Duration::from_secs(3);
        while hub.server.observe_unconfirmed_stopped_workers() {
            assert!(
                Instant::now() < deadline,
                "the supervisor must reap the child"
            );
            std::thread::yield_now();
        }
        assert!(hub.server.workers[&worker.token].exit_is_confirmed());
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(!hub.server.workers.contains_key(&worker.token));
        assert!(!hub.server.worker_bootstrap_in_flight());
        assert_eq!(hub.server.workers_to_spawn(), 1);
        wait_for_eof(&mut worker.channel_peer.sock, "worker channel").unwrap();
        wait_for_eof(&mut worker.scm_peer, "worker SCM").unwrap();
    }

    #[cfg(target_os = "linux")]
    fn assert_failed_scm_setup_shutdown(via_sigterm: bool) {
        use sozu_command_lib::proto::command::HardStop;

        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 1;
        let (mut source_peer, _source_scm) =
            register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        // The waitable stand-in stays alive without reading either socket.
        let mut replacement = register_waitable_worker(&mut hub, 8);
        let token = replacement.token;
        let pid = Pid::from_raw(replacement.pid as pid_t);
        let scm_fd = hub.server.workers[&token].scm_fd().expect("registered SCM");
        let scm_token = hub.server.next_session_token();
        hub.server
            .poll
            .registry()
            .register(&mut SourceFd(&scm_fd), scm_token, Interest::WRITABLE)
            .expect("pre-register SCM to make forwarding setup fail with EEXIST");
        DENIED_WORKER_KILL.with(|denied| denied.set(Some(pid.as_raw())));
        let error = hub
            .server
            .start_worker_initialization(
                token,
                Some((OwnedListeners(Listeners::default()), 7, "failed-setup")),
                Box::new(WorkerReadinessTask::new(8)),
            )
            .expect_err("SCM forwarding setup must fail");
        assert!(matches!(
            error,
            ServerError::RegisterChannel(error) if error.kind() == ErrorKind::AlreadyExists
        ));
        wait_for_eof(&mut replacement.scm_peer, "failed replacement SCM stream")
            .expect("the supervisor ended SCM forwarding");
        assert_eq!(hub.server.workers[&token].run_state, RunState::Stopped);
        assert!(!hub.server.workers[&token].process_stop_proven);
        assert!(Server::command_channel_open(&hub.server.workers[&token]));

        let (client_token, mut peer) = register_observable_client(&mut hub);
        if via_sigterm {
            let (mut sender, receiver) = UnixStream::pair().expect("SIGTERM self-pipe");
            hub.sigterm_receiver = Some(receiver);
            sender
                .write_all(&[1])
                .expect("queue the first SIGTERM byte");
            hub.on_sigterm();
        } else {
            let (server, client) = hub.get_client_mut(&client_token).expect("stop client");
            server.handle_client_request(client, RequestType::SoftStop(SoftStop {}).into());
            flush_client_responses(&mut hub, client_token, &mut peer);
            assert_eq!(
                peer.read_message().expect("progress").status(),
                ResponseStatus::Processing
            );
        }
        let source_stop = next_listener_handoff_order(&mut hub, &mut source_peer);
        assert!(matches!(
            source_stop.content.request_type,
            Some(RequestType::SoftStop(_))
        ));
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(2));
        assert_eq!(hub.server.run_state, ServerState::WorkersStopping);
        assert!(
            hub.server.pending_stop.is_some(),
            "the serving worker can drain past worker_timeout"
        );
        assert!(
            hub.server.in_flight.contains_key(&source_stop.id),
            "the serving worker still owes its soft stop acknowledgement"
        );
        flush_client_responses(&mut hub, client_token, &mut peer);
        assert!(
            peer.read_message().is_err(),
            "the serving worker is still draining"
        );

        hub.handle_worker_response(7, status_answer(&source_stop.id, ResponseStatus::Ok));
        let deadline = Instant::now() + Duration::from_secs(3);
        hub.finish_ready_tasks(Instant::now());
        while hub.server.pending_stop.is_some() {
            let now = Instant::now();
            assert!(
                now < deadline,
                "the stop did not settle after the serving worker drained"
            );
            let delay = hub.next_poll_timeout(now).expect("the retained pre-bootstrap child must have a bounded exit check after the serving worker drains");
            std::thread::sleep(delay.max(Duration::from_millis(1)));
            hub.finish_ready_tasks(Instant::now());
        }
        flush_client_responses(&mut hub, client_token, &mut peer);
        if !via_sigterm {
            let failure = peer.read_message().expect("terminal shutdown failure");
            assert_eq!(failure.status(), ResponseStatus::Failure);
            assert!(
                failure
                    .message
                    .contains("exit of replacement worker(s) [8]"),
                "{failure:?}"
            );
        }
        assert!(
            peer.read_message().is_err(),
            "only the CLI stop owns a reply"
        );
        assert_eq!(hub.server.run_state, ServerState::WorkersStopping);
        hub.collect_unreferenced_restored_stopped_workers();
        assert_eq!(hub.server.listener_handoff_replacements[&7].worker_id, 8);
        assert_eq!(hub.server.workers[&token].pid, pid.as_raw());
        assert_eq!(
            waitpid(pid, Some(WaitPidFlag::WNOHANG)),
            Ok(WaitStatus::StillAlive)
        );
        assert!(hub.server.in_flight.is_empty());
        assert!(drain_worker_requests(&mut hub.server, &mut replacement.channel_peer).is_empty());

        DENIED_WORKER_KILL.with(|denied| assert_eq!(denied.take(), Some(pid.as_raw())));
        let (server, client) = hub.get_client_mut(&client_token).expect("retry client");
        server.handle_client_request(client, RequestType::HardStop(HardStop {}).into());
        flush_client_responses(&mut hub, client_token, &mut peer);
        assert_eq!(
            peer.read_message().expect("retry progress").status(),
            ResponseStatus::Processing
        );
        let source_stop = next_listener_handoff_order(&mut hub, &mut source_peer);
        assert!(matches!(
            source_stop.content.request_type,
            Some(RequestType::HardStop(_))
        ));
        hub.handle_worker_response(7, status_answer(&source_stop.id, ResponseStatus::Ok));
        assert_eq!(
            next_stop_response(&mut hub, client_token, &mut peer).status(),
            ResponseStatus::Ok
        );
        assert_eq!(hub.server.run_state, ServerState::Stopping);
        assert!(hub.server.listener_handoff_replacements.is_empty());
        assert_eq!(hub.server.workers[&token].pid, 0);
        assert_eq!(waitpid(pid, Some(WaitPidFlag::WNOHANG)), Err(Errno::ECHILD));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reversible_setup_failure_shutdown_soft_stop_reports_unconfirmed_exit() {
        assert_failed_scm_setup_shutdown(false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reversible_setup_failure_shutdown_first_sigterm_logs_unconfirmed_exit() {
        use sozu_command_lib::logging::{LOGGER, Logger};

        let log = tempfile::NamedTempFile::new().expect("test log");
        Logger::init(
            "SIGTERM-TEST".to_owned(),
            "error",
            &format!("file://{}", log.path().display()),
            false,
            None,
            None,
            None,
        )
        .expect("capture shutdown logs");
        assert_failed_scm_setup_shutdown(true);
        LOGGER.with(|logger| logger.borrow_mut().flush());
        let messages = std::fs::read_to_string(log.path()).expect("read shutdown logs");
        assert!(
            messages.contains("exit of replacement worker(s) [8]"),
            "{messages}"
        );
    }

    fn assert_unconfirmed_stopped_worker_holds_its_slot(inherited: bool) {
        let mut hub = create_test_hub();
        hub.server.config.worker_automatic_restart = true;
        hub.server.config.worker_count = 1;
        hub.server.config.worker_timeout = 1;
        let worker_id = 7;
        let (_worker_peer, scm) =
            register_ready_test_worker(&mut hub.server, worker_id, 4096, 65536);
        let token = hub.server.get_active_worker_by_id(worker_id).unwrap().token;
        let _scm_fd = scm.into_raw_fd();
        if inherited {
            hub.server.workers.get_mut(&token).unwrap().pid = 4242;
            hub.restored_worker_tokens.insert(token);
        }

        let termination = hub.server.close_worker_with(&token, |_| {
            assert!(
                !inherited,
                "the inherited worker's PID must not be signalled"
            );
            Err(Errno::EPERM)
        });
        assert!(!termination.is_proven());
        assert_eq!(
            worker_state(&hub.server, worker_id),
            Some(RunState::Stopped)
        );
        let spawn_before_sweep = hub.server.workers_to_spawn();
        hub.collect_unreferenced_restored_stopped_workers();
        let session_retained = hub.server.workers.contains_key(&token);
        let spawn_after_sweep = hub.server.workers_to_spawn();

        let (client_token, mut peer) = register_observable_client(&mut hub);
        begin_stop(&mut hub.server, Some(client_token), true);
        let terminal = next_stop_response(&mut hub, client_token, &mut peer);
        if let Some(worker) = hub.server.workers.remove(&token) {
            worker.close_descriptors().unwrap();
        }
        assert_eq!(
            (
                session_retained,
                spawn_before_sweep,
                spawn_after_sweep,
                terminal.status(),
                hub.server.run_state,
            ),
            (
                true,
                0,
                0,
                ResponseStatus::Failure,
                ServerState::WorkersStopping
            ),
            "an unconfirmed worker must retain its session and slot, and prevent a successful stop: {terminal:?}"
        );
        assert!(terminal.message.contains("exit"), "{terminal:?}");
        assert!(
            terminal.message.contains(&worker_id.to_string()),
            "{terminal:?}"
        );
    }

    #[test]
    fn unconfirmed_stopped_worker_inherited_session_holds_its_slot() {
        assert_unconfirmed_stopped_worker_holds_its_slot(true);
    }

    #[test]
    fn unconfirmed_stopped_worker_owned_session_holds_its_slot() {
        assert_unconfirmed_stopped_worker_holds_its_slot(false);
    }

    #[test]
    fn unconfirmed_stopped_worker_refuses_fleet_changes() {
        let mut hub = create_test_hub();
        let (token, _worker_peer) = restored_shutdown_source(&mut hub);
        assert!(!hub.server.close_worker(&token).is_proven());
        hub.collect_unreferenced_restored_stopped_workers();

        let (client_token, mut peer) = register_observable_client(&mut hub);
        assert!(matches!(
            hub.generate_upgrade_data(client_token),
            Err(HubError::InvalidUpgradeSnapshot(reason)) if reason.contains("unconfirmed")
        ));
        let (server, client) = hub.get_client_mut(&client_token).expect("client");
        server.handle_client_request(client, RequestType::SetMaxConnectionsPerIp(37).into());
        flush_client_responses(&mut hub, client_token, &mut peer);
        let response = peer.read_message().expect("fleet change refusal");
        assert_eq!(response.status(), ResponseStatus::Failure, "{response:?}");
        assert!(response.message.contains("unconfirmed"), "{response:?}");
        assert!(hub.server.queued_tasks.is_empty());

        let (server, client) = hub.get_client_mut(&client_token).expect("client");
        server.handle_client_request(client, RequestType::ListWorkers(Default::default()).into());
        flush_client_responses(&mut hub, client_token, &mut peer);
        assert_eq!(peer.read_message().unwrap().status(), ResponseStatus::Ok);
        hub.server
            .workers
            .remove(&token)
            .unwrap()
            .close_descriptors()
            .unwrap();
    }

    fn assert_stop_reply_before_eof(
        peer: &mut Channel<Request, Response>,
        expected: &[ResponseStatus],
    ) {
        peer.handle_events(Ready::READABLE);
        let _ = peer.readable();
        let replies = crate::command::sessions::extract_messages(peer);
        assert_eq!(
            replies.iter().map(Response::status).collect::<Vec<_>>(),
            expected,
            "unexpected terminal replies before EOF: {replies:?}"
        );
        wait_for_eof(&mut peer.sock, "stop client").expect("the main should close the stop client");
    }

    fn dispatch_wire_stop(hub: &mut CommandHub, token: Token, ready: Ready) {
        let (server, client) = hub.get_client_mut(&token).expect("stop client");
        client.update_readiness(ready);
        let result = client.ready();
        let ClientResult::NewRequest(request) = result else {
            panic!("expected a wire stop request, got {result:?}");
        };
        server.handle_client_request(client, request);
    }

    #[test]
    fn shutdown_lifecycle_coalesced_stops_flush_on_one_client() {
        let mut hub = create_test_hub();
        let (mut worker, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        // The ceiling fits one terminal frame. Two together overflow it.
        // Give the reading peer room for both frames in a single read.
        let (token, limited_peer) = register_observable_client_with_limit(&mut hub, 96);
        let mut peer = Channel::<Request, Response>::new(limited_peer.sock, 4096, 65536);
        for _ in 0..2 {
            peer.write_message(&RequestType::SoftStop(SoftStop {}).into())
                .expect("buffer stop request");
        }
        peer.handle_events(Ready::WRITABLE);
        peer.run().expect("send both requests in one write");
        dispatch_wire_stop(&mut hub, token, Ready::READABLE);
        dispatch_wire_stop(&mut hub, token, Ready::EMPTY);
        flush_client_responses(&mut hub, token, &mut peer);
        for _ in 0..2 {
            assert_eq!(
                peer.read_message().expect("progress").status(),
                ResponseStatus::Processing
            );
        }
        assert!(peer.read_message().is_err(), "worker is still draining");
        let stop = next_listener_handoff_order(&mut hub, &mut worker);
        assert!(matches!(
            stop.content.request_type,
            Some(RequestType::SoftStop(_))
        ));
        hub.handle_worker_response(7, status_answer(&stop.id, ResponseStatus::Ok));
        assert!(!hub.run());
        assert_stop_reply_before_eof(&mut peer, &[ResponseStatus::Ok, ResponseStatus::Ok]);
    }

    #[test]
    fn regression_stop_followup_escalation_preserves_the_soft_failure() {
        use sozu_command_lib::proto::command::HardStop;

        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 30;
        let failed_worker = register_dying_worker(&mut hub);
        let (mut draining_worker, _scm) =
            register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let mut soft = submit_stop(&mut hub, RequestType::SoftStop(SoftStop {}));
        let order = next_listener_handoff_order(&mut hub, &mut draining_worker);
        assert!(matches!(
            order.content.request_type,
            Some(RequestType::SoftStop(_))
        ));
        hub.finish_ready_tasks(Instant::now());
        hub.on_worker_channel_closed(&failed_worker.token, 0);
        observe_owned_exit(&mut hub, failed_worker.token);
        assert!(hub.server.in_flight.contains_key(&order.id));

        let mut hard = submit_stop(&mut hub, RequestType::HardStop(HardStop {}));
        let hard_order = next_listener_handoff_order(&mut hub, &mut draining_worker);
        assert!(matches!(
            hard_order.content.request_type,
            Some(RequestType::HardStop(_))
        ));
        hub.finish_ready_tasks(Instant::now());
        assert!(!hub.server.in_flight.contains_key(&order.id));
        assert!(hub.server.in_flight.contains_key(&hard_order.id));
        hub.collect_unreferenced_restored_stopped_workers();

        hub.handle_worker_response(7, status_answer(&hard_order.id, ResponseStatus::Ok));
        assert!(!hub.run());
        assert_stop_reply_before_eof(&mut soft, &[ResponseStatus::Failure]);
        assert_stop_reply_before_eof(&mut hard, &[ResponseStatus::Failure]);
    }

    #[test]
    fn regression_stop_followup_forced_exit_replies_fit_a_small_channel() {
        let mut hub = create_test_hub();
        let worker_id = WorkerId::MAX;
        let worker = register_waitable_worker(&mut hub, worker_id);
        let (token, limited_peer) = register_observable_client_with_limit(&mut hub, 96);
        let mut peer = Channel::<Request, Response>::new(limited_peer.sock, 4096, 65536);
        for _ in 0..2 {
            peer.write_message(&RequestType::SoftStop(SoftStop {}).into())
                .expect("buffer stop request");
        }
        peer.handle_events(Ready::WRITABLE);
        peer.run().expect("send both requests in one write");
        dispatch_wire_stop(&mut hub, token, Ready::READABLE);
        dispatch_wire_stop(&mut hub, token, Ready::EMPTY);
        flush_client_responses(&mut hub, token, &mut peer);
        for _ in 0..2 {
            assert_eq!(
                peer.read_message().expect("progress").status(),
                ResponseStatus::Processing
            );
        }
        assert!(peer.read_message().is_err(), "worker still owes a reply");
        assert_eq!(hub.server.in_flight.len(), 1);
        hub.on_worker_channel_closed(&worker.token, worker_id);
        observe_owned_exit(&mut hub, worker.token);
        assert!(hub.server.workers[&worker.token].exit_was_killed);

        assert!(!hub.run());
        assert_stop_reply_before_eof(
            &mut peer,
            &[ResponseStatus::Failure, ResponseStatus::Failure],
        );
    }

    #[test]
    fn shutdown_lifecycle_backpressured_failure_preserves_same_client_retry_replies() {
        use prost::Message;
        use sozu_command_lib::{channel::delimiter_size, proto::command::HardStop};

        const LIMIT: u64 = 256;
        let mut hub = create_test_hub();
        let mut replacement = retained_shutdown_child(&mut hub);
        hub.fail_in_flight_requests_of_worker(0);
        let (token, limited_peer) = register_observable_client_with_limit(&mut hub, LIMIT);
        let mut peer = Channel::<Request, Response>::new(limited_peer.sock, 4096, 65536);

        for _ in 0..2 {
            peer.write_message(&RequestType::SoftStop(SoftStop {}).into())
                .expect("buffer soft stop");
            peer.handle_events(Ready::WRITABLE);
            peer.run().expect("send soft stop");
            dispatch_wire_stop(&mut hub, token, Ready::READABLE);
            flush_client_responses(&mut hub, token, &mut peer);
            assert_eq!(
                peer.read_message().expect("soft stop progress").status(),
                ResponseStatus::Processing
            );
        }
        let order = next_listener_handoff_order(&mut hub, &mut replacement.channel_peer);
        assert!(matches!(
            order.content.request_type,
            Some(RequestType::SoftStop(_))
        ));

        let (padding, filler) = {
            let client = hub.clients.get_mut(&token).expect("stop client");
            let chunk = [0_u8; 4096];
            let mut padding = 0;
            loop {
                match std::io::Write::write(&mut client.channel.sock, &chunk) {
                    Ok(0) => panic!("zero-byte write while filling the client socket"),
                    Ok(written) => padding += written,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => panic!("could not fill the client socket: {error}"),
                }
            }
            assert!(padding > 0);
            let mut filler = Response {
                status: ResponseStatus::Processing.into(),
                message: "f".repeat(LIMIT as usize),
                content: None,
            };
            let excess = filler.encoded_len() + delimiter_size() - LIMIT as usize;
            filler.message.truncate(filler.message.len() - excess);
            assert_eq!(filler.encoded_len() + delimiter_size(), LIMIT as usize);
            client
                .channel
                .write_message(&filler)
                .expect("fill the output buffer");
            client.update_readiness(Ready::WRITABLE);
            assert!(matches!(client.ready(), ClientResult::NothingToDo));
            assert_eq!(client.channel.back_buf.available_data(), LIMIT as usize);
            assert!(!client.channel.readiness.is_writable());
            (padding, filler)
        };

        hub.handle_worker_response(0, status_answer(&order.id, ResponseStatus::Ok));
        let deadline = Instant::now() + Duration::from_secs(3);
        while hub.server.pending_stop.is_some() {
            let now = Instant::now();
            assert!(now < deadline, "the failed stop must settle");
            hub.finish_ready_tasks(now);
            if let Some(delay) = hub.next_poll_timeout(now) {
                std::thread::sleep(delay);
            }
        }
        assert_eq!(hub.server.run_state, ServerState::WorkersStopping);
        assert!(hub.server.listener_handoff_replacements.contains_key(&7));

        peer.write_message(&RequestType::HardStop(HardStop {}).into())
            .expect("buffer hard stop retry");
        peer.handle_events(Ready::WRITABLE);
        peer.run().expect("send hard stop retry");
        dispatch_wire_stop(&mut hub, token, Ready::READABLE);
        assert!(
            matches!(
                hub.clients.get_mut(&token).expect("stop client").ready(),
                ClientResult::NothingToDo
            ),
            "the blocked client must stay open after the retry"
        );

        // Discard the raw padding, then let the real client event loop flush
        // every framed response through the same connection.
        peer.sock
            .read_exact(&mut vec![0; padding])
            .expect("drain socket padding");
        let order = next_listener_handoff_order(&mut hub, &mut replacement.channel_peer);
        assert!(matches!(
            order.content.request_type,
            Some(RequestType::HardStop(_))
        ));
        hub.handle_worker_response(0, status_answer(&order.id, ResponseStatus::Ok));
        replacement.child.0.kill().expect("end the retained child");
        assert!(!hub.run());
        peer.handle_events(Ready::READABLE);
        let replies = crate::command::sessions::extract_messages(&mut peer);
        assert_eq!(replies[0], filler);
        assert_eq!(
            replies.iter().map(Response::status).collect::<Vec<_>>(),
            [
                ResponseStatus::Processing,
                ResponseStatus::Failure,
                ResponseStatus::Failure,
                ResponseStatus::Processing,
                ResponseStatus::Ok,
            ],
            "{replies:?}"
        );
        assert_eq!(replies[1], replies[2]);
        assert!(replies[1].message.contains("confirm exit"), "{replies:?}");
        assert!(replies[3].message.contains("hard stop"), "{replies:?}");
        wait_for_eof(&mut peer.sock, "retried stop client").expect("stop client must close");
    }

    #[test]
    fn shutdown_lifecycle_reaped_replacement_answers_both_stops_before_eof() {
        use sozu_command_lib::proto::command::HardStop;

        let mut hub = create_test_hub();
        let mut replacement = retained_shutdown_child(&mut hub);
        hub.fail_in_flight_requests_of_worker(0);
        let mut hard = submit_stop(&mut hub, RequestType::HardStop(HardStop {}));
        let order = next_listener_handoff_order(&mut hub, &mut replacement.channel_peer);
        assert!(matches!(
            order.content.request_type,
            Some(RequestType::HardStop(_))
        ));
        let mut soft = submit_stop(&mut hub, RequestType::SoftStop(SoftStop {}));

        hub.handle_worker_response(0, status_answer(&order.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(hub.server.run_state, ServerState::WorkersStopping);
        assert!(hub.server.listener_handoff_replacements.contains_key(&7));
        // Leave the command peer open to postpone EOF dispatch until after
        // the main can observe the child's exit. No SoftStop ACK is delivered.
        replacement.child.0.kill().expect("end the stand-in worker");
        assert!(!hub.run());
        assert_stop_reply_before_eof(&mut hard, &[ResponseStatus::Ok]);
        assert_stop_reply_before_eof(&mut soft, &[ResponseStatus::Ok]);
        assert_eq!(
            waitpid(
                Pid::from_raw(replacement.pid as pid_t),
                Some(WaitPidFlag::WNOHANG)
            ),
            Err(Errno::ECHILD)
        );
        assert!(hub.server.listener_handoff_replacements.is_empty());
        assert!(
            hub.server.in_flight.is_empty(),
            "shutdown routes must be retired"
        );
    }

    fn assert_soft_stop_receives_hard_timeout(via_sigterm: bool) {
        use sozu_command_lib::proto::command::HardStop;

        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 1;
        let (_worker, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let mut soft = submit_stop(&mut hub, RequestType::SoftStop(SoftStop {}));
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(hub.server.run_state, ServerState::WorkersStopping);

        let mut hard = if via_sigterm {
            let (mut sender, receiver) = UnixStream::pair().expect("SIGTERM self-pipe");
            hub.sigterm_receiver = Some(receiver);
            sender.write_all(&[1]).expect("queue SIGTERM byte");
            hub.on_sigterm();
            None
        } else {
            Some(submit_stop(&mut hub, RequestType::HardStop(HardStop {})))
        };
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(1));
        assert_eq!(hub.server.run_state, ServerState::Stopping);
        assert!(!hub.run());
        if let Some(peer) = &mut hard {
            assert_stop_reply_before_eof(peer, &[ResponseStatus::Failure]);
        }
        assert_stop_reply_before_eof(&mut soft, &[ResponseStatus::Failure]);
        assert!(
            hub.server.in_flight.is_empty(),
            "shutdown routes must be retired"
        );
    }

    #[test]
    fn shutdown_lifecycle_hard_deadline_answers_the_earlier_soft_request() {
        assert_soft_stop_receives_hard_timeout(false);
    }

    #[test]
    fn shutdown_lifecycle_sigterm_deadline_answers_the_earlier_soft_request() {
        assert_soft_stop_receives_hard_timeout(true);
    }

    #[test]
    fn reversible_ops_soft_stop_drains_retained_child_before_main_can_exit() {
        let mut hub = create_test_hub();
        let mut replacement = retained_shutdown_child(&mut hub);
        hub.fail_in_flight_requests_of_worker(0);
        let (client_token, mut peer) = register_observable_client(&mut hub);
        let (server, client) = hub.get_client_mut(&client_token).expect("client");
        server.handle_client_request(client, RequestType::SoftStop(SoftStop {}).into());
        hub.finish_ready_tasks(Instant::now());
        flush_client_responses(&mut hub, client_token, &mut peer);
        assert_eq!(
            peer.read_message().expect("progress").status(),
            ResponseStatus::Processing
        );
        let early_reply = peer.read_message();
        assert!(
            early_reply.is_err(),
            "shutdown already sent a terminal response with only a retained child still alive: {early_reply:?}"
        );
        assert_eq!(hub.server.run_state, ServerState::WorkersStopping);
        assert!(!hub.server.workers[&replacement.token].process_stop_proven);
        assert!(
            replacement
                .child
                .0
                .try_wait()
                .expect("the child is waitable")
                .is_none()
        );
        hub.collect_unreferenced_restored_stopped_workers();
        assert_eq!(worker_state(&hub.server, 7), None, "the source is gone");
        let order = next_listener_handoff_order(&mut hub, &mut replacement.channel_peer);
        assert!(matches!(
            order.content.request_type,
            Some(RequestType::SoftStop(_))
        ));

        hub.handle_worker_response(0, status_answer(&order.id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());
        flush_client_responses(&mut hub, client_token, &mut peer);
        assert!(peer.read_message().is_err(), "a stop ACK is insufficient");
        assert_eq!(hub.server.run_state, ServerState::WorkersStopping);
        assert!(
            replacement
                .child
                .0
                .try_wait()
                .expect("the child is waitable")
                .is_none()
        );

        replacement.child.0.kill().expect("end the stand-in drain");
        assert_eq!(
            next_stop_response(&mut hub, client_token, &mut peer).status(),
            ResponseStatus::Ok
        );
        assert_eq!(hub.server.run_state, ServerState::Stopping);
        assert_eq!(
            waitpid(
                Pid::from_raw(replacement.pid as pid_t),
                Some(WaitPidFlag::WNOHANG)
            ),
            Err(Errno::ECHILD),
            "the supervisor has reaped the child before completing shutdown"
        );
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(!hub.server.workers.contains_key(&replacement.token));
    }

    #[test]
    fn reversible_ops_shutdown_keeps_child_ownership_after_command_eof() {
        use sozu_command_lib::proto::command::HardStop;

        let mut hub = create_test_hub();
        let mut replacement = retained_shutdown_child(&mut hub);
        let (client_token, mut peer) = register_observable_client(&mut hub);
        let (server, client) = hub.get_client_mut(&client_token).expect("client");
        server.handle_client_request(client, RequestType::SoftStop(SoftStop {}).into());
        drop(replacement.channel_peer);
        let worker = hub
            .server
            .workers
            .get_mut(&replacement.token)
            .expect("replacement");
        // A child forked by another test can retain the peer descriptor until exec.
        wait_for_eof(&mut worker.channel.sock, "worker command channel").expect("real command EOF");
        worker.update_readiness(Ready::READABLE);
        assert!(
            matches!(worker.ready(), WorkerResult::CloseSession),
            "worker session must close after command EOF"
        );
        hub.on_worker_channel_closed(&replacement.token, 0);
        flush_client_responses(&mut hub, client_token, &mut peer);
        assert_eq!(
            peer.read_message().expect("progress").status(),
            ResponseStatus::Processing
        );

        let failure = next_stop_response(&mut hub, client_token, &mut peer);
        assert_eq!(failure.status(), ResponseStatus::Failure, "{failure:?}");
        assert!(failure.message.contains("exit"), "{failure:?}");
        assert_eq!(hub.server.run_state, ServerState::WorkersStopping);
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(hub.server.workers.contains_key(&replacement.token));
        assert!(
            replacement
                .child
                .0
                .try_wait()
                .expect("the child is waitable")
                .is_none()
        );

        let (server, client) = hub.get_client_mut(&client_token).expect("client");
        server.handle_client_request(client, RequestType::HardStop(HardStop {}).into());
        flush_client_responses(&mut hub, client_token, &mut peer);
        assert_eq!(
            peer.read_message().expect("progress").status(),
            ResponseStatus::Processing
        );
        assert_eq!(
            next_stop_response(&mut hub, client_token, &mut peer).status(),
            ResponseStatus::Ok
        );
        assert_eq!(hub.server.run_state, ServerState::Stopping);
        assert_eq!(
            waitpid(
                Pid::from_raw(replacement.pid as pid_t),
                Some(WaitPidFlag::WNOHANG)
            ),
            Err(Errno::ECHILD)
        );
    }

    #[test]
    fn reversible_ops_ordinary_hard_stop_timeout_has_one_terminal_reply() {
        use sozu_command_lib::proto::command::HardStop;

        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 1;
        let (_worker_peer, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let (token, mut peer) = register_observable_client(&mut hub);
        let (server, client) = hub.get_client_mut(&token).expect("client");
        server.handle_client_request(client, RequestType::HardStop(HardStop {}).into());
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(hub.server.run_state, ServerState::WorkersStopping);
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(1));
        flush_client_responses(&mut hub, token, &mut peer);
        let responses = crate::command::sessions::extract_messages(&mut peer);
        assert_eq!(
            responses
                .iter()
                .map(|reply| reply.status())
                .collect::<Vec<_>>(),
            [ResponseStatus::Processing, ResponseStatus::Failure],
            "{responses:?}"
        );
        assert_eq!(hub.server.run_state, ServerState::Stopping);
    }

    /// `sozu shutdown` prints the last of these messages: whether every worker stopped as
    /// it was told to. A client that asks once it is over is told that it is.
    ///
    /// TO SEE THIS RED: in `StopTask::on_finish` (`crates/bin/src/command/requests.rs`),
    /// swap two of the three messages.
    #[test]
    fn a_stop_says_which_one_it_is_and_how_it_ended() {
        use sozu_command_lib::proto::command::HardStop;

        const CLOSED: &str =
            "Successfully closed 1 workers, 0 errors, stopping the main process...";
        let soft = || RequestType::SoftStop(SoftStop {});
        let hard = || RequestType::HardStop(HardStop {});
        let cases = [
            (
                soft(),
                Some(ResponseStatus::Ok),
                "Performing soft stop...",
                (ResponseStatus::Ok, CLOSED),
            ),
            (
                hard(),
                Some(ResponseStatus::Ok),
                "Performing hard stop...",
                (ResponseStatus::Ok, CLOSED),
            ),
            (
                soft(),
                Some(ResponseStatus::Failure),
                "Performing soft stop...",
                (
                    ResponseStatus::Failure,
                    "Worker stops: 0 acknowledged, 1 failed. The main is stopping.",
                ),
            ),
            (
                hard(),
                None,
                "Performing hard stop...",
                (
                    ResponseStatus::Failure,
                    "Hard stop timed out (0 acknowledged, 0 failed). The main is stopping.",
                ),
            ),
        ];
        for (order, answer, progress, end) in cases {
            let mut hub = create_test_hub();
            hub.server.config.worker_timeout = 1;
            let (mut worker, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
            let (token, mut peer) = register_observable_client(&mut hub);
            let (server, client) = hub.get_client_mut(&token).expect("client");
            server.handle_client_request(client, order.into());
            if let Some(status) = answer {
                let stop = next_listener_handoff_order(&mut hub, &mut worker);
                hub.handle_worker_response(7, status_answer(&stop.id, status));
            }
            hub.finish_ready_tasks(Instant::now() + Duration::from_secs(1));
            assert_eq!(hub.server.run_state, ServerState::Stopping);
            let (server, client) = hub.get_client_mut(&token).expect("client");
            server.handle_client_request(client, soft().into());

            flush_client_responses(&mut hub, token, &mut peer);
            let replies = crate::command::sessions::extract_messages(&mut peer);
            let replies: Vec<_> = replies
                .iter()
                .map(|reply| (reply.status(), reply.message.as_str()))
                .collect();
            let late = (ResponseStatus::Ok, "The main process is already stopping");
            assert_eq!(replies, [(ResponseStatus::Processing, progress), end, late]);
        }
    }

    #[test]
    fn reversible_shutdown_severs_an_unanswered_ordinary_channel_at_the_hard_deadline() {
        use sozu_command_lib::proto::command::HardStop;

        let mut hub = create_test_hub();
        let mut replacement = retained_shutdown_child(&mut hub);
        // Model a delivered kill whose process exit has not happened yet.
        // The replacement's command channel has also closed.
        hub.on_worker_channel_closed(&replacement.token, 0);
        hub.server
            .workers
            .get_mut(&replacement.token)
            .unwrap()
            .kill_requested = true;
        hub.fail_in_flight_requests_of_worker(0);
        hub.finish_ready_tasks(Instant::now());
        hub.collect_unreferenced_restored_stopped_workers();
        assert_eq!(
            worker_state(&hub.server, 7),
            None,
            "source already collected"
        );

        let (mut ordinary, _scm) = register_ready_test_worker(&mut hub.server, 9, 4096, 65536);
        let (token, mut peer) = register_observable_client(&mut hub);
        let (server, client) = hub.get_client_mut(&token).expect("client");
        server.handle_client_request(client, RequestType::HardStop(HardStop {}).into());
        let order = next_listener_handoff_order(&mut hub, &mut ordinary);
        assert!(matches!(
            order.content.request_type,
            Some(RequestType::HardStop(_))
        ));
        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(1));
        assert_eq!(hub.server.run_state, ServerState::WorkersStopping);
        wait_for_eof(&mut ordinary.sock, "unanswered ordinary worker")
            .expect("ordinary deadline must still sever the command link");
        flush_client_responses(&mut hub, token, &mut peer);
        assert_eq!(
            peer.read_message().expect("progress").status(),
            ResponseStatus::Processing
        );
        assert!(peer.read_message().is_err());
        assert!(
            replacement
                .child
                .0
                .try_wait()
                .expect("child is waitable")
                .is_none()
        );

        replacement.child.0.kill().expect("end the stand-in worker");
        assert_eq!(
            next_stop_response(&mut hub, token, &mut peer).status(),
            ResponseStatus::Failure
        );
        assert_eq!(hub.server.run_state, ServerState::Stopping);
    }

    #[test]
    fn reversible_upgrade_retry_fences_the_replacement_after_a_signal_error() {
        use sozu_command_lib::proto::command::{ActivateListener, ListenerType};

        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 5;
        let (mut old_peer, _old_scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let (client_token, _client_peer) = register_observable_client(&mut hub);
        let (mutation_client, mut mutation_peer) = register_observable_client(&mut hub);
        let mut replacement = register_dying_worker(&mut hub);
        hub.server.bootstrapping_workers.insert(0);
        hub.server.listener_handoff_replacements.insert(
            7,
            ListenerHandoffReplacement {
                worker_id: 0,
                transfer_id: Some("retry-fence".to_owned()),
                activation_requested: false,
            },
        );
        assert_eq!(
            hub.server.close_worker_with(&replacement.token, |pid| {
                assert_eq!(pid, replacement.pid as pid_t);
                Err(Errno::EPERM)
            }),
            WorkerTermination::Unconfirmed(Errno::EPERM)
        );
        assert!(
            replacement
                .child
                .0
                .try_wait()
                .expect("waitable child")
                .is_none()
        );
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(hub.server.workers.contains_key(&replacement.token));
        assert!(drain_worker_requests(&mut hub.server, &mut old_peer).is_empty());

        let address = add_active_http_listener(&mut hub, 10_000);
        let key = address.to_owned().into();
        hub.server
            .state
            .http_listeners
            .get_mut(&key)
            .unwrap()
            .active = false;
        let activate = RequestType::ActivateListener(ActivateListener {
            address,
            proxy: ListenerType::Http.into(),
            from_scm: false,
            interface: None,
        });
        let assert_activation_refused =
            |hub: &mut CommandHub, mutation_peer: &mut Channel<Request, Response>| {
                let (server, client) = hub.get_client_mut(&mutation_client).expect("client");
                server.handle_client_request(client, activate.to_owned().into());
                flush_client_responses(hub, mutation_client, mutation_peer);
                let response = mutation_peer
                    .read_message()
                    .expect("immediate busy response");
                assert_eq!(response.status, ResponseStatus::Failure as i32);
                assert!(
                    response.message.contains("listener handoff"),
                    "{response:?}"
                );
                assert!(!hub.server.state.http_listeners[&key].active);
                assert!(matches!(
                    hub.generate_upgrade_data(mutation_client),
                    Err(HubError::RestoreTask(
                        TaskSnapshotError::ListenerHandoffInFlight
                    ))
                ));
            };
        assert_eq!(hub.live_task_count(), 0, "only the rollback record remains");
        assert_activation_refused(&mut hub, &mut mutation_peer);

        // Reconcile the saved rollback via the normal operator command.
        let (server, client) = hub.get_client_mut(&client_token).expect("the client");
        server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(hub.server.workers.contains_key(&replacement.token));
        assert!(hub.server.worker_bootstrap_in_flight());
        let deadline = Instant::now() + Duration::from_secs(3);
        let resume_id = loop {
            hub.finish_ready_tasks(Instant::now());
            let requests = drain_worker_requests(&mut hub.server, &mut old_peer);
            if let [request] = requests.as_slice() {
                assert!(matches!(
                    &request.content.request_type,
                    Some(RequestType::ListenerHandoff(handoff))
                        if handoff.resume() && handoff.transfer_id == "retry-fence"
                ));
                assert_eq!(
                    hub.server.workers[&replacement.token].pid, 0,
                    "the supervisor must reap the exact child before ordering a resume"
                );
                hub.collect_unreferenced_restored_stopped_workers();
                assert!(!hub.server.workers.contains_key(&replacement.token));
                assert!(!hub.server.worker_bootstrap_in_flight());
                break request.id.to_owned();
            }
            assert!(
                requests.is_empty(),
                "unexpected source orders: {requests:?}"
            );
            assert!(
                Instant::now() < deadline,
                "the paused source never received its resume after retrying the fence"
            );
            hub.collect_unreferenced_restored_stopped_workers();
            let delay = hub
                .next_poll_timeout(Instant::now())
                .expect("the fence must schedule a deadline");
            std::thread::sleep(delay.max(Duration::from_millis(1)));
        };

        assert_activation_refused(&mut hub, &mut mutation_peer);
        assert!(drain_worker_requests(&mut hub.server, &mut old_peer).is_empty());
        hub.handle_worker_response(7, status_answer(&resume_id, ResponseStatus::Ok));
        hub.finish_ready_tasks(Instant::now());

        let (server, client) = hub.get_client_mut(&mutation_client).expect("client");
        server.handle_client_request(client, activate.to_owned().into());
        assert_eq!(
            next_listener_handoff_order(&mut hub, &mut old_peer)
                .content
                .request_type,
            Some(activate),
            "only the confirmed source resume releases the listener admission gate"
        );
        assert!(hub.server.state.http_listeners[&key].active);
    }

    #[test]
    fn reversible_recovery_survives_source_collection_and_fence_timeout() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 1;
        let (client_token, _client_peer) = register_observable_client(&mut hub);
        let source = register_waitable_worker(&mut hub, 7);
        let source_token = source.token;
        let mut replacement = register_dying_worker(&mut hub);
        hub.server
            .workers
            .get_mut(&replacement.token)
            .unwrap()
            .run_state = RunState::NotAnswering;
        start_unacknowledged_replacement_activation(
            &mut hub,
            client_token,
            (7, 0),
            &mut replacement.channel_peer,
        );

        // Model delivery of SIGKILL before process exit. The test controls
        // when the actual waitable child exits.
        assert_eq!(
            hub.server.close_worker_with(&replacement.token, |_| Ok(())),
            WorkerTermination::KillRequested
        );
        hub.fail_in_flight_requests_of_worker(0);
        hub.finish_ready_tasks(Instant::now());
        assert_eq!(hub.live_task_count(), 1);

        assert_eq!(
            hub.server.close_worker(&source_token),
            WorkerTermination::KillRequested
        );
        observe_owned_exit(&mut hub, source_token);
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(!hub.server.workers.contains_key(&source_token));

        let finish_fence = |hub: &mut CommandHub| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while let Some(delay) = hub.next_poll_timeout(Instant::now()) {
                assert!(
                    Instant::now() < deadline,
                    "fence task exceeded its deadline"
                );
                std::thread::sleep(delay.max(Duration::from_millis(1)));
                hub.finish_ready_tasks(Instant::now());
            }
            assert_eq!(hub.live_task_count(), 0);
        };
        finish_fence(&mut hub);
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(
            matches!(
                hub.generate_upgrade_data(client_token),
                Err(HubError::RestoreTask(
                    TaskSnapshotError::ListenerHandoffInFlight
                ))
            ),
            "the main upgrade barrier must survive source collection and fence timeout"
        );
        assert!(hub.server.listener_handoff_holds_listener_set());
        assert!(hub.server.workers.contains_key(&replacement.token));

        let (server, client) = hub.get_client_mut(&client_token).unwrap();
        server.handle_client_request(client, RequestType::UpgradeWorker(7).into());
        assert!(
            hub.server.worker_upgrade_in_flight(7),
            "the absent source ID must still retry its fence"
        );
        replacement
            .child
            .0
            .kill()
            .expect("terminate the stand-in replacement");
        finish_fence(&mut hub);
        assert_eq!(
            hub.server.workers[&replacement.token].pid, 0,
            "the exact child was reaped"
        );
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(!hub.server.workers.contains_key(&replacement.token));
        assert!(!hub.server.listener_handoff_holds_listener_set());
        hub.generate_upgrade_data(client_token)
            .expect("the confirmed exit releases the main upgrade barrier");
    }

    /// Linux process state letter of `pid` (`Z` is a zombie), `None` once the
    /// process no longer exists, that is once its parent reaped it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn process_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name is parenthesised and may hold spaces or
        // parentheses: the state is the first field after the last `) `.
        stat.rsplit_once(") ")?.1.chars().next()
    }

    /// The session of a worker that died is never removed, so
    /// every crash or `upgrade --worker` adds one more command channel and one
    /// more SCM socket to the main process for as long as it lives. After the
    /// worker's channel closed and the Hub swept, no session is left for it and
    /// both of its descriptors are closed.
    ///
    /// To SEE THIS RED: in `CommandHub::collect_stopped_worker_sessions`,
    /// also require `self.restored_worker_tokens.contains(token)`, so that only a
    /// session restored by a main upgrade is collected, as before the fix.
    /// The assertion then fails with "session removed: false", and neither
    /// descriptor reaches EOF.
    #[test]
    fn a_dead_worker_session_is_removed_and_both_its_descriptors_are_closed() {
        let mut hub = create_test_hub();
        let mut worker = register_dying_worker(&mut hub);
        assert!(
            hub.server.workers.contains_key(&worker.token),
            "the worker is registered before its channel closes"
        );

        // The worker dies: its command channel reports HUP.
        hub.on_worker_channel_closed(&worker.token, 0);
        // The Hub observes exit before its collection sweep.
        observe_owned_exit(&mut hub, worker.token);
        hub.collect_unreferenced_restored_stopped_workers();

        // A concurrent fork may retain CLOEXEC descriptors until its exec.
        // Observe both endpoint identities before asserting either result.
        let removed = !hub.server.workers.contains_key(&worker.token);
        let channel_eof = wait_for_eof(&mut worker.channel_peer.sock, "dead worker channel");
        let scm_eof = wait_for_eof(&mut worker.scm_peer, "dead worker SCM socket");
        assert!(
            removed && channel_eof.is_ok() && scm_eof.is_ok(),
            "session removed: {removed}; channel: {channel_eof:?}; SCM: {scm_eof:?}"
        );
    }

    /// No production code waits for a worker process, so every
    /// worker the main killed stays a zombie of the main until the main exits;
    /// a crash-looping worker under `worker_automatic_restart` adds one per
    /// restart and the zombies count against the process limit.
    ///
    /// The stand-in is observed through `/proc` and never waited on by the
    /// test before the assertion, which is what the fixtures' own
    /// `child.wait()` hides. The kill is asynchronous, so after the sweep the
    /// event loop runs right after the close, the test waits for the process
    /// to end, then gives the Hub's later sweeps a bounded time to reap it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_killed_worker_process_is_reaped_by_the_main() {
        let mut hub = create_test_hub();
        let worker = register_dying_worker(&mut hub);
        let before = process_state(worker.pid).expect("/proc must expose the stand-in worker");
        assert_ne!(
            before, 'Z',
            "the stand-in worker runs before its channel closes"
        );

        hub.on_worker_channel_closed(&worker.token, 0);
        // `CommandHub::turn` sweeps at the top of the iteration that follows
        // the close, usually before the `SIGKILL` has landed: a reaper that
        // looks only once, at that sweep, leaves the zombie behind.
        hub.collect_unreferenced_restored_stopped_workers();

        let ended_by = Instant::now() + Duration::from_secs(5);
        while process_state(worker.pid).is_some_and(|state| state != 'Z') {
            assert!(
                Instant::now() < ended_by,
                "close_worker's SIGKILL did not end the stand-in worker"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        observe_owned_exit(&mut hub, worker.token);
        hub.collect_unreferenced_restored_stopped_workers();
        assert_eq!(
            process_state(worker.pid),
            None,
            "the killed worker (pid {}) must be reaped by the main, not left a zombie",
            worker.pid
        );
        drop(worker.child);
    }

    /// A failed kill leaves the child, its descriptors and its slot tracked
    /// until the supervisor observes the child's exit.
    #[test]
    fn a_worker_whose_kill_failed_keeps_its_slot_until_reaped() {
        let mut hub = create_test_hub();
        hub.server.config.worker_automatic_restart = true;
        hub.server.config.worker_count = 1;
        let mut worker = register_dying_worker(&mut hub);

        let termination = hub
            .server
            .close_worker_with(&worker.token, |_| Err(Errno::EPERM));
        assert_eq!(termination, WorkerTermination::Unconfirmed(Errno::EPERM));
        assert!(hub.server.observe_unconfirmed_stopped_workers());
        hub.collect_unreferenced_restored_stopped_workers();

        assert!(
            hub.server.workers.contains_key(&worker.token),
            "an unproven stopped worker keeps its session"
        );
        assert_eq!(hub.server.workers_to_spawn(), 0);
        let mut byte = [0_u8; 1];
        assert!(
            matches!(
                worker.scm_peer.read(&mut byte),
                Err(ref error) if error.kind() == ErrorKind::WouldBlock
            ),
            "the SCM socket of a kept session stays open"
        );

        worker.child.0.kill().expect("end the stand-in worker");
        let deadline = Instant::now() + Duration::from_secs(3);
        while hub.server.observe_unconfirmed_stopped_workers() {
            assert!(
                Instant::now() < deadline,
                "the stopped child was not reaped"
            );
            std::thread::yield_now();
        }
        assert!(hub.server.workers[&worker.token].process_stop_proven);
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(!hub.server.workers.contains_key(&worker.token));
        assert_eq!(hub.server.workers_to_spawn(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_exit_handle_validation_without_readable_fdinfo() {
        use std::process::{Command, Stdio};

        let live = crate::util::open_pidfd(std::process::id() as pid_t).expect("live pidfd");
        let mut child = OwnedChild(
            Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .expect("start a child that waits for stdin EOF"),
        );
        let exited = crate::util::open_pidfd(child.0.id() as pid_t).expect("child pidfd");
        drop(child.0.stdin.take());
        assert!(child.0.wait().expect("reap the child").success());
        let readable = File::open("/dev/null").expect("readable file");
        let proc_dir = File::open("/proc/self").expect("process directory");

        std::thread::spawn(move || {
            // Confine read(2) on this thread, including reads of proc fdinfo.
            // The kernel still permits pidfd operations and closes.
            let instruction = |code: u32, jf, k| libc::sock_filter {
                code: code as u16,
                jt: 0,
                jf,
                k,
            };
            let mut filter = [
                instruction(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
                instruction(
                    libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                    1,
                    libc::SYS_read as u32,
                ),
                instruction(
                    libc::BPF_RET | libc::BPF_K,
                    0,
                    libc::SECCOMP_RET_ERRNO | libc::EACCES as u32,
                ),
                instruction(libc::BPF_RET | libc::BPF_K, 0, libc::SECCOMP_RET_ALLOW),
            ];
            let program = libc::sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_mut_ptr(),
            };
            nix::sys::prctl::set_no_new_privs().expect("enable unprivileged seccomp");
            // SAFETY: the program points to a live array of classic BPF
            // instructions. The kernel copies it and confines this thread only.
            let result = unsafe {
                libc::syscall(
                    libc::SYS_seccomp,
                    libc::SECCOMP_SET_MODE_FILTER,
                    0,
                    &program,
                )
            };
            Errno::result(result).expect("install read-denying seccomp filter");
            let fdinfo = format!("/proc/self/fdinfo/{}", live.as_raw_fd());
            assert_eq!(
                std::fs::read_to_string(fdinfo)
                    .expect_err("fdinfo read must fail")
                    .raw_os_error(),
                Some(libc::EACCES),
            );

            CommandHub::validate_worker_exit_handle(&live).expect("accept the live pidfd");
            CommandHub::validate_worker_exit_handle(&exited)
                .expect("accept the reaped child's pidfd");
            for invalid in [readable.into(), proc_dir.into()] {
                assert!(matches!(
                    CommandHub::validate_worker_exit_handle(&invalid),
                    Err(HubError::InvalidUpgradeSnapshot(_)),
                ));
            }
        })
        .join()
        .expect("validate worker exit handles on the confined thread");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inherited_channel_loss_does_not_release_the_slot_until_pidfd_exit() {
        let mut hub = create_test_hub();
        hub.server.config.worker_automatic_restart = true;
        hub.server.config.worker_count = 1;
        let mut worker = register_dying_worker(&mut hub);
        hub.server.restored_worker_tokens.insert(worker.token);
        assert!(hub.server.workers[&worker.token].exit_handle.is_some());

        assert_eq!(
            hub.server.close_worker_with(&worker.token, |_| {
                panic!("the saved PID of an inherited worker must never be signalled")
            }),
            WorkerTermination::StoppedUnproven
        );
        assert!(hub.server.observe_unconfirmed_stopped_workers());
        hub.collect_unreferenced_restored_stopped_workers();
        assert_eq!(hub.server.workers_to_spawn(), 0);
        assert!(hub.server.workers.contains_key(&worker.token));

        worker.child.0.kill().expect("exit the fixture's child");
        let deadline = Instant::now() + Duration::from_secs(3);
        while hub.server.observe_unconfirmed_stopped_workers() {
            assert!(Instant::now() < deadline, "pidfd did not observe exit");
            std::thread::yield_now();
        }
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(!hub.server.workers.contains_key(&worker.token));
        assert_eq!(hub.server.workers_to_spawn(), 1);
        worker
            .child
            .0
            .wait()
            .expect("the fixture still owns wait status");
    }

    /// A stopped worker with a response route still owed keeps its session: the
    /// channel close that fails the route has to reach it. Once the close
    /// answered the route, the next sweep removes the session.
    #[test]
    fn a_stopped_worker_with_a_live_route_keeps_its_session_until_the_route_is_failed() {
        let mut hub = create_test_hub();
        let worker = register_dying_worker(&mut hub);
        let seen = std::rc::Rc::new(std::cell::Cell::new((0, 0, 0)));
        let task = hub.server.new_task(
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: seen.clone(),
            }),
            Timeout::None,
        );
        hub.server
            .scatter_on(RequestType::SoftStop(SoftStop {}).into(), task, 0, None);
        assert_eq!(hub.server.in_flight.len(), 1, "the worker owes one answer");

        // A fence kills the process and stops the session; its channel has
        // not reported the close yet.
        assert!(
            !hub.server.fence_worker(0),
            "signal delivery is asynchronous"
        );
        observe_owned_exit(&mut hub, worker.token);
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(
            hub.server.workers.contains_key(&worker.token),
            "the route the worker still owes keeps its session"
        );

        hub.on_worker_channel_closed(&worker.token, 0);
        assert!(hub.server.in_flight.is_empty(), "the close fails the route");
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(
            !hub.server.workers.contains_key(&worker.token),
            "nothing refers to the session any more"
        );
    }

    /// A readiness task fences its worker when it ends, and proves it stopped
    /// from the session of that worker. A worker that died with no route left
    /// (it answered the last stage of its bootstrap, then its channel closed,
    /// and no further order reaches a stopped worker) keeps its session until
    /// that task has ended; the next sweep then collects it.
    #[test]
    fn a_stopped_worker_keeps_its_session_until_the_task_that_fences_it_ends() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let worker = register_dying_worker(&mut hub);
        hub.server
            .new_task(Box::new(WorkerReadinessTask::new(0)), Timeout::Default);

        hub.on_worker_channel_closed(&worker.token, 0);
        assert!(hub.server.in_flight.is_empty(), "no route names the worker");
        observe_owned_exit(&mut hub, worker.token);
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(
            hub.server.workers.contains_key(&worker.token),
            "the readiness task still has to fence the worker"
        );

        hub.finish_ready_tasks(Instant::now() + Duration::from_secs(120));
        assert!(hub.tasks.is_empty() && hub.server.queued_tasks.is_empty());
        hub.collect_unreferenced_restored_stopped_workers();
        assert!(
            !hub.server.workers.contains_key(&worker.token),
            "nothing names the worker any more"
        );
    }

    /// A worker launched by automatic restart is still `NotAnswering` when a
    /// stop order arrives: it owes the stop an answer as well as its first
    /// `Status`. It then misses its readiness deadline, which fences it
    /// (`Stopped`, process killed), and its channel closes afterwards. The
    /// stop task has no deadline and ends only when its workers answer or
    /// their channels close, so the fenced worker's close must still fail the
    /// request it owes; otherwise the stop (`sozu shutdown`, SIGTERM) is never
    /// answered and the main stays in `WorkersStopping`.
    ///
    /// The worker's pid is a child this test owns, so the real `fence_worker`
    /// `SIGKILL` reaches it and not the test's process group.
    #[test]
    fn a_fenced_startup_worker_closing_finishes_the_pending_stop_task() {
        let mut hub = create_test_hub();
        // `Config::default()` is zero: the readiness deadline must be real so
        // the sweep below is what expires it.
        hub.server.config.worker_timeout = 60;
        let (_worker_side, _scm) = register_test_worker(&mut hub.server, 0, 4096, 65536);
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("could not spawn the stand-in worker process");
        let token = {
            let worker = hub
                .server
                .workers
                .values_mut()
                .find(|worker| worker.id == 0)
                .expect("worker 0 is registered");
            worker.pid = child.id() as pid_t;
            worker.token
        };
        hub.server
            .begin_worker_initialization(0, Box::new(WorkerReadinessTask::new(0)));
        assert_eq!(worker_state(&hub.server, 0), Some(RunState::NotAnswering));
        assert!(hub.server.startup_workers.contains(&0));

        let seen = std::rc::Rc::new(std::cell::Cell::new((0, 0, 0)));
        let soft_stop = hub.server.new_task(
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: seen.clone(),
            }),
            Timeout::None,
        );
        hub.server.scatter_on(
            RequestType::SoftStop(SoftStop {}).into(),
            soft_stop,
            0,
            None,
        );
        assert_eq!(
            hub.server.in_flight.len(),
            2,
            "the NotAnswering worker owes both its initial Status and the SoftStop"
        );

        // The worker stays silent past its readiness deadline: the readiness
        // task fences it. The stop task has no deadline and keeps waiting.
        let after_deadline = Instant::now() + Duration::from_secs(120);
        hub.finish_ready_tasks(after_deadline);
        assert_eq!(worker_state(&hub.server, 0), Some(RunState::Stopped));
        let status = child.wait().expect("could not reap the stand-in worker");
        assert!(!status.success(), "the fence must have killed the worker");
        assert!(
            hub.tasks.contains_key(&soft_stop),
            "the SoftStop task has no deadline: it is still waiting on its worker"
        );

        // The killed worker's channel then closes.
        hub.on_worker_channel_closed(&token, 0);
        hub.finish_ready_tasks(after_deadline);

        assert!(
            hub.server.in_flight.is_empty(),
            "the fenced worker's close must retire the route it still owes: {:?}",
            hub.server.in_flight
        );
        assert_eq!(
            seen.get(),
            (0, 1, 1),
            "the unanswered SoftStop must be accounted as one failure and finish"
        );
        assert!(hub.tasks.is_empty() && hub.server.queued_tasks.is_empty());
    }

    #[test]
    fn hub_snapshot_clock_precedes_task_capture_and_charges_construction_time() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        };

        #[derive(Debug)]
        struct ClockObservedTask {
            client_token: Token,
            started_at: Instant,
            observed_monotonic_nanos: Arc<AtomicU64>,
            observed_timing: Arc<Mutex<Option<TaskSnapshotTiming>>>,
            gatherer: DefaultGatherer,
        }

        impl GatheringTask for ClockObservedTask {
            fn client_token(&self) -> Option<Token> {
                Some(self.client_token)
            }

            fn get_gatherer(&mut self) -> &mut dyn Gatherer {
                &mut self.gatherer
            }

            fn snapshot(
                &self,
                timing: TaskSnapshotTiming,
            ) -> Result<TaskSnapshot, TaskSnapshotError> {
                self.observed_monotonic_nanos.store(
                    crate::command::upgrade::monotonic_nanos()
                        .expect("test should sample CLOCK_MONOTONIC"),
                    Ordering::SeqCst,
                );
                *self.observed_timing.lock().expect("timing mutex poisoned") = Some(timing);
                Ok(TaskSnapshot::Request(Box::new(
                    crate::command::requests::RequestTaskSnapshot::Worker(Box::new(
                        crate::command::requests::WorkerTaskSnapshot {
                            client_token: self.client_token.0,
                            gatherer: self.gatherer.clone(),
                            started_at: ElapsedSnapshot::capture(self.started_at, timing)?,
                            audit: None,
                            inline_audit: None,
                            metric_detail_audit: None,
                            clear_master_metrics_on_finish: false,
                            rollback: None,
                            author: None,
                            rollback_ticket: None,
                            undo_on_silent: None,
                            runtime_only: true,
                        },
                    )),
                )))
            }

            fn on_finish(
                self: Box<Self>,
                _server: &mut Server,
                _client: &mut OptionalClient,
                _timed_out: bool,
            ) {
            }
        }

        let mut hub = create_test_hub();
        let (_peer, accepted) =
            std::os::unix::net::UnixStream::pair().expect("could not create client pair");
        accepted
            .set_nonblocking(true)
            .expect("could not make client nonblocking");
        hub.register_client(UnixStream::from_std(accepted));
        let client_token = *hub.clients.keys().next().expect("registered client token");
        let observed_monotonic_nanos = Arc::new(AtomicU64::new(0));
        let observed_timing = Arc::new(Mutex::new(None));
        let original_started_at = Instant::now()
            .checked_sub(Duration::from_secs(7))
            .expect("test clock supports seven seconds of history");
        let original_deadline = Instant::now()
            .checked_add(Duration::from_secs(30))
            .expect("test clock supports a thirty-second deadline");
        hub.tasks.insert(
            1,
            TaskContainer {
                job: Box::new(ClockObservedTask {
                    client_token,
                    started_at: original_started_at,
                    observed_monotonic_nanos: Arc::clone(&observed_monotonic_nanos),
                    observed_timing: Arc::clone(&observed_timing),
                    gatherer: DefaultGatherer {
                        expected_responses: 1,
                        ..DefaultGatherer::default()
                    },
                }),
                timeout: Some(original_deadline),
            },
        );
        hub.server.next_task_id = 2;

        let data = hub
            .generate_upgrade_data(client_token)
            .expect("Hub should snapshot");
        let task_capture_monotonic = observed_monotonic_nanos.load(Ordering::SeqCst);
        let snapshot = data.snapshot();
        assert!(
            snapshot.captured_monotonic_nanos <= task_capture_monotonic,
            "the handoff clock must start no later than task serialization"
        );

        let capture_timing = observed_timing
            .lock()
            .expect("timing mutex poisoned")
            .expect("task should record its capture timing");
        let simulated_handoff = Duration::from_secs(5);
        let restored_monotonic = task_capture_monotonic
            .checked_add(duration_nanos(simulated_handoff, "test handoff").unwrap())
            .expect("test monotonic clock should not overflow");
        let restore_now = capture_timing
            .now
            .checked_add(simulated_handoff)
            .expect("test Instant should not overflow");
        let restore_timing = TaskRestoreTiming {
            now: restore_now,
            handoff_elapsed: Duration::from_nanos(
                restored_monotonic - snapshot.captured_monotonic_nanos,
            ),
        };
        let task_snapshot = snapshot.tasks.get(&1).expect("task should be serialized");
        let restored_deadline = task_snapshot
            .deadline
            .restore(restore_timing)
            .expect("deadline should restore")
            .expect("deadline should remain armed");
        assert!(
            restored_deadline <= original_deadline,
            "snapshot construction must never extend a task deadline"
        );
        let TaskSnapshot::Request(snapshot) = &task_snapshot.job else {
            panic!("test task should serialize as WorkerTask");
        };
        let crate::command::requests::RequestTaskSnapshot::Worker(snapshot) = snapshot.as_ref()
        else {
            panic!("test task should serialize as WorkerTask");
        };
        let restored_started_at = snapshot
            .started_at()
            .restore(restore_timing)
            .expect("elapsed timer should restore");
        assert!(
            restore_now.duration_since(restored_started_at)
                >= capture_timing.now.duration_since(original_started_at) + simulated_handoff,
            "snapshot construction must not subtract elapsed audit time"
        );
    }

    /// A client may send an HTTPS listener that asks for a client
    /// certificate on the historical `AddHttpsListener`. A worker that
    /// predates mutual TLS decodes that verb, skips the client authentication
    /// fields and builds the listener without them, so the fan-out must move
    /// it to `AddHttpsListenerWithClientAuth`, which that worker cannot
    /// decode. A listener without client auth keeps the historical verb.
    ///
    /// To SEE THIS RED: drop the `into_canonical` call in `scatter_on`.
    #[test]
    fn scatter_sends_client_auth_listeners_on_the_mtls_verb() {
        let mut hub = create_test_hub();
        let (mut worker_side, _scm) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);

        let listener = |port: u16, client_auth: Option<ClientAuthMode>| HttpsListenerConfig {
            address: SocketAddress::new_v4(127, 0, 0, 1, port),
            client_auth: client_auth.map(|mode| mode as i32),
            client_ca_certificates: vec!["CLIENT CA PEM".to_owned()],
            ..Default::default()
        };
        let task_id = hub.server.new_task(
            Box::new(TallyTask {
                gatherer: DefaultGatherer::default(),
                seen: std::rc::Rc::new(std::cell::Cell::new((0, 0, 0))),
            }),
            Timeout::None,
        );
        hub.server.scatter_on(
            RequestType::AddHttpsListener(listener(8443, Some(ClientAuthMode::ClientAuthRequired)))
                .into(),
            task_id,
            1,
            None,
        );
        hub.server.scatter_on(
            RequestType::AddHttpsListenerWithClientAuth(listener(8444, None)).into(),
            task_id,
            2,
            None,
        );

        let mut received = vec![];
        for _ in 0..16 {
            for worker in hub.server.workers.values_mut() {
                worker.update_readiness(Ready::WRITABLE);
                let _ = worker.ready();
            }
            worker_side.handle_events(Ready::READABLE);
            received.extend(crate::command::sessions::extract_messages(&mut worker_side));
            if received.len() >= 2 {
                break;
            }
        }

        let verbs: Vec<(u16, &str)> = received
            .iter()
            .filter_map(|request| match &request.content.request_type {
                Some(RequestType::AddHttpsListener(l)) => {
                    Some((l.address.port as u16, "AddHttpsListener"))
                }
                Some(RequestType::AddHttpsListenerWithClientAuth(l)) => {
                    Some((l.address.port as u16, "AddHttpsListenerWithClientAuth"))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            verbs,
            vec![
                (8443, "AddHttpsListenerWithClientAuth"),
                (8444, "AddHttpsListener"),
            ],
            "the fan-out must carry each HTTPS listener on the verb its client auth calls for"
        );
    }

    /// Two orders on one frontend key are both left unacknowledged: the first
    /// adds the frontend, the second removes it while the first is still in
    /// flight. Both clients are told `Failure`, and no worker ever applied
    /// either order, so the main process state must end exactly as it was
    /// before the first one.
    ///
    /// Each order captures its inverse against the state as it was when the
    /// order arrived. Applied as each task ends, in deadline order, the older
    /// inverse would run first: the removal that reverts the add finds
    /// nothing to remove (the second order already took the frontend out), and
    /// the inverse of the second order, an add of the frontend it removed,
    /// then restores an entry neither client was told exists.
    /// `RollbackLedger::settle` (`crates/bin/src/command/rollback.rs`) holds the older
    /// revert back until the newer order has ended, then runs both newest
    /// first.
    ///
    /// The two tasks end in two separate sweeps, the older one first: within
    /// one sweep `CommandHub::finish_ready_tasks` drains `HashMap`s, so the
    /// order of two tasks that end together is arbitrary. The second order is
    /// issued with the longer `worker_timeout`, which only fixes which deadline
    /// comes first without sleeping: with equal timeouts the first order's
    /// deadline is the earlier one anyway.
    ///
    /// TO SEE THIS RED: in `WorkerTask::on_finish`
    /// (`crates/bin/src/command/requests.rs`) pass `None` instead of
    /// `self.rollback_ticket` to `RollbackLedger::settle_order`, so that every task
    /// dispatches its own inverse as soon as it ends unacknowledged, as before
    /// the ledger: the final assertion finds
    /// `0.0.0.0:8080;stacked.example.com;P/` in `ConfigState::http_fronts`.
    #[test]
    fn stacked_unacknowledged_orders_on_one_key_leave_the_state_as_it_was_before_either() {
        let mut hub = create_test_hub();
        // A `Running` worker that never answers: without one, the fan-out
        // expects nobody, finishes at once, and nothing is ever reverted.
        let (_silent_worker, _scm) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);
        let (token_a, mut peer_a) = register_observable_client(&mut hub);
        let (token_b, mut peer_b) = register_observable_client(&mut hub);
        let frontend = RequestHttpFrontend {
            cluster_id: Some(String::from("cluster_1")),
            hostname: String::from("stacked.example.com"),
            path: PathRule::prefix(String::from("/")),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            position: RulePosition::Tree.into(),
            ..Default::default()
        };
        assert!(
            hub.server.state.http_fronts.is_empty(),
            "the fixture starts without a frontend"
        );

        // Order A adds the frontend; order B removes it while A is in flight.
        hub.server.config.worker_timeout = 10;
        crate::command::requests::worker_request(
            &mut hub.server,
            hub.clients.get_mut(&token_a).expect("client A is live"),
            RequestType::AddHttpFrontend(frontend.clone()),
        );
        assert_eq!(
            hub.server.state.http_fronts.len(),
            1,
            "order A is committed to the main process state"
        );
        let task_a = *hub
            .server
            .queued_tasks
            .keys()
            .next()
            .expect("order A is in flight");
        let deadline_a = hub.server.queued_tasks[&task_a]
            .timeout
            .expect("order A has a deadline");

        hub.server.config.worker_timeout = 20;
        crate::command::requests::worker_request(
            &mut hub.server,
            hub.clients.get_mut(&token_b).expect("client B is live"),
            RequestType::RemoveHttpFrontend(frontend.clone()),
        );
        assert!(
            hub.server.state.http_fronts.is_empty(),
            "order B is committed to the main process state"
        );
        assert_eq!(
            hub.server.queued_tasks.len(),
            2,
            "both orders are in flight and nobody answered"
        );
        let deadline_b = hub
            .server
            .queued_tasks
            .iter()
            .find_map(|(task_id, task)| (*task_id != task_a).then_some(task.timeout))
            .flatten()
            .expect("order B has a deadline");
        assert!(deadline_a < deadline_b, "A must be the older deadline");

        // Sweep 1: only A has run out of time. Its inverse removes a frontend
        // that is already gone.
        hub.finish_ready_tasks(deadline_a + (deadline_b - deadline_a) / 2);
        assert_eq!(
            hub.tasks.len() + hub.server.queued_tasks.len(),
            1,
            "only order B is still in flight after the first sweep"
        );
        assert!(
            hub.server.state.http_fronts.is_empty(),
            "reverting A cannot bring the frontend back: B removed it"
        );

        // Sweep 2: B runs out of time as well. Both orders are over. In sweep 3, so are
        // their undos, which the worker does not answer either.
        hub.finish_ready_tasks(deadline_b + Duration::from_secs(1));
        hub.finish_ready_tasks(deadline_b + Duration::from_secs(100));
        assert!(
            hub.tasks.is_empty() && hub.server.queued_tasks.is_empty(),
            "both orders are over"
        );
        for (token, peer) in [(token_a, &mut peer_a), (token_b, &mut peer_b)] {
            flush_client_responses(&mut hub, token, peer);
            let mut answers = vec![];
            while let Ok(answer) = peer.read_message() {
                answers.push(answer);
            }
            assert_eq!(
                answers.last().map(|answer| answer.status),
                Some(ResponseStatus::Failure as i32),
                "the client was told its order failed: {answers:?}"
            );
        }

        assert!(
            hub.server.state.http_fronts.is_empty(),
            "no worker applied either order and both clients were told `Failure`, \
             yet the main process state holds {:?}, a frontend neither of them was \
             told exists",
            hub.server.state.http_fronts.keys().collect::<Vec<_>>()
        );
    }

    /// The frontend the stacked-order tests below fight over.
    fn contested_frontend() -> RequestHttpFrontend {
        RequestHttpFrontend {
            cluster_id: Some(String::from("cluster_1")),
            hostname: String::from("stacked.example.com"),
            path: PathRule::prefix(String::from("/")),
            address: SocketAddress::new_v4(0, 0, 0, 0, 8080),
            position: RulePosition::Tree.into(),
            ..Default::default()
        }
    }

    /// Two orders on one frontend in the opposite direction of
    /// `stacked_unacknowledged_orders_on_one_key_leave_the_state_as_it_was_before_either`:
    /// the frontend exists, the first order removes it and the second adds it
    /// back while the first is in flight. No worker answers either. The main
    /// process state must end with the frontend it started with.
    ///
    /// Oldest first, the removal's inverse (an add of the frontend) is refused
    /// because the second order already put it back, and the add's inverse
    /// then removes it: the frontend neither client touched successfully is
    /// gone.
    ///
    /// TO SEE THIS RED: in `RollbackLedger::settle` (`crates/bin/src/command/rollback.rs`)
    /// delete the `Verdict::Revert if blocked => {}` arm, so that an older
    /// revert is released while a newer order on its object is in flight.
    #[test]
    fn stacked_unacknowledged_orders_in_the_mirror_direction_keep_the_frontend() {
        let mut hub = create_test_hub();
        let (_silent_worker, _scm) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);
        let (token_a, _peer_a) = register_observable_client(&mut hub);
        let (token_b, _peer_b) = register_observable_client(&mut hub);
        let frontend = contested_frontend();
        hub.server
            .state
            .dispatch(&RequestType::AddHttpFrontend(frontend.clone()).into())
            .expect("the frontend exists before either order");
        let before_either = hub.server.state.http_fronts.clone();

        hub.server.config.worker_timeout = 10;
        crate::command::requests::worker_request(
            &mut hub.server,
            hub.clients.get_mut(&token_a).expect("client A is live"),
            RequestType::RemoveHttpFrontend(frontend.clone()),
        );
        assert!(
            hub.server.state.http_fronts.is_empty(),
            "order A removed it"
        );
        let task_a = *hub
            .server
            .queued_tasks
            .keys()
            .next()
            .expect("order A is in flight");
        let deadline_a = hub.server.queued_tasks[&task_a]
            .timeout
            .expect("order A has a deadline");

        hub.server.config.worker_timeout = 20;
        crate::command::requests::worker_request(
            &mut hub.server,
            hub.clients.get_mut(&token_b).expect("client B is live"),
            RequestType::AddHttpFrontend(frontend.clone()),
        );
        assert_eq!(hub.server.state.http_fronts.len(), 1, "order B put it back");
        let deadline_b = hub
            .server
            .queued_tasks
            .iter()
            .find_map(|(task_id, task)| (*task_id != task_a).then_some(task.timeout))
            .flatten()
            .expect("order B has a deadline");
        assert!(deadline_a < deadline_b, "A must be the older deadline");

        hub.finish_ready_tasks(deadline_a + (deadline_b - deadline_a) / 2);
        assert_eq!(
            hub.tasks.len() + hub.server.queued_tasks.len(),
            1,
            "only order B is still in flight after the first sweep"
        );
        assert_eq!(
            hub.server.state.http_fronts.len(),
            1,
            "reverting A must wait for B: B's frontend is in the state"
        );

        hub.finish_ready_tasks(deadline_b + Duration::from_secs(1));
        // So do the undos, which the worker does not answer either.
        hub.finish_ready_tasks(deadline_b + Duration::from_secs(100));
        assert!(
            hub.tasks.is_empty() && hub.server.queued_tasks.is_empty(),
            "both orders are over"
        );
        assert_eq!(
            hub.server.state.http_fronts, before_either,
            "no worker applied either order, so the frontends must be exactly the ones that \
             existed before them"
        );
        assert_eq!(
            hub.server.rollbacks.live_tickets(),
            0,
            "an ended order holds no claim"
        );
    }

    /// The bulk twin: an entry of a saved state that `load_state` put in the
    /// main process state, and a live removal of the same frontend while the
    /// replay is in flight. Neither is acknowledged. `PerEntryGatherer`
    /// reverts its entries with the same inverses as `WorkerTask` and must
    /// not run ahead of the newer order either.
    ///
    /// TO SEE THIS RED: in `scatter_accepted_entry` (`crates/bin/src/command/requests.rs`)
    /// skip the `Server::claim_rollback` call (`let ticket = None;`): the replay
    /// entry reverts on its own when its deadline expires, finds the frontend
    /// already removed, and the removal's inverse puts the frontend back.
    #[test]
    fn a_replayed_entry_and_a_newer_live_order_unwind_newest_first() {
        let mut hub = create_test_hub();
        let (_silent_worker, _scm) = register_ready_test_worker(&mut hub.server, 0, 4096, 65536);
        let (token_b, _peer_b) = register_observable_client(&mut hub);
        let frontend = contested_frontend();

        let dir = tempfile::tempdir().expect("could not create temp dir");
        let state_path = dir.path().join("replay.state");
        {
            let message = WorkerRequest::new(
                String::from("SAVE-0"),
                RequestType::AddHttpFrontend(frontend.clone()).into(),
            );
            let mut record = serde_json::to_vec(&message).expect("a serializable request");
            record.extend_from_slice(b"\n\0");
            std::fs::write(&state_path, record).expect("writing the state file");
        }

        hub.server.config.worker_timeout = 10;
        crate::command::requests::load_state(
            &mut hub.server,
            None,
            state_path.to_str().expect("a UTF-8 temp path"),
        );
        assert_eq!(
            hub.server.state.http_fronts.len(),
            1,
            "the replay committed the entry to the main process state"
        );
        let replay = *hub
            .server
            .queued_tasks
            .keys()
            .next()
            .expect("the replay is in flight");
        let deadline_replay = hub.server.queued_tasks[&replay]
            .timeout
            .expect("the replay has a deadline");

        hub.server.config.worker_timeout = 20;
        crate::command::requests::worker_request(
            &mut hub.server,
            hub.clients.get_mut(&token_b).expect("client B is live"),
            RequestType::RemoveHttpFrontend(frontend.clone()),
        );
        assert!(
            hub.server.state.http_fronts.is_empty(),
            "the live order removed the entry"
        );
        let deadline_b = hub
            .server
            .queued_tasks
            .iter()
            .find_map(|(task_id, task)| (*task_id != replay).then_some(task.timeout))
            .flatten()
            .expect("the live order has a deadline");
        assert!(deadline_replay < deadline_b, "the replay ends first");

        hub.finish_ready_tasks(deadline_replay + (deadline_b - deadline_replay) / 2);
        assert!(
            hub.server.state.http_fronts.is_empty(),
            "reverting the replayed entry cannot bring the frontend back: the live order removed it"
        );
        hub.finish_ready_tasks(deadline_b + Duration::from_secs(1));
        // So do the undos, which the worker does not answer either.
        hub.finish_ready_tasks(deadline_b + Duration::from_secs(100));
        assert!(
            hub.tasks.is_empty() && hub.server.queued_tasks.is_empty(),
            "both are over"
        );
        assert!(
            hub.server.state.http_fronts.is_empty(),
            "no worker applied the entry or the removal, yet the main process state holds {:?}",
            hub.server.state.http_fronts.keys().collect::<Vec<_>>()
        );
        assert_eq!(hub.server.rollbacks.live_tickets(), 0);
    }

    /// A replay that fails to parse after it put an entry in the state is
    /// cancelled without ever ending. The claim of that entry must go with the
    /// task, or every older order on the same frontend would wait for an
    /// answer that cannot come.
    ///
    /// TO SEE THIS RED: drop the `take_rollback_tickets` loop from
    /// `Server::cancel_task`: the cancelled replay's claim stays in
    /// `Server::rollbacks`.
    #[test]
    fn cancelling_a_replay_releases_the_claims_of_its_entries() {
        let mut hub = create_test_hub();
        let dir = tempfile::tempdir().expect("could not create temp dir");
        let state_path = dir.path().join("broken.state");
        {
            let message = WorkerRequest::new(
                String::from("SAVE-0"),
                RequestType::AddHttpFrontend(contested_frontend()).into(),
            );
            let mut record = serde_json::to_vec(&message).expect("a serializable request");
            record.extend_from_slice(b"\n\0");
            record.extend_from_slice(b"not a record");
            std::fs::write(&state_path, record).expect("writing the state file");
        }

        crate::command::requests::load_state(
            &mut hub.server,
            None,
            state_path.to_str().expect("a UTF-8 temp path"),
        );

        assert!(
            hub.server.queued_tasks.is_empty(),
            "the unreadable replay was cancelled"
        );
        assert_eq!(
            hub.server.state.http_fronts.len(),
            1,
            "the entry read before the failure stays in the state, as it always did"
        );
        assert_eq!(
            hub.server.rollbacks.live_tickets(),
            0,
            "the cancelled replay holds no claim"
        );
    }

    /// A frontend removal reaches the workers with the position of the
    /// frontend the main process state held, not the one it was sent with:
    /// the state names a frontend by a route key without its position, and a
    /// worker removes the rule by it. `sozu frontend http|https remove` sends
    /// `TREE`, the proto default, so a removal forwarded unchanged left a
    /// `PRE` or `POST` rule serving on every worker, which acknowledged a
    /// `TREE` lookup that found nothing, while `frontend list` dropped it.
    ///
    /// TO SEE THIS RED: drop the `ConfigState::align_frontend_removal`
    /// (`crates/command/src/state.rs`) call from `worker_request`
    /// (`crates/bin/src/command/requests.rs`): the workers are sent `TREE` for the
    /// `PRE` and `POST` frontends and `PRE` for the `TREE` one.
    #[test]
    fn a_frontend_removal_reaches_the_workers_with_the_stored_position() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, _client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let frontend = |hostname: &str, position: RulePosition| RequestHttpFrontend {
            cluster_id: Some(String::from("cluster_1")),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            hostname: hostname.to_owned(),
            path: PathRule::prefix(String::from("/")),
            position: position.into(),
            ..Default::default()
        };
        // (hostname, position stored, position sent): what the CLI sends for
        // a PRE and a POST frontend, a client naming the wrong position for a
        // TREE one, and the TREE frontend the CLI always removed.
        let cases = [
            ("pre.example", RulePosition::Pre, RulePosition::Tree),
            ("post.example", RulePosition::Post, RulePosition::Tree),
            ("tree.example", RulePosition::Tree, RulePosition::Pre),
            ("control.example", RulePosition::Tree, RulePosition::Tree),
        ];
        for (hostname, stored, _) in cases {
            for add in [
                RequestType::add_http_frontend(frontend(hostname, stored)),
                RequestType::add_https_frontend(frontend(hostname, stored)),
            ] {
                hub.server
                    .state
                    .dispatch(&add.into())
                    .expect("the frontend is added");
            }
        }

        for (hostname, stored, sent) in cases {
            for (removal, forwarded) in [
                (
                    RequestType::remove_http_frontend(frontend(hostname, sent)),
                    RequestType::remove_http_frontend(frontend(hostname, stored)),
                ),
                (
                    RequestType::remove_https_frontend(frontend(hostname, sent)),
                    RequestType::remove_https_frontend(frontend(hostname, stored)),
                ),
            ] {
                crate::command::requests::worker_request(
                    &mut hub.server,
                    hub.clients
                        .get_mut(&client_token)
                        .expect("the client is live"),
                    removal.to_owned(),
                );
                let orders = drain_worker_requests(&mut hub.server, &mut worker_side);
                let sent_to_worker: Vec<_> = orders
                    .iter()
                    .map(|order| order.content.request_type.to_owned())
                    .collect();
                assert_eq!(
                    sent_to_worker,
                    vec![Some(forwarded)],
                    "{removal:?} of a {stored:?} frontend must reach the worker as {stored:?}"
                );
            }
        }
        assert!(
            hub.server.state.http_fronts.is_empty() && hub.server.state.https_fronts.is_empty(),
            "every removal was accepted by the main process state"
        );
    }

    /// `sozu state load` of a file holding a frontend removal forwards it as a
    /// live removal is forwarded: with the position of the frontend the state
    /// held. A state Sōzu saved holds no removal, but a written one can, and
    /// a removal left at the proto default `TREE` dropped a `PRE` or `POST`
    /// frontend from the state while every worker kept serving it.
    ///
    /// TO SEE THIS RED: drop the `ConfigState::align_frontend_removal`
    /// (`crates/command/src/state.rs`) call from `apply_saved_entry`
    /// (`crates/bin/src/command/requests.rs`): the workers are sent `TREE` for both
    /// frontends.
    #[test]
    fn a_frontend_removal_loaded_from_a_state_file_reaches_the_workers_with_the_stored_position() {
        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (mut worker_side, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);
        let frontend = |hostname: &str, position: RulePosition| RequestHttpFrontend {
            cluster_id: Some(String::from("cluster_1")),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8080),
            hostname: hostname.to_owned(),
            path: PathRule::prefix(String::from("/")),
            position: position.into(),
            ..Default::default()
        };
        for add in [
            RequestType::add_http_frontend(frontend("pre.example", RulePosition::Pre)),
            RequestType::add_https_frontend(frontend("post.example", RulePosition::Post)),
        ] {
            hub.server
                .state
                .dispatch(&add.into())
                .expect("the frontend is added");
        }

        let dir = tempfile::tempdir().expect("could not create temp dir");
        let state_path = dir.path().join("removals.state");
        let mut records = Vec::new();
        for (index, removal) in [
            RequestType::remove_http_frontend(frontend("pre.example", RulePosition::Tree)),
            RequestType::remove_https_frontend(frontend("post.example", RulePosition::Tree)),
        ]
        .into_iter()
        .enumerate()
        {
            let message = WorkerRequest::new(format!("SAVE-{index}"), removal.into());
            records.extend(serde_json::to_vec(&message).expect("a serializable request"));
            records.extend_from_slice(b"\n\0");
        }
        std::fs::write(&state_path, records).expect("writing the state file");

        crate::command::requests::load_state(
            &mut hub.server,
            None,
            state_path.to_str().expect("a UTF-8 temp path"),
        );

        let sent_to_worker: Vec<_> = drain_worker_requests(&mut hub.server, &mut worker_side)
            .into_iter()
            .map(|order| order.content.request_type)
            .collect();
        assert_eq!(
            sent_to_worker,
            vec![
                Some(RequestType::remove_http_frontend(frontend(
                    "pre.example",
                    RulePosition::Pre
                ))),
                Some(RequestType::remove_https_frontend(frontend(
                    "post.example",
                    RulePosition::Post
                ))),
            ],
            "each removal must reach the worker with the position the state held"
        );
        assert!(
            hub.server.state.http_fronts.is_empty() && hub.server.state.https_fronts.is_empty(),
            "both removals were applied to the main process state"
        );
    }

    /// A state file is configuration. One that also holds orders on running
    /// workers, between two configuration records, is replayed without them:
    /// no worker is sent any, the configuration around them is applied, and
    /// the client is told how many records were left out. Before, each order
    /// was fanned out like the records around it, and one `HARD_STOP` or
    /// `SOFT_STOP` stopped every worker of the instance.
    ///
    /// TO SEE THIS RED: drop the `validate_replayable` call from
    /// `validate_request` (`crates/bin/src/command/requests.rs`): the worker is sent
    /// the 21 records of the file, the 19 orders between the cluster and the
    /// backend.
    #[test]
    fn a_state_file_cannot_give_orders_to_running_workers() {
        use sozu_command_lib::proto::command::{AddBackend, Cluster};

        let mut hub = create_test_hub();
        hub.server.config.worker_timeout = 60;
        let (client_token, mut client_peer) = register_observable_client(&mut hub);
        let (mut worker_side, _scm) = register_ready_test_worker(&mut hub.server, 7, 4096, 65536);

        let cluster = RequestType::AddCluster(Cluster {
            cluster_id: String::from("cluster_1"),
            ..Default::default()
        });
        let backend = RequestType::add_backend(AddBackend {
            cluster_id: String::from("cluster_1"),
            backend_id: String::from("cluster_1-0"),
            address: SocketAddress::new_v4(127, 0, 0, 1, 8081),
            ..Default::default()
        });
        let orders = crate::command::requests::runtime_orders();
        let order_count = orders.len();

        let dir = tempfile::tempdir().expect("could not create temp dir");
        let state_path = dir.path().join("orders.state");
        let mut records = Vec::new();
        for (index, request) in std::iter::once(cluster.to_owned())
            .chain(orders)
            .chain(std::iter::once(backend.to_owned()))
            .enumerate()
        {
            let message = WorkerRequest::new(format!("SAVE-{index}"), request.into());
            records.extend(serde_json::to_vec(&message).expect("a serializable request"));
            records.extend_from_slice(b"\n\0");
        }
        std::fs::write(&state_path, records).expect("writing the state file");

        crate::command::requests::load_state(
            &mut hub.server,
            hub.clients.get_mut(&client_token),
            state_path.to_str().expect("a UTF-8 temp path"),
        );

        let sent_to_worker: Vec<_> = drain_worker_requests(&mut hub.server, &mut worker_side)
            .into_iter()
            .map(|order| order.content.request_type)
            .collect();
        assert_eq!(
            sent_to_worker,
            vec![Some(cluster), Some(backend)],
            "only the configuration of the file reaches a worker"
        );
        assert!(
            hub.server.state.clusters.contains_key("cluster_1")
                && hub
                    .server
                    .state
                    .backends
                    .get("cluster_1")
                    .is_some_and(|backends| backends.len() == 1),
            "the configuration around the orders is applied"
        );

        let client = hub.clients.get_mut(&client_token).expect("the client");
        client.update_readiness(Ready::WRITABLE);
        let _ = client.ready();
        client_peer.handle_events(Ready::READABLE);
        let answers: Vec<Response> = crate::command::sessions::extract_messages(&mut client_peer);
        let tally = format!("load_state: skipped {order_count} invalid entries");
        assert!(
            answers.iter().any(|answer| answer.message.contains(&tally)),
            "the client is told {order_count} records were left out, got {answers:?}"
        );
    }
}
