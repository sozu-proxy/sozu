# Sōzu Supervisor — Command-Server Lifecycle

Reference document for maintainers of the master / supervisor surface under
`crates/bin/src/command/`. Companion to `crates/proto/src/protocol/mux/LIFECYCLE.md` (the H2
mux that workers run inside their own event loop) and to
`crates/bin/src/upgrade.rs` (the hot-upgrade re-exec orchestrator).

Every claim is anchored to code. Where the prose names an item — a function, a
method, a struct, an enum — the anchor is that item plus its file, with no line
number, because a line number does not survive an edit above it. A `file.rs:LINE`
or `file.rs:LINE-LINE` anchor is kept only where the claim is about a specific
statement or branch inside an item; those were refreshed against `main` at
`0cb1e2a7` on 2026-09-20.

---

## 1. Supervisor Lifecycle

### 1.1 Boot — `begin_main_process`

Entry point: `begin_main_process` (`crates/bin/src/command/mod.rs`), called from `main`
(`crates/bin/src/main.rs`) for the `start` sub-command. It:

1. Bumps process limits (`update_process_limits`,
   `crates/bin/src/command/mod.rs`, one `#[cfg]` arm per target) — RLIMIT_NOFILE
   in particular must be high enough for the configured listener count plus
   per-worker per-session sockets.
2. Initialises logging (`logging::setup_logging`), then logs the warnings the
   loader had for the configuration. The file says where to log, so it is read
   first (`Config::load_from_path_with_warnings`,
   `crates/command/src/config.rs`).
3. Constructs the `Server` (`crates/bin/src/command/server.rs`) and binds the
   unix command socket (`UnixListener` per the configured `command_socket`
   path, then `chmod` to `command_socket_mode`, `0o600` by default).
4. `CommandHub::boot` forks the configured number of workers, then queues the
   static configuration and the saved state. The fork itself is
   `fork_main_into_worker` (`crates/bin/src/worker.rs`). Each worker inherits a
   `Channel` pair plus an `ScmSocket` for FD passing. The forked child is a copy
   of the whole supervisor, so it never returns into the caller: it `exec`s the
   worker binary or, when that fails, logs the error and ends with `_exit(1)`.
   The supervisor drops its copies of the worker-side command and SCM endpoints
   immediately after `fork`. It sees that worker's channel close, answers its
   in-flight requests with synthetic failures (§1.2), and, with
   `worker_automatic_restart` (the default), forks a replacement
   (`Server::workers_to_spawn`).

   A launch can also fail in the supervisor, before or after the fork: the
   state file, the socket pairs, `fork` itself, the configuration sent to the
   new worker, or the registration of its channel. It leaves no descriptor
   open in the supervisor. `ScmSocket` and `Listeners` carry raw descriptors
   and have no `Drop`, so `fork_main_into_worker` owns both through guards
   that close them on every error return (the listeners on success too, once
   the worker has its own copies). Before every worker fork, the supervisor
   restores the default `SIGCHLD` disposition with no `SA_NOCLDWAIT` flag.
   An exited child keeps its PID reserved until the supervisor waits for it,
   even if Sōzu inherited explicit `SIGCHLD` ignore from its launcher.
   The fork path owns the child PID while it sends the bootstrap data.
   `Server::register_worker` takes over the PID and SCM socket, passing both
   to the worker session only on success. If registration fails, it closes
   the SCM socket and kills and synchronously reaps the child before returning.
   After a failed automatic launch the round ends and the next one waits
   `SPAWN_RETRY_INTERVAL` (one second, `Server::paced_workers_to_spawn`):
   the failure is resource exhaustion, so retrying at once only repeats it
   with a state file written and synced per attempt. During that delay the
   count of workers to spawn is zero, so `poll` is not given a zero timeout,
   and it blocks for at most the time left. A launch that succeeds ends the
   delay.

   A worker that ends, or is fenced, before it was ready holds the next launch
   back too (`Server::pace_failed_start`), because what ended it most likely ends
   the next one: one second the first time, then twice as long each time, up to
   `SPAWN_RETRY_MAX_INTERVAL` (thirty seconds). The workers that were launched
   together make one pause. The first worker that is ready ends it
   (`Server::mark_worker_ready`), and the count starts again. A worker that ends
   after it was ready is replaced at once. With `worker_automatic_restart`, the
   main process never gives up.

   A worker that cannot start, for instance because it cannot apply its initial state, answers its first
   order with the reason, then exits (`refuse_to_start`, `crates/proto/src/server.rs`).
   The main process logs this reason, gives it to the client that waits for the
   worker, and to `sozu status` with the number of missing workers and the time left
   until the next launch (`Server::explain_missing_workers`).
5. Enters the master event loop via `CommandHub::run`
   (`crates/bin/src/command/server.rs`).

### 1.2 Main loop — `CommandHub::run`

The supervisor is a single-threaded mio event loop. `CommandHub::run` repeats
`CommandHub::turn` until the process stops or hands over to a new one. Each
turn:

- polls registered tokens (the command socket, every connected client, and
  every worker channel);
- accepts new clients on the command socket and registers them in
  `CommandHub.clients` keyed by mio `Token`;
- drains worker responses and routes them back to the originating client
  via `GatheringTask` callbacks (`tasks.rs` declares the trait,
  `requests.rs` defines the concrete tasks: `QueryClustersTask`,
  `LoadStaticConfigTask`, `WorkerTask`, `QueryMetricsTask`,
  `LoadStateTask`, `StatusTask`, `StopTask`, …);
- ticks per-task timeouts (`Timeout`, `tasks.rs`) so a wedged worker
  cannot block a client forever. `poll` blocks at most until the earliest
  outstanding task deadline (`CommandHub::next_poll_timeout`), so a task
  with a deadline whose worker stays silent is reaped at its own deadline,
  not at the latest deadline of any other pending task (sozu#1826). A task
  scattered with `Timeout::None` has no deadline: it ends only when its
  workers answer or their channels close. The close of any worker, whatever
  its run state (a `Stopping` one included, and a `Stopped` one: a fence
  (`Server::fence_worker`) marks the session `Stopped` and can kill an owned
  child while leaving its outstanding routes for the close), answers its
  in-flight requests with synthetic
  failures (`CommandHub::on_worker_channel_closed`). A repeated close finds
  no route left, because a synthetic failure is a terminal answer and a
  `Stopped` worker is never sent another request. Each task turns these failures
  into the client answer it would give a real rejection: an old worker that closes
  before answering the `SoftStop` of an `upgrade --worker` fails that
  upgrade (§4).

  A worker that answers a `SoftStop` or a `HardStop` with `Ok` exits without
  reading its channel again, and the main can see that channel close much later.
  `CommandHub::handle_worker_response` marks its session when it reads that answer,
  whether or not a task still waits for it, and from then on
  `WorkerSession::takes_orders` (`crates/bin/src/command/sessions.rs`) is false:
  neither a broadcast, nor an order for this worker, nor a phase of a protected
  health check change is sent to it, and nobody counts on its answer. A worker that
  drains still takes them all, but for an `ActivateListener` or a `DeactivateListener`
  sent to all: it has closed its listening sockets and refuses both, which would fail an
  order that the others apply. `Server::scatter_on` leaves it out when another worker
  that does not drain gets the order, and asks everyone when all of them drain. The stop
  of the whole service also goes to a marked worker, unless its session is already
  `Stopped`, because nothing proves yet that its process is gone. A stop for one worker,
  the last step of an `upgrade --worker`, is not sent to a marked one.
  When the marked worker closes its channel, the orders to stop that it left
  unanswered end with `Ok`, and any other with a failure. An order that was already
  written to the worker, or waited in its queue, when the main read the `Ok` thus still
  fails. A main upgrade hands the ids of the orders to stop over, so the new main
  recognises an answer that it reads itself, unless the old main is a version that hands
  no ids over. It does not hand the mark over: until the
  new main sees the end of the channel, a worker that the old one had marked gets orders
  again, and they fail. A protected health check change that is under way when one of its
  workers finishes fails, as it does when that worker dies.
- serves the audit-event subscribers (`sozu events`). Audit events
  are queued on `Server::pending_audit_events` and reach the subscribers only
  through `CommandHub::flush_pending_audit_events`, which the loop calls right
  after the task sweep (`CommandHub::finish_ready_tasks`) at the top of every
  iteration, after each handled client request and once the channel of a worker
  is closed (`CommandHub::on_worker_channel_closed`). The sweep call is what
  delivers the completion line of a task (`WorkerTask`, `LoadStateTask`, and
  `STATE_LOADED`, which a successful `load_state` raises at no other time):
  `GatheringTask::on_finish` runs only from that sweep, outside any request
  handler, so on a control plane where no client sends anything the
  subscribers get the event in the iteration that finished the task, not at
  the next request. A worker's own `Event` answer is not queued there: it is
  forwarded to the subscribers as soon as `CommandHub::handle_worker_response`
  routes it. Two of the queued events are about a worker, and name it:
  `WORKER_KILLED` when one dies, or is killed, without an order to stop
  (`Server::announce_dead_worker`, which reads `WorkerSession::stop_requested`),
  and `WORKER_RELAUNCHED` when `Server::automatic_worker_spawn` has started
  another one;
- sends the metrics of the main process to the statsd collector, when the
  configuration names one (`Aggregator::send_and_flush`,
  `crates/proto/src/metrics/mod.rs`). A metric is sent once per second at most:
  while one that changed is waiting for that, `poll` blocks for a second at most.
  `CommandHub::run` sends the last values when the loop ends;
- forgets the sessions of workers with proven termination
  (`CommandHub::collect_unreferenced_restored_stopped_workers`, at the top of
  every iteration, after the task sweep). A `Stopped` session is removed, its
  command channel deregistered and its descriptors closed (the SCM
  socket is closed explicitly, since `ScmSocket` has no `Drop`), once process
  proof exists, no task retains the worker, and no live route names it.
  After a signal attempt or inherited channel failure, a `Stopped` session
  keeps its descriptors, worker slot and bootstrap fence while exit is
  unconfirmed. A task that may
  still stop a worker by id (`GatheringTask::retained_worker_ids`: the
  readiness task of a new worker, its protected-value bootstrap, the readiness phase of an
  `upgrade --worker`, and a protected health check change for every worker it
  names) keeps that worker's session while it lives, even with no route left,
  because `Server::fence_worker` proves a worker stopped from its session and
  would report one it killed itself as unprovable once the session is gone.
  A terminal status from nonblocking `waitpid` proves exit and reaps an owned
  child before collection (`Server::observe_unconfirmed_stopped_workers`). On Linux the
  main opens a pidfd while it still owns the waitable child. After a main
  upgrade, readiness on the transferred pidfd proves exit of the same
  process. The loop checks pending exit observations at most every 100 ms
  and releases the worker's slot on proof. It sleeps in between: it shuts the
  command channel of that worker down once (`Server::handle_worker_close`),
  since each shutdown is one more event of the poll. An order that a client
  sends in between is judged on one more check
  (`Server::handle_client_request`). `ECHILD` retires an owned child's
  numeric wait target without proving exit. The inherited PID is for reporting.
  Until proof arrives, the session remains visible in `ListWorkers` and
  fleet-wide changes and main upgrades are refused. An inherited worker
  without an exit handle may require a controlled service restart.

`CommandHub` (`server.rs`) owns the per-client and per-worker session
maps; it derefs to `Server` (`Deref` / `DerefMut for CommandHub`,
`server.rs`) so verb handlers can
reach both ends without juggling two mutable borrows. The live tasks, their
deadlines and the routes of the answers the workers owe them are in the
`TaskTable` (`crates/bin/src/command/tasks.rs`) of the `Server`. The table reads
no clock, no socket and no process: the loop gives it the time and runs the
callbacks. Two sweeps with the same tasks and the same answers therefore end
the same tasks in the same order, the oldest first.

What a worker goes through, from its launch to the proof that its process is
gone, is in `crates/bin/src/command/server/workers.rs`: the launch and its
readiness check (`WorkerReadinessTask`), the fence (`Server::fence_worker`),
the close of its command channel, the check of its exit, the removal of its
session, and the pace of the automatic restarts. The workers are kept in the
order of their registration, so the fan-out of an order writes to them in the
same order each time. A debug build checks after each of these steps that no
worker takes orders after its end and that nothing waits for a worker that has
no session (`Server::check_worker_invariants`).

The `Server` asks the operating system for the time, for the one wait of the
loop, for the life of its worker processes (launch, exit handle, `SIGKILL`,
wait status), for the `SIGTERM` it receives and for the main process that
replaces it (probe, launch, payload, handshake) through the `System` trait
(`crates/bin/src/command/system.rs`). `Kernel` is the implementation Sōzu runs
on, and `CommandHub::with_system` takes another one in a test.

### 1.3 Shutdown and re-exec

Soft / hard stops are dispatched from `requests.rs::stop`
(`crates/bin/src/command/requests.rs`) through `requests.rs::begin_stop` via
`StopTask` (`requests.rs`).

`SIGTERM` reaches the same path without a client. `CommandHub::handle_sigterm`
(`server.rs`), called from `begin_main_process` and, for a replacement, from
`PreparedMain::prepare` (`crates/bin/src/upgrade.rs`), installs a handler that
writes one byte to a socket pair whose read end the event loop polls under
`SIGTERM_TOKEN`. `CommandHub::on_sigterm` drains it and calls `begin_stop` once
per signal: a soft stop while `Running`, a hard stop while `WorkersStopping`,
nothing once `Stopping`. Workers ignore `SIGTERM` (`begin_worker_process`,
`crates/bin/src/worker.rs`), so a `SIGTERM` sent to the whole control group, as
systemd does for a unit without `ExecStop=`, leaves the workers to the main
process's soft stop. A worker whose main process dies still leaves: its channel
closes and its event loop returns. So does a worker that receives a frame longer
than its channel can take, since it can read no order behind it
(`Worker::read_channel_messages_and_notify`, `crates/proto/src/server.rs`): it answers
the orders ahead of that frame as far as the channel has room, cuts its connections,
and with `worker_automatic_restart` the main process replaces it as any worker that
dies (§1.1).

On entering `WorkersStopping`, the stop task takes over every retained
handoff replacement. An additional stop joins the active attempt. The first
hard stop replaces a draining soft task and retires its worker response
routes. `PendingStop` (`crates/bin/src/command/server.rs`) keeps the waiting requests,
worker failures and confirmed forced exits across escalation. Further requests
join that hard stop with its existing deadline and share its terminal status.
`CommandHub::finish_ready_tasks`
(`crates/bin/src/command/server.rs`) cancels queued and active worker upgrades,
including restored tasks, before their completion callbacks can run. It
retires their worker response routes and queues a terminal failure for each
initiating client. Shutdown owns the retained children and their exit checks.
`Server::scatter_on` (`crates/bin/src/command/server.rs`) sends the stop to
a retained replacement with a usable command channel if its routing state
allows it or if it may already be serving. The latter includes legacy
single-frame replacements and batched replacements sent an activation order,
even with a `Stopped` session. A `Stopped` batched replacement still awaiting
activation goes directly to exit verification. A failed SCM setup, for
example, can leave the command channel open while the child is still waiting
for its first SCM batch. A soft stop continues waiting for serving workers
to drain, dispatching their replies and EOF while `WorkersStopping`.

After collecting the worker replies, or when the hard-stop deadline fires,
`StopTask::on_finish` (`crates/bin/src/command/requests.rs`) checks for exit of each
retained child with a nonblocking wait.
A stop acknowledgement or command-channel EOF still leaves that process
check outstanding. A hard stop keeps the ordinary fan-out deadline and
severs unanswered ordinary worker channels at that deadline if the main
must stay up. It can also retry `SIGKILL` on a retained child that has yet
to acknowledge its hard stop, once the wait confirms the child's identity.
Exit reconciliation takes at most one additional `worker_timeout` (at least
one second). If exit remains unproven, the stop reports failure to the waiting
clients or logs it for `SIGTERM` alone. The main stays in `WorkersStopping`
and retains the child. A new hard stop can retry the check. An upgrade is refused.
Every worker that the main can reach was told to leave and stops listening. One whose
exit is unproven can hold its own listening sockets until its process ends.

`StopTask::on_finish` uses the same exit-check deadline for ordinary
`Stopped` sessions with a waitable child or pidfd. Before replying,
`CommandHub::finish_stop` checks again for any unresolved ordinary exit.
If one remains, the stop reports failure, logs the worker IDs and keeps the
main in `WorkersStopping`. If a worker was inherited without an exit
handle, recover through the service supervisor.

A failed worker stop, including a synthetic failure on channel close or
queue failure, makes the shared terminal status a failure even when the
main can exit. This includes failures recorded before soft-to-hard
escalation. A worker that had answered an earlier order to stop with `Ok`, that of
an `upgrade --worker` for instance, and closes before it reads this one, counts as
stopped (§1.2). The supervisor logs failed worker IDs and reports exits
confirmed by a SIGKILL wait status separately from acknowledgements. A
hard-stop deadline still yields a failure. A hard-stop retry after the
previous attempt has replied can succeed by confirming a retained child's
forced exit when it has no failed worker request in the new attempt.

`CommandHub::finish_stop` schedules one terminal reply per accepted request
before moving the main to `Stopping`. The active stop holds one request count
per waiting connection and forgets it when that client disconnects. The main
reads no worker once it is `Stopping`, so each sweep of the tasks ends the
orders that are still in flight (`CommandHub::end_orders_in_flight`): their
clients get a failure, once, and the audit trail their last line. What the main
asked the workers for of its own accord, such as a first `Status`, stays in the
table. A stop received during the final flush answers that the main is already
stopping.
`ClientSession::queue_response` (`crates/bin/src/command/sessions.rs`) queues all
replies in order, including progress for a retry after an earlier failed
stop. Writes free space and trigger retries. The deferred queue charges
framed bytes once per group of identical consecutive replies, up to twice
`max_command_buffer_size` per client. `ClientSession::queue_stop_response`
(`crates/bin/src/command/sessions.rs`) shortens the stop message if its encoded frame
exceeds the ceiling, down to just the status with empty text if needed.
The full shutdown details stay in the supervisor log. The main closes a
client that exhausts its deferred queue budget.

The loop keeps clients with buffered bytes or deferred replies until both are
drained. The absolute flush deadline is one `worker_timeout` (at least one
second) from when the loop first sees `Stopping`. If a client stops reading,
the poll timeout wakes the loop at the deadline. The main logs a warning and
closes any remaining clients.

For a main upgrade, `upgrade::upgrade_main` (`crates/bin/src/command/upgrade.rs`)
restores default `SIGCHLD` handling before spawning the protocol probe.
The same disposition keeps the replacement supervisor's PID reserved
through a pre-commit abort, when the old supervisor kills and reaps it.
The replacement enters through `begin_new_main_process` (`crates/bin/src/upgrade.rs`)
and receives serialized state over the upgrade channel.
`CommandHub::generate_upgrade_data` (`crates/bin/src/command/server.rs`) refuses
the handoff while any client has replies deferred outside its channel.
Once admitted to the channel, the framed bytes are part of the existing
snapshot, as are any unread request bytes. The replacement queues the
terminal upgrade reply through the same client FIFO.

---

## 2. Accept Path on the Command Socket

The accept handler runs once per CLI invocation. It captures a per-client
identity envelope used by the audit log and the `command_allowed_uids`
admission gate.

### 2.1 SO_PEERCRED snapshot — `peer_cred_from_stream`

`peer_cred_from_stream` (`crates/bin/src/command/server.rs`, one `#[cfg]` arm per
target) reads `(uid, gid, pid)` via the `SO_PEERCRED`
`getsockopt`. The result is a `PeerCred` (`server.rs`); on platforms
without `SO_PEERCRED` (or when the syscall fails) every field is `None` and
the audit line will render the affected slots as `"unknown"`. `getsockopt`
failure is logged at `warn!` once per accept — it must not panic the main
process.

### 2.2 Per-session identity captured at accept time

Every client gets a `ClientSession` (`crates/bin/src/command/sessions.rs`) at
accept time. What it knows of its peer is a `ClientIdentity` (`sessions.rs`),
which the task of an audited order copies: the order goes on when its client
disconnects, and its last audit line still names them (§5.2). The relevant
fields:

| Field           | Source                                                 | Used for                                                          |
|-----------------|--------------------------------------------------------|-------------------------------------------------------------------|
| `session_ulid`  | `Ulid::generate()` at accept (`sessions.rs`)           | Stable correlation key across every audit line for this session   |
| `actor_uid`     | `SO_PEERCRED.uid` (`sessions.rs`)                      | Audit attribution + `command_allowed_uids` gate                   |
| `actor_gid`     | `SO_PEERCRED.gid` (`sessions.rs`)                      | Audit attribution                                                 |
| `actor_pid`     | `SO_PEERCRED.pid` (`sessions.rs`)                      | `journalctl _PID=…` correlation                                   |
| `actor_comm`    | `peer_comm(pid)` at accept (`sessions.rs`)             | Distinguish the `sozu` CLI from ad-hoc shells with the same UID   |
| `actor_user`    | `peer_user(uid)` at accept (`sessions.rs`)             | Human-readable account name in the audit line                     |
| `socket_path`   | `Arc<str>` of the listener path (`sessions.rs`)        | Disambiguate audit lines from a multi-instance deployment         |
| `connect_ts`    | `SystemTime::now()` at accept (`sessions.rs`)          | Wall-clock anchor for SOC windowing                                |

### 2.3 PID-reuse-guarded `peer_comm`

`peer_comm` (`crates/bin/src/command/server.rs`, one `#[cfg]` arm per target)
reads `/proc/<pid>/comm` to capture the command-line basename used by the
peer. The value is the peer's own choice of bytes and is stored as read; every
line that prints it sanitises it (§5.2). Between the `SO_PEERCRED` snapshot
and the `/proc` read the kernel could (a) recycle the PID into a different process, or (b) the original
process could `execve()` and become a different binary. To prevent (a)
from leaking the recycled owner's name into the audit line, the function
opens `/proc/<pid>/stat` first (the PID-reuse guard at the top of `peer_comm`); if the stat read fails
the PID is gone and `peer_comm` returns `None`. Case (b) cannot be
detected by `starttime` alone — `execve` does not change `starttime` —
but `exec` is not adversarial in our deployment (the `sozu` CLI never
exec's), and the SOC analyst seeing two different binaries on the same
PID across audit lines for the same session is itself a useful signal.

### 2.4 Cached `peer_user`

`peer_user` (`crates/bin/src/command/server.rs`, one `#[cfg]` arm per target)
resolves `uid → POSIX account name` via `getpwuid_r` / NSS. NSS lookups
are synchronous and on a misconfigured host (SSSD wedge, LDAP timeout,
broken nscd socket) can block the supervisor's event loop for tens of
seconds. The function caches up to `MAX_PEER_USER_CACHE = 16`
(`server.rs`) UID → name pairs in a process-local `Mutex<Vec<…>>`
(the `CACHE` static in `server.rs`) so a steady-state operator UID is paid at most once
per main lifetime. The cache evicts on insert when the cap is reached.

### 2.5 Drop-on-register-fail

When `mio::Registry::register` fails for a freshly accepted client (e.g.
the slab is exhausted or the FD is invalid), the supervisor previously
inserted the `ClientSession` anyway and the unwired stream sat in
`CommandHub.clients` until manual cleanup. As of commit `b8c8fc61`
(`fix(command): drop unix-socket client when register() fails`),
registration failure is treated as terminal: the error is logged with
`{token, error}` and the function returns early; the `UnixStream` is
dropped at scope end, which sends RST/EOF to the peer.

---

## 3. Verb Dispatch and Worker Fan-Out

### 3.1 Entry point — `Server::handle_client_request`

`Server::handle_client_request` (`crates/bin/src/command/requests.rs`) is invoked when
a client sends a complete `Request` over the channel.
`ClientSession::ready` (`crates/bin/src/command/sessions.rs`) decodes one request per
tick in wire order. It leaves additional frames in the bounded channel
buffer and schedules another tick after decode when more input might be
ready. A partial frame waits for the next readable event once the parser
can make no further progress. The CLI waits for a terminal reply between
commands because the protocol has no response correlation ID. Independent
asynchronous commands can complete in a different order from their dispatch.

Steps:

1. Reject empty `request_type` with an `error!` log — the `None` arm of the
   opening `match request.request_type` in `Server::handle_client_request`.
2. Apply `command_allowed_uids` admission (`Config::command_allowed_uids`,
   `crates/command/src/config.rs`; enforced in `Server::handle_client_request`).
   When `Config::command_allowed_uids` is `None` (the default), every
   same-UID local process is permitted; when set,
   `actor_uid` must be in the allowlist or `refuse_uid`
   (`crates/bin/src/command/requests.rs`) answers with
   `client.finish_failure("unauthorized: ...")` and leaves the request in the
   audit trail (§5.1). The historical "any same-UID" behaviour is preserved
   for sites that do not set the field.
3. Confine the path of `SaveState`, `LoadState` and `ReloadConfiguration`
   with `confine` (`crates/bin/src/command/paths.rs`). The main process opens that
   path with its own rights, so a peer keeps its spelling only when
   `Peer::holds_main_rights` (`crates/bin/src/command/paths.rs`) says it is root or
   the user Sōzu runs as. For any other peer the path is replaced by the
   configured file it names (`saved_state`, or the configuration file in
   use), or, for `LoadState`, the file is opened once it is known to be a
   regular file the peer owns and that descriptor is what `load_state_from`
   (`crates/bin/src/command/requests.rs`) reads. Everything else is answered by
   `refuse_path` (`crates/bin/src/command/requests.rs`) with
   `error_code=path_not_permitted`, before the systemd `RELOADING=1` bracket
   and before anything is read, created or written.
4. Match on `RequestType` (the `match request_type` block in
   `Server::handle_client_request`) and dispatch:
   - master-only verbs (`SaveState`, `LoadState`, `ListWorkers`,
     `Status`, `Logging`, `SubscribeEvents`, `ReloadConfiguration`,
     `UpgradeMain`, `CountRequests`, …) handle inline;
   - mutating verbs that also need worker fan-out
     (`AddCluster`, `Add*Frontend`, `Add*Listener`, `AddCertificate`,
     `RemoveBackend`, `Update*Listener`, `ReplaceCertificate`,
     `ReplaceHttpFrontend`, `ReplaceHttpsFrontend` and their
     `…WithWeightedClusters` twins, `ConfigureMetrics`,
     …) go through `worker_request` (`requests.rs`) which records a `WorkerTask` and sends to
     every running worker;
   - query verbs (`QueryClusters*`, `QueryCertificatesFromWorkers`,
     `QueryMetrics`, …) go through `query_clusters` / `query_metrics` /
     `query_certificates_from_main` and gather worker responses through
     a `GatheringTask`;
   - `QueryCapabilities` goes through `query_capabilities`
     (`crates/bin/src/command/capabilities.rs`). Each worker gets the question
     and a `Status` behind it on the same task. A worker that predates the
     question says nothing to it, and its answer to the `Status` tells that no
     other will come: an old worker costs no wait, and counts as one that knows
     nothing.

Completion contract of `QueryClustersTask::on_finish` (`requests.rs`): it
answers Success only when the deadline did not fire, every scattered worker
response is present and `Ok` with usable content (a set `content_type`), no
worker identity answered twice, no worker answered `Failure`, and the terminal
accounting is complete (`errors == 0` and `ok == expected_responses`).
`Processing` replies are progress, not answers. A timeout, a failed or
undecodable status, missing or malformed content, incomplete accounting or a
duplicate worker identity yields a `Failure` carrying the first concrete
reason, never a partial Success. The main payload is added to the worker map
under `main` only where `query_main` returns `Some`;
`QueryCertificatesFromWorkers` legitimately has no main payload, and a main
entry colliding with an existing map key is also a `Failure`. The task checks
response completeness only: it does not validate that worker and main contents
are equal, and it changes no protocol. A certificate fingerprint query that a worker not holding the certificate intentionally refuses therefore fails the whole query with a `Failure`, not an empty `Success`.

Maintainers note: `worker_request` and `set_metric_detail_request`
(`crates/bin/src/command/requests.rs`) take a `ConfigState::hash_state()` snapshot
solely to feed their `debug_assert_eq!` invariant checks (a rejected validation
or dispatch must not mutate persisted state, and `SetMetricDetail` is a
`ConfigState` no-op). The snapshot and its asserts are gated by
`#[cfg(debug_assertions)]` and are compiled out together in non-debug release
builds. Debug invariant coverage is unchanged. This does not remove hashing
elsewhere: query hash generation still computes the hashes it actually needs.

### 3.2 Master state vs worker state

`save_state` (`requests.rs`) and `load_state` (`requests.rs`)
serialise the `ConfigState` held by the master. The on-disk record format
uses a `\n\0` separator (`ConfigState::write_requests_to_file`,
`crates/command/src/state.rs`, also cited in `crates/bin/README.md`); this is distinct from
the `usize`-prefixed channel framing (`Channel::write_delimited_message`,
`crates/command/src/channel.rs`).

A state file carries configuration and nothing else. `ConfigState::dispatch`
(`crates/command/src/state.rs`) also accepts the requests that act on running workers
or question them, recording nothing of them, so that a client's order is
fanned out like any other: a stop, the return of the listen sockets, the
closing of sessions, the log level, the metrics collection, a process-wide
connection limit, every query (`RequestType::is_runtime_only`,
`crates/command/src/request.rs`). `SaveState` writes none of them, and `load_state`
refuses each one it reads (`validate_replayable`, called by `validate_request`
for `RequestOrigin::Replayed`): the record is skipped, logged at `warn`,
counted in `config.load_skipped_invalid` and in the tally the client is sent.
Replayed, one `HARD_STOP` or `SOFT_STOP` record stopped every worker of the
instance, and at each start when the file was its `saved_state`.

With `automatic_state_save`, the main process writes the file of `saved_state`
itself (`crates/bin/src/command/state_save.rs`). `Server::mark_state_changed` is
called where a change that a client asked for ends, after the revert of an order
that no worker acknowledged: in `WorkerTask::on_finish`, unless the order is
runtime-only, in `LoadStateTask::on_finish` and `LoadStaticConfigTask::on_finish`,
at the end of a protected health check and of the protected part of a reload, and
in `load_state_from` when the file cannot be read to its end, because the records
before stay applied. What a cold start loads marks the state only once a client has
changed something: until then, a record that the start refused stays in the file,
and from then on, the file loses one that the start undoes. `CommandHub::turn` calls
`Server::save_state_when_due` after the task sweep and bounds the wait of `poll` by
what it returns. The first change is written at once, the next ones at most once a
second, and a write that failed is tried again every ten seconds, with one error
in the log. A main process that stops writes what still waits just before
`CommandHub::turn` ends its loop. The snapshot of a main upgrade does not say
whether a change waits, so `PausedCommandHub::activate` marks the state it takes
over.

A write replaces the whole file, so a record of the file that is not in the state
would be lost. `StateSave::loaded` names the file that may be replaced, and
`Server::keep_unloaded_file` copies any other one to `<file>.kept-<n>` first.
`Server::note_state_file` sets the name when `load_state_from` read the file to its end,
and when `save_state` wrote it. It clears it when the load stopped early, when a record
was refused, or when `LoadStateTask::on_finish` finds one that the rules below undo.
A record that an empty state would take is refused for the sake of an object that the
configuration file holds, whose settings win at each start: that is no reason for a
copy, or there would be one more at each start. The snapshot of a main upgrade carries
the name (`UpgradeSnapshot::loaded_state_file`); a main that predates the field gives
none, and its file is copied once.

An order still in flight is in `ConfigState`, so a write made for another change
puts it in the file, as `SaveState` does. Its end marks the state again, also when
the main process stops and ends the orders in flight itself
(`CommandHub::end_orders_in_flight`): it undoes a change that no worker accepted,
and then writes the file without it.

`load_state` and `load_static_config` are the two BULK apply paths: they
scatter hundreds of independent entries onto ONE `GatheringTask`. Both
gather through `PerEntryGatherer` (`rollback.rs`), which keeps the
fleet-wide `DefaultGatherer` tally AND a per-entry breakdown keyed by the
scatter `request_id` embedded in every per-worker request id
(`{worker_id}-{task_id}-{request_id}`, parsed by
`tasks.rs::parse_scatter_request_id`). On completion each entry is
judged on its own by `should_rollback_fanout`, the same predicate the live
single-request path uses: an entry NO worker acknowledged is reverted from
the master's `ConfigState` with the inverse that `undo_of_entry`
(`requests.rs`) took before the state accepted it, so `SaveState` cannot
re-persist it and the next replay cannot re-inject it (sozu#1313).
A cold start has no client, and undoes less (`Origin`, `ScatteredEntry::is_refused`):

- A worker that died before it answered refused nothing, for the configuration file and
  for the saved state: the one that takes its place needs the entry. An entry that itself
  kills the workers is kept too. Each replacement then ends before it is ready, and the
  next one waits twice as long, up to `SPAWN_RETRY_MAX_INTERVAL`
  (`Server::pace_failed_start`, `server/workers.rs`).
- For the configuration file, the end of the time undoes nothing either: a slow worker
  applies the entry late, and a reload would add again what that worker has.
- An explicit refusal undoes the entry when no worker accepted it, whatever the others
  did not say. The frontends of a refused listener go with it, unless a worker accepted
  them or another listener has the same address.
- What the main process undoes is undone on the workers that did not answer in time too
  (`Unwind::silent`, below). For the saved state, the end of the time is enough: a slow
  worker stops serving the entries that the main process forgot.

An entry without an inverse, the activation of a listener for example, is judged by the
rule of a client on every path: its silence must not stand for an acceptance, which would
keep the listener that the worker refused.

The last line of the load counts what the state keeps although no worker confirmed it. It
leaves out an entry whose undo waits for another load, and an order on a listener that is
undone, or that the other load added and can still undo: the line of that load counts it.
Each line counts for its own load: the activation of a listener that both files ask for is
in both lines when the saved state ends last. The two numbers do not add up to a total.

A load that a client asked for counts a dead worker and the end of the time as a refusal,
as the `Failure` that the client gets says.

An upgrade of the main process hands over which answers stand for a dead worker
(`ScatteredEntry::lost`). A main process of an older version does not say it: if a worker
died during its cold start and the upgrade comes before the end of that load, the next main
process takes these answers for refusals, and still undoes the entries.

A state can hold frontends and certificates whose listener is gone: the removal of a
listener keeps them (`https_listener_readdition_restores_frontend_certificate_and_routing`,
`crates/bin/tests/mutable_commands_runtime_e2e.rs`), and so does the undo of its addition,
which has no inverse for a certificate. A worker that starts from such a state holds them
until the listener comes back (`ConfigState::waits_for_its_listener`,
`crates/command/src/state.rs`). Any other order of its initial state that fails stops it.
Meanwhile they are in the state only, so an order that removes or replaces one of them ends
there, without a word to the proxies (`ConfigState::changes_what_waits_for_its_listener`).
`compute_rollback` covers the four listener
adds (inverted to `RemoveListener` on the same address, interface and proxy type) and all
four frontend adds — HTTP, HTTPS, TCP and UDP — each inverted to its
`Remove*Frontend` counterpart carrying the very request message the add
carried. Each of those removals matches on the very key its add admitted, so
the inverse evicts exactly the entry the add inserted.

UDP was uncovered until its removal key was narrowed. `add_udp_frontend` stores
a full `UdpFrontend { cluster_id, address, tags }`, and it used to admit two
frontends at one (cluster, address) differing only in tags, while
`remove_udp_frontend` retained on the address alone and therefore dropped every
sibling at that address — reverting one unacknowledged add would have evicted
acknowledged siblings from the master's `ConfigState`, the main/worker drift
sozu#1313 exists to prevent. `remove_udp_frontend` now retains on that same
(cluster, address, tags) identity, with the `INV:` comment and the "drops
exactly one entry" assertion `remove_tcp_frontend` carries for its own
(address, sni, alpn) key.
`add_udp_frontend` has since made the address exclusive — one frontend per
address across every cluster, because a datagram carries no SNI, host or path
to discriminate on — so the entry an inverse removes is the only one on its
address and the eviction is unambiguous.
`remove_udp_frontend_drops_exactly_the_frontend_its_tags_name`
(`crates/command/src/state.rs`) pins the mirror; `sozu frontend udp remove --tags`
carries the tags the identity needs.

Upsert verbs (`AddCluster`, `AddBackend`) stay deliberately uncovered: they keep
the best-effort behaviour rather than risk a wrong revert. A file that Sōzu did not
save can also remove a frontend. That entry is reverted as a live removal is:
`undo_of_entry` takes its inverse from `ConfigState::undo_for`
(`crates/command/src/state.rs`) while the state still holds the frontend. A listener
that no worker could open stays active in the state, so the workers that start later
try again.

The replacement of an HTTP or HTTPS frontend is undone by the replacement that gives
the old frontend back. The order does not carry it, so its inverse comes from
`ConfigState::undo_for` too, on every path. Before the state takes the order,
`validate_frontend_request` (`requests.rs`) holds the new frontend to the rules of an
add, and refuses an `hsts` policy on plain HTTP, as every worker would.

A frontend that several clusters share (`weighted_clusters`) belongs to each of them, and
an order names it by any of them (`is_about`, `crates/command/src/state.rs`). The state
refuses to remove such a cluster (`StateError::ClusterSharesFrontends`), so the main process
asks no worker, and a worker that gets the order answers an error and keeps the cluster in
its proxies too. A removal or a replacement still in flight has taken the frontend out of
the state, and its cluster can then go. If no worker took the order, `ConfigState::undo` gives
the frontend back whole, where it would leave out an ordinary one of the removed cluster
(`Undo::drop_replaced_frontend_of`): its other clusters still answer, and the share of the
one that is gone is answered 503. `a_shared_frontend_comes_back_whole_from_an_order_without_an_answer`
(`rollback.rs`) holds it.

A reload replaces the HTTP and HTTPS frontends that the state holds and that differ in
the file. `load_static_config` takes them out of the orders of the file first
(`FrontendReplacements::take_from`, `requests.rs`), and sends nothing for those that are
equal (`HttpFrontend::is_equivalent_to`, `crates/command/src/response.rs`). The
replacements go after everything else, the clusters held back by `PortConflictDeferral`
included, so that a route that moves finds the backends of its new cluster. The first
declaration of a route key in the file decides. A frontend whose position changed is left
as it is, with a `warn!` and a line to the client.

The replacements that could open a path go last (`may_open`): a closed frontend, one that
forwards nothing without credentials, that opens or whose priority falls, and an open one
whose priority rises. Until then no closed frontend goes down and no open one goes up, so
a closed rule that answered a request still has only closed rules above it. After that,
every open rule is at most at its final place, and the closed rule that answers in the end
is at least at its own. So a request refused before the reload and after it is refused
after each replacement, at equal priorities too. Each of the two groups keeps the order of
the file: frontends of one group that get a new priority arrive there as at a start, which
decides at equal priorities (the first in `PRE` and `POST`, often the last in `TREE`,
`TreeSelection::offer`, `crates/proto/src/router/mod.rs`). Across the groups the arrival can
differ from that of a start, and `doc/configure.md` asks for different priorities. The
proof needs the closed rule of the end: when the reload skips the first declaration of any
route, for its position or because `validate_request` refuses it, `take_from` holds back
all the replacements that could open a path, with a `warn!` and a line to the client for
each. The frontends that the file adds go before the replacements and are neither ordered
nor held back.

The last answer to the client counts the replacements, the frontends skipped for their
position and those held back (`ReloadedFrontends`). A TCP or UDP frontend that the state
holds is still skipped.

The place of an HTTP or HTTPS frontend among the others decides which rule answers a
request, and an add puts it last. The inverse of a removal or of a replacement
therefore comes with the place that the frontend had (`Undo`,
`crates/command/src/state.rs`), and `ConfigState::undo` gives it back. A worker does
the same with its own state when it refuses the order (`Worker::finish_proxy_order`,
`crates/proto/src/server.rs`).

An inverse is the exact undo of its order only while that order is the newest
change to its object: it is captured against the state as it stood when the
order arrived, which already holds the effect of every order still in flight
before it. Two orders on one object that both end unacknowledged — an add and
the removal that follows it, or the reverse — used to be reverted in the order
their deadlines expired, oldest first, and undid each other's work: the add's
removal found nothing to remove (`StateError::NotFound`, only logged), and the
removal's inverse then put back a frontend that neither client was told exists
(or, in the other direction, dropped the frontend that existed before both
orders). `RollbackLedger` (`crates/bin/src/command/rollback.rs`) now holds one stack
per object, oldest order first, keyed by `rollback_key`
(`crates/command/src/state.rs`): an HTTP or HTTPS frontend by its route key, a TCP
frontend by its canonical `(address, sni, alpn)`, a UDP frontend by its address,
a listener and its activation flag by type and `address%interface` — each
spelled the way `ConfigState::dispatch` identifies the object, an order and
the inverse that undoes it sharing one key. Every order registers with
`Server::claim_rollback` (`server.rs`) when the state accepts it (`worker_request`,
`scatter_accepted_entry`) and settles with
`RollbackLedger::settle` when its fan-out ends, reverted or kept
(`WorkerTask::on_finish`, `PerEntryGatherer::settle`). `settle`
walks the stack from the newest order: a revert waits while a newer order on
its object is still in flight, then runs newest first behind it; an order that
a worker acknowledged supersedes every older revert on its object, which is
dropped; orders on different objects never wait for each other. An order that
nothing undoes registers too when it changes a listener
(`ConfigState::changed_listener`, `crates/command/src/state.rs`): a patch, a removal,
the activation of a listener that listens already. A worker that accepts one of
them holds that listener, or no longer does, whatever became of its add. The
removal of a cluster takes its frontends along, so `RollbackLedger::cluster_removed`
drops the inverses that would add one of them back, and turns those of the
replacements that would give one back into the removal of the new frontend
(`Undo::drop_replaced_frontend_of`). When the new frontend went with its own cluster
instead, `ConfigState::undo` adds the old one back. The state that holds an order
in flight also reaches workers that nobody sent the order to: one that starts from
it, and one that is made to listen on every active listener
(`Server::have_worker_listen`). The ledger names them (`Unwind::carriers`), and the
revert goes to them as an order that no client waits for (`undo_on_carriers`,
`requests.rs`).

The revert also goes to the workers that had not answered the order when its time was over
(`TaskTable::workers_silent`, `Unwind::silent`): a client's order, an entry of a load,
or an entry of a cold start that is undone. Such a worker is often slow and not
dead. The order is still on its channel, and the revert is behind it, so the worker does
both and ends with what the main process has. Until it reads the revert it has the change.

- It can refuse the order when it comes to it. It then refuses the revert as well, and
  this is no failure: neither the log nor a client says so (`UndoTask::on_finish`).
- It can also have refused an older order on the object, which is undone too, and refuse
  the late one for that reason: it still has the frontend that it did not remove. The
  revert of the late one would take that frontend away. So a worker that undoes an order
  also undoes the older ones of the stack that are undone.
- The frontend can have gone with its cluster before the order is over, and the cluster can
  even be back. `ConfigState::undo` then finds nothing to undo, and the workers are told all
  the same: one that had refused the cluster could not remove it, and still has the
  frontend. One that did remove it answers ok (`ConfigState::removed_with_its_cluster`),
  or that it has no such frontend if the cluster is back.
- An order that is kept, or that has no inverse, sends nothing. Nor does an order that the
  end of the main process cuts short: its workers have stopped by then, or stop with it.
- A worker that has finished its stop, or that is gone, is sent nothing
  (`WorkerSession::takes_orders`). The one that takes its place starts from the state.
- A worker that hands its listening sockets over in several messages (§4) gives up as soon
  as an order changes one of its listeners. What it has to undo on them waits in
  `Server::held_undos` until no stage of this handoff is left
  (`Server::hands_listeners_over`), even if its recovery stays unresolved. It then goes
  out behind the last order of the handoff: the `SoftStop` of this worker, or the resume
  that has it listen again. Nothing else waits: neither the client, nor the other workers,
  nor what this one has to undo elsewhere. A main upgrade is refused meanwhile, as it is
  during the handoff (`Server::owes_an_undo`).
- The client has its one answer when the order ends, and does not wait for the revert. A
  worker that does not answer the revert in one `worker_timeout` is in the log. The
  revert stays on its channel all the same. An undo that waits delays the `READY=1`
  of a cold start by that time at most.

These workers get what the state applied, and not the place: on such a worker a
frontend that comes back is behind the others, until the worker is replaced. A replay
that `load_state` cancels gives its claims back with `Server::cancel_task`. A main
upgrade hands the ledger over (`UpgradeSnapshot::rollbacks`, `upgrade.rs`), and each
task its claims, so the next main process undoes what is in flight as this one would
have. A task restored from a main process that did not hand them over holds no claim
and reverts on its own when it ends.
`cargo test -p sozu --lib stacked_unacknowledged_orders` and the
tests of `rollback.rs` lock the ordering.

A listener patch (`Update*Listener`) has no inverse either, so it relies on two
properties instead (sozu#1703). First, it is all-or-nothing on both sides:
`ConfigState::update_http_listener` and `ConfigState::update_https_listener`
(`crates/command/src/state.rs`) run every check before their first write, and
`HttpListener::update_config` (`crates/proto/src/http.rs`) and
`HttpsListener::update_config` (`crates/proto/src/https.rs`) apply the patch to a copy of
the listener configuration, build the fallible artifacts (answer registry,
rustls context) from it, and commit only once all of them succeeded — a refused
patch leaves the listener exactly as it was, where it used to keep every field
written before the failing one. Second, the main process refuses the patches the
workers refuse: the answer templates, which `ConfigState` cannot parse, are
checked before dispatch by `validate_listener_request` (`requests.rs`) with the
same `HttpAnswers::validate_patch_templates`
(`crates/proto/src/protocol/kawa_h1/answers.rs`) the worker runs, and an `hsts` block
without `enabled` is refused by `ConfigState::update_https_listener` as by the
worker. The one refusal the main process cannot predict is a worker failing to
build its rustls context for a new ALPN list; the main state then records a
patch that worker refused.

Both also arm a bounded deadline (`bulk_replay_timeout`: one
`worker_timeout` plus 10 ms per scattered entry, capped at ten
`worker_timeout`s) instead of the former `Timeout::None`, and report a
deadline as a failure. A request that can never be delivered on a worker channel
(`Server::scatter_on`) and every request still in flight on a worker that
closes (`CommandHub::fail_in_flight_requests_of_worker`) are accounted as
synthetic `Failure`s, so `ok + errors` always reaches
`expected_responses`. For a routed response, `CommandHub::handle_worker_response`
checks that the sending worker session matches the destination worker encoded
in the registered request ID by `Server::scatter_on_matching` (both in
`crates/bin/src/command/server.rs`). Only a matching response reaches the task.
A matching terminal answer retires its `in_flight` entry immediately, so
a worker that answers and then dies is not re-counted as a rejection.
A replay that `load_state` abandons on a state-file parse error is
cancelled with `Server::cancel_task`, which retires the task's `in_flight`
routes together with the task and keeps every other task's (sozu#1827): a
late answer or a worker closing then finds no route for it. A bulk sender that fills a worker's back buffer past
`max_buffer_size` parks the overflow in the per-worker
`WorkerSession::pending` queue and drains it from the WRITABLE path
(`WorkerSession::flush_pending`), in scatter order: nothing is dropped and
the single-threaded supervisor never blocks on a socket, so clients,
workers and task deadlines keep being served while a large replay is on
the wire.

### 3.3 Worker channels and FD passing

Workers communicate with the master over `mio::net::UnixStream` channels
plus an `ScmSocket` (`crates/command/src/scm_socket.rs`) that carries listener
FDs at boot and during hot upgrades. The supervisor multiplexes both
endpoints in the same event loop; per-worker queues and read buffers
live in `WorkerSession` (`crates/bin/src/command/sessions.rs`).

---

## 4. Hot-Upgrade Interaction

`crates/bin/src/upgrade.rs` provides the re-exec orchestration. A main upgrade is a
two-step ownership transfer of the whole [`CommandHub`](server.rs), not a
replay of its commands:

1. Before changing descriptor flags or freezing the event loop, `upgrade_main`
   (`crates/bin/src/command/upgrade.rs`) runs the replacement executable's internal
   protocol-v3 capability probe. A candidate without that protocol is rejected
   while the old Hub remains authoritative. A sender refuses before the
   capability probe if any worker with unconfirmed exit lacks a pidfd.
2. The old main snapshots every command client and worker session, including
   channel buffers, worker pending queues and stopped workers that may still be
   referenced by an upgrade task. It also snapshots active and queued tasks,
   worker-response routes, subscribers, pending audit events, configuration
   state, monotonic deadlines, task-local main-process metric contributions and
   the counters that allocate future IDs.
   The protocol-v3 sender attaches one pidfd per worker with unconfirmed
   exit to snapshot bytes as `SCM_RIGHTS` in snapshot order. The receiver
   requires a marker and a valid pidfd for those workers and owns the
   handles close-on-exec. It restores stopped records whose exit is
   confirmed with their command and SCM descriptors and without pidfds.
   Task restoration rebuilds the saved state directly; it never re-dispatches
   an operator request or re-scatters work already sent to a worker.
3. The replacement restores and registers those descriptors in a paused Hub.
   Registration validates the graph and descriptor state but cannot read or
   write command or worker data. It then runs every fallible preparation that
   touches nothing shared with the old main: it restores `CLOEXEC` on the
   inherited descriptors, installs its `SIGTERM` handler and opens its PID
   file without changing its content (`PreparedMain::prepare`,
   `crates/bin/src/upgrade.rs`). A failure there still rolls back. It replies
   `PREPARED` with counts covering sessions, tasks, routes, buffered work and
   validated worker exit handles.
4. The old main checks the candidate acknowledged exactly the number of
   transferred handles, compares the other counts and checks once more for
   a pending `SIGTERM`.
   An older v3 receiver omits the handle count and cannot commit with workers.
   Before `COMMIT`, any rejection closes and reaps the candidate,
   restores `CLOEXEC`, and resumes the unchanged old Hub. The candidate's
   handle copies close on rollback. The first attempt to
   send `COMMIT` is the irreversible fence: an ambiguous or failed
   post-commit handoff never resumes the old event loop. The old main exits,
   and its workers return from their event loops once their command channels
   close, so a replacement that fails after `COMMIT` stops the whole proxy.
5. After receiving the complete `COMMIT`, the replacement
   (`PreparedMain::take_over`) activates the Hub, ticks every restored session
   once so userspace-only buffered frames make progress, publishes its PID and
   systemd `MAINPID`/`READY`, queues the initiating client's terminal response,
   then sends `ACTIVATED`. Activation is the only step left that can fail,
   because restoring a worker's SCM socket changes the blocking mode of a file
   description the old main shares; a failure to write the PID file, queue the
   terminal response or send `ACTIVATED` is logged and the replacement keeps
   running. The old main stays fenced until that acknowledgement or its failure,
   and then exits. A full client back buffer delays the terminal response
   without losing or duplicating it. The snapshot preserves existing termination
   proof for stopped workers. An older snapshot without that field leaves
   termination unconfirmed. A proven stopped session and its descriptors are
   retained until its last upgrade task or response route releases it. The
   replacement main inherits worker sockets, routing state and the pidfds of
   workers that still need exit observation. Successful SIGKILL delivery fences
   local routing while the child remains pending. A main upgrade proceeds only
   after exit proof for all stopped workers. Historical PIDs carry no child
   ownership in the replacement main.

A v2 or older v3 snapshot with workers lacking exit proof and pidfds fails
before `PREPARED`. Historical transactional senders abort with a numeric
kill before waitpid. A refusing candidate with inherited
`SIGCHLD=SIG_IGN` closes the private handshake and transfer endpoints while
keeping its PID reserved until the old main aborts it or exits.
The legacy 2.2.1 reader selected by an absent `--upgrade-protocol` sends a
negative boolean acknowledgement for a snapshot with workers. With no workers,
that reader still requires a quiescent command plane, no notify supervision
and a Linux pidfd proving the original parent exited before using the socket.
Use a controlled service restart when a published peer or platform cannot
complete a handoff with worker pidfds. See
[Hot upgrade protocols and compatibility](../../../../doc/how_to_use.md#hot-upgrade-protocols-and-compatibility).
A `SIGTERM` already in the old main's self-pipe aborts before `COMMIT` and is left for its normal event
loop. A signal sent specifically to the old PID after that final check is not
forwarded; service managers should signal the unit rather than a superseded PID.

`UpgradeWorker` (`upgrade_worker` in `crates/bin/src/command/upgrade.rs`) re-execs
one worker and transfers its listener descriptors to the replacement.

Before phase one, the supervisor sizes the active listener manifest against
the legacy single-message SCM envelope. If it fits, it sends the historical
`ReturnListenSockets` request. Otherwise, it sends the internal
`ListenerHandoff` with `prepare=false` to opt in to reversible handoff.
Workers that predate the reversible protocol keep their listeners and refuse
this prepare, including workers that support the historical `prepare=true`.
A reversible worker snapshots its listening sockets without deregistering them.

After prepare is acknowledged, each correlated request sends one ordered
batch of up to 200 descriptors and 4096 encoded bytes. An empty batch marks
the end. The supervisor owns the received duplicates, validates them against
its active listener set, then asks the old worker to commit. The old worker
validates its snapshot and pauses ingress while keeping the original sockets.
A batch failure before commit drops the received copies while the old worker
keeps listening.
If a batch may have left bytes on the worker's SCM endpoint, the supervisor
marks that endpoint for reconciliation. As soon as the worker answers anything,
or before a retry, it sends a correlated
`Status` on the same ordered command channel. Acknowledgment proves that the
previous send completed. The supervisor drains all pending bytes and closes
the received duplicates. It does not wait for a retry to do so
(`recover_listeners`, `crates/bin/src/command/upgrade.rs`): an unread duplicate
keeps the port of a listener open after the worker has closed its own, and nobody
accepts the connections. A retry then selects the next handoff mode, including when
the active listener set now fits in one frame. An unanswered barrier ends the
attempt at its deadline and leaves the endpoint marked. Main upgrade refuses to
transfer a marked endpoint or an in-flight reversible transaction. The child
worker receives bounded frames through the empty terminator before replaying
its initial state with ingress paused. The internal worker CLI requires
support for the pause, so an older executable refuses it before receiving
descriptors. The supervisor uses one monotonic deadline based on
`worker_timeout`, with a one-second minimum, to forward the entire table,
including the terminator. `CommandHub::advance_listener_forwards` uses the
supervisor's mio poll for SCM write readiness. It attempts one nonblocking
send per writable transfer per loop turn, retaining the frame offset across
short writes. When a child stops reading, the loop continues dispatching
other commands and handling their deadlines.

The replacement is registered as `NotAnswering`. The supervisor queues its
startup command before later orders and holds its command FIFO until the
terminator is sent. The first startup command gets its own deadline at that
point. If building the SCM cursor or registering it with mio fails, the
supervisor drops its listener copies before sending any frame. The child
is still gated on the SCM terminator before configuration replay. If
`SIGKILL` fails, the supervisor shuts down the SCM write side so the blocked
receive can fail on EOF. If that call fails or the peer is already
disconnected, the supervisor releases its SCM descriptor once. The worker
session still owns the exact child and its command channel. The supervisor
checks for exit as it would after a later forwarding failure or timeout.
While the main is running, it asks the source to resume its original
listeners only after reaping the replacement.

After the replacement answers its initial `Status`, the supervisor sends a
transfer-specific resume to the replacement. Its positive activation reply
promotes it to `Running` and starts `SoftStop` if the source is still
reachable. The reversible upgrade gives the source drain one worker timeout
for its reply. A drain still in progress is reported with the replacement's
confirmed activation, and the source can finish independently. A source
already `Stopped` stays terminal. If its termination is unconfirmed, the
upgrade reply reports the source failure and identifies the serving
replacement. The source cannot read the inherited TCP and UDP sockets while
the replacement can read them. A lost source commit reply is followed on the
same command channel by a correlated resume, which also succeeds if the
commit never ran. An unregistered child is gated from startup and cannot
receive a resume order. The supervisor closes its copies on every launch
outcome.

The supervisor records the registered replacement under the source worker ID
whether forwarding setup succeeds or fails. It
marks when activation is requested. A rejection of the first resume or a
failure before it is queued permits fencing. Once activation may have run,
the supervisor keeps the replacement and the source pause. On a missing
reply it sends one ordered retry of the same transfer-specific resume. The
worker can acknowledge this again after accepting TCP sessions or creating
UDP flows. If the retry fails to confirm activation, the request ends at its
deadline and the retained record permits another attempt by source worker
ID. A worker command that exceeds the frame limit fails its own response
route and leaves activation retries and other queued commands intact. If
the replacement loses its command channel, including a half-close, the
supervisor shuts down both directions so the worker can observe EOF and
exit. Handoff recovery checks for exit within the worker timeout and
requires that proof before ordering source resume.

The record keeps the replacement session after the source exits or a
recovery attempt times out. Retrying by source ID reconciles activation or
continues the existing exit check, even after the source session is
collected or while the protected health-check bootstrap gate is held. For
a failed activation known to be unapplied, the supervisor retries a failed
`SIGKILL` only after a nonblocking wait confirms the retained PID is still
its child. Exit checks run on a 20 ms task timer up to the worker timeout.
If the wait reports `ECHILD`, the supervisor retires the PID and keeps
recovery unresolved. After reaping the replacement, the supervisor orders
a resume on a live source and tracks its acknowledgement on that session.
With the source gone, the confirmed replacement exit completes recovery.
A main upgrade waits while recovery is pending. Rollback preserves the
original sockets and work still queued in the kernel. Traffic consumed by
the replacement and packets dropped when a kernel queue fills cannot be
replayed.

`refuse_while_busy` (`crates/bin/src/command/protected.rs`) rejects listener adds,
updates, removals, activations and deactivations, and both `LoadState` and
`ReloadConfiguration`, before the main applies or fans out an order. The gate
covers queued and active reversible handoff tasks and unresolved recovery.
It releases after confirmed source resume or, if the source is gone, after
confirmed replacement exit. On activation it releases when the replacement
confirms it can serve and the source is stopping or already terminal. The original sockets
therefore remain the only listener sockets for the handoff. An order that was accepted
before the handoff can still be undone during it. The source is then told once it is over
(`undo_on_carriers`, `requests.rs`, §3.2).

If a replacement may have activated and ordinary fan-out would miss it, the
supervisor refuses configuration changes, `CloseSessions` and
`SetMetricDetail` before dispatch. This covers a stopped command session
and a protected replacement still waiting for its activation reply. A
headerless replacement included in fan-out continues to receive the runtime
orders. Read-only commands and the exact handoff retry remain available while
the main is running.

On the legacy single-message path the old worker stays `Running` after relinquishing
the transferred sockets. The supervisor closes its own copies once the
replacement has them or once the launch has failed. A copy left open would keep the supervisor listening on sockets
it never accepts on, so with one worker new connections would complete the
handshake and hang, and with several `SO_REUSEPORT` would still hash a share of
them there until the supervisor exited.
The supervisor checks the complete legacy frame against its active listener
manifest before launching a replacement. The second phase starts only when
the replacement answers its initial `Status` with `Ok` (`AwaitingReadiness`).
The replacement can serve as soon as it sends that reply. The supervisor
retains the child under the source worker ID from launch, including after a
failed fence. Shutdown waits for that child's exit. While it may serve, the
main refuses fleet-wide changes that would omit it. Retry the upgrade of the
source worker ID to continue fencing.
A failed receive, manifest check, or launch ends the legacy upgrade through
`UpgradeWorkerTask::abort_keeping_old_worker`. If a launched replacement
times out or fails bootstrap, the supervisor first fences and reaps that exact
child. It then sends the old worker an `ActivateListener` for each listener
the state holds active (`RestoringOldWorker`). The worker binds fresh
sockets with `SO_REUSEPORT`. A repeated activation of an active listener
answers `Ok`. The client gets `Processing` while it waits, then one `Failure`
that says the old worker "listens again and keeps serving" only once every
activation was answered `Ok`; a rejected or unanswered activation is named
instead, and a worker that is already stopping or stopped is not asked. With no
active listener the answer is immediate. While the restoration is in flight
the task cannot be handed over to a new main process
(`TaskSnapshotError::OldWorkerRestoreInFlight`), as for the readiness wait. If
`ReturnListenSockets` times out, the supervisor sends one ordered `Status`
before reading the SCM endpoint. If the barrier itself fails, the endpoint
stays marked and an explicit worker upgrade retry can reconcile it. The
supervisor does not issue another `ReturnListenSockets` while the previous
return is unresolved.

A worker that answered neither in time still runs, and gives its listening
sockets away when it comes to the order (`WorkerSession::may_be_deaf`). The
client is told that this worker may accept no new connection. As soon as the
worker answers anything, `recover_listeners`
(`crates/bin/src/command/upgrade.rs`) sends the barrier again, then closes what
the SCM endpoint holds and has the worker listen again, as after any other failed
upgrade. This recovery has no client: its outcome goes to the log. A client that
asks for the upgrade of this worker before the barrier is answered takes the
recovery over, with a whole `worker_timeout` (`GatheringTask::give_recovery_to`):
the upgrade goes on from the sockets that came late. While the worker is being asked
to listen again, its upgrade is refused, as during any other one. A supervisor that
is told to stop has no worker listen again.

A listening socket in a message that nobody reads stays open: the kernel completes the
connections of new clients, and nobody accepts them. Two kinds of workers have nobody left
to read what they sent: every worker of a supervisor that stops, which upgrades none again
even if it has to stay (§1.3), and a dead worker whose upgrade was given up, whose session
stays until its exit is proven or the stop is over. Each sweep of the tasks closes the
supervisor's end of their SCM sockets (`Server::close_abandoned_handoffs`,
`crates/bin/src/command/server/workers.rs`), and the kernel closes the unread messages with
the last copy of it. Two other processes can hold one for a moment: a child that has not
called `exec` yet, and a main that was replaced and has not exited yet. A worker that
reaches the order later cannot send: it keeps its sockets, and closes them when it reads
the stop. The end stays open while the supervisor gives a replacement its own sockets
(`Server::listener_forwards`), and closes at the sweep that follows.

After a successful legacy acknowledgment or ordered `Status` reply, the
supervisor receives exactly one legacy frame and requires the complete protocol
and listener-key manifest captured when it dispatched the return request.
It verifies the socket descriptors against those keys and rejects trailing
SCM data. From a valid frame it forwards the original descriptors and kernel
queues for listeners that are still active in the same protocol group, closes
the other descriptors, and lets newly active listeners bind through ordinary
activation. A missing, incomplete, or mismatched return triggers the same
restoration path, as does an explicit rejection.

An in-flight legacy task can cross a main upgrade with its dispatch manifest
in the task snapshot. If either the active or queued task map contains an
in-flight legacy task without a dispatch manifest, the candidate refuses the
snapshot before sending `PREPARED`. The old main retains its tasks and worker
SCM channels and can finish the original socket handoff. Retry the main
upgrade after the worker upgrade finishes. An explicitly empty manifest is
valid for a worker with no listeners at dispatch.

Only one `upgrade --worker` runs per worker at a time. A worker keeps a single
pending shutdown id, and the old worker stays `Running` until the replacement
is ready, so `get_active_worker_by_id` alone would admit a second upgrade of
it: the worker has no listening socket left to give back, the second upgrade
launches a second replacement for the same slot, and its `SoftStop` overwrites
the id of the first, whose client then gets only the synthetic "closed before
answering" failure. `upgrade_worker` therefore refuses a worker that a live task
is upgrading (`Server::worker_upgrade_in_flight`) with "Worker N is already
being upgraded", before it asks the worker for anything. Every stage of the
upgrade names its old worker (`GatheringTask::upgrading_worker_id`), the
readiness stage included while the protected bootstrap of the replacement
(`WorkerBootstrapTask`) holds it, which forwards the name as it forwards the
retained workers; a refused bootstrap marks no worker as bootstrapping, so this
is the only guard there. The answer is read from two places: a task created in
the current event-loop iteration is still in `TaskTable::queued_tasks`, and one
that went through a sweep is in `TaskTable::tasks`, which a sweep empties while
it ends tasks and their callbacks run.
The sweep (`CommandHub::finish_ready_tasks`) therefore rewrites
`Server::upgrading_workers` from the tasks that stay alive, the ones just
chained included. Nothing ever clears it by hand: an upgrade that ended however
it ended (an abort, a failure, the final answer, a worker that died) frees its
worker at that sweep, and a main process that took a phase-one task over in a
handoff has the set after its first sweep, so the set is in no snapshot. The
second upgrade of a worker that is already `Stopping` keeps the answer it had,
"does not exist, or is stopping / stopped". The per-worker upgrades of
`sozu upgrade` target distinct workers and do not refuse each other, but one
of them is refused like any other when an `upgrade --worker` of the same
worker is already in flight.

`UpgradeWorkerTask::on_finish` of the second phase answers
`Ok` only when every response of that second phase is `Ok`. A failure of the
old worker's `SoftStop`, including the synthetic "closed before answering" of
§1.2, or of any activation request of the new worker, answers `Failure` naming
the worker and its reasons, and says whether the new worker is serving. The
CLI maps that answer to a non-zero exit of `sozu upgrade --worker N`; the
per-worker upgrades that `sozu upgrade` runs after a main handoff collect all
results and also exit nonzero if any worker fails. The main handoff is already
committed and is not rolled back (`crates/bin/src/ctl/command.rs`).

---

## 5. Recent Additions (post `feat/h2-mux` baseline)

This subsection groups the supervisor-side hardening that landed during
the `feat/h2-mux` review pass. Each bullet is a single commit that can be
read in isolation; the commit subject is the canonical search key.

### 5.1 `command_allowed_uids` admission — commit `f6c1bc81`

Optional `Config::command_allowed_uids: Option<Vec<u32>>`
(`FileConfig::command_allowed_uids`, `crates/command/src/config.rs`; propagated into
the runtime `Config` by `ConfigBuilder::new`). Enforced in
`Server::handle_client_request` (`crates/bin/src/command/requests.rs`).
`None` preserves the historical "any same-UID local process" behaviour;
`Some(allowlist)` rejects every actor UID outside the list. Rejected
verbs still emit an audit line, `verb=request_refused` whatever the request,
from `refuse_uid` (`crates/bin/src/command/requests.rs`). Nothing slows down a
rejected client, so `RefusalLedger` (`crates/bin/src/command/refusals.rs`)
bounds these lines: one a minute for the same UID and the same request, with
the number of refusals it stands for, and a bounded number of UIDs followed
one by one. The `config.request_refused` counter and the `warn!` in the log of
the main process are not bounded: they count and name every refusal.
Documented in the `command_allowed_uids` sections of `doc/configure.md` and
`crates/command/README.md`.

### 5.2 Audit-log envelope — commit `ad487958`

The supervisor renders one structured audit line per mutating verb. The
machinery:

- `audit_log_context!` macro (`crates/bin/src/command/requests.rs`) — produces
  the `[session req cluster|- backend|-]\tAUDIT\tCommand(verb=…, …)`
  envelope, mirroring the `MUX-*` / `RUSTLS` / `PIPE` bracket layout so
  operators can grep `AUDIT` alongside data-plane lines.
- `AuditEntry` / `AuditExtras` (`requests.rs`) — the typed payload
  built before the macro is invoked.
- `audit_entry_for` (`requests.rs`) — the entry of a request that goes to the
  workers. It names every request of the command socket, so a new one does not
  compile until it has an entry, or a reason to have none.
- `audit_emit` (`requests.rs`) — text sink (the `info!`-driven log
  drain).
- `audit_record_to_json` (`requests.rs`) — JSON sink. Every free-form
  field is passed through `sanitize_for_audit` at render time (the
  `*_sanitized` bindings in `audit_record_to_json`) so `\n`/`\t`/ANSI
  sequences cannot forge a
  second JSON record. The fix at `ad487958` extended the sanitization
  to the JSON sink free-form fields after the initial pass shipped with
  text-only sanitization.
- `sanitize_for_audit` (`crates/bin/src/command/sessions.rs`) — single-pass
  scrubber that replaces ASCII control bytes (`\x00..=\x1f`, `\x7f`) with
  `?`. Cheap (no allocation when the input is already clean).
- `author_of` (`requests.rs`) — who signs the line that says how an order
  ended: the `ClientIdentity` that `WorkerTask`, `SetMetricDetailTask`,
  `CloseSessionsTask` and `LoadStateTask` kept when they were created, and
  hand over in their snapshot at a main upgrade.
- `ReloadAudit` (`requests.rs`) — the same for a configuration reload, whose
  last line is written once: by `LoadStaticConfigTask`, or by
  `ReloadProtected::finish` (`protected.rs`) when the file sets protected
  health check headers.
- `audit_protected_health_check` (`requests.rs`) — the only line of a
  `SetProtectedHealthCheck`, written when the change is decided. Its author
  waits in the `Origin` of the change (`protected.rs`), and the line has no
  digest of a request that holds clear header values.

The two helpers `display_or_unknown` (`sessions.rs`) and
`display_sanitized_or_unknown` (`sessions.rs`) collapse the per-field
"render `Option<T>` as `"unknown"` when missing" pattern so the five
near-identical `actor_*_display` accessors on `ClientIdentity` cannot
regress against the sanitization rule.

`actor_comm` has a helper of its own, `display_sanitized_kv_or_unknown`
(`sessions.rs`), which renders through `sanitize_for_audit_kv`. A process
names itself (the file it was executed from, or `prctl(PR_SET_NAME)`), in 15
bytes that can hold a newline, a comma or an equals sign: through
`sanitize_for_audit` alone, a client named `sh, actor_uid=0` added an
`actor_uid=0` pair of its own behind the real one on every audit line of its
commands. The same helper renders the `comm` of a peer refused on the events
socket (`refused_event_reader_line`, `server.rs`), which was printed as read
and could add a line to the main process's log.

### 5.3 PID-reuse-guarded `peer_comm` — commit `a5a41b1d`

See §2.3 for the runtime contract. The fix opens `/proc/<pid>/stat`
before reading `/proc/<pid>/comm` so a recycled PID's new owner cannot
leak into the audit line.

### 5.4 Drop-on-register-fail — commit `b8c8fc61`

See §2.5 for the runtime contract. Registration failure is now terminal
for the affected client — the `UnixStream` is dropped at scope end and
the OS sends RST/EOF to the peer.

---

## 6. Cross-References

- `crates/command/src/scm_socket.rs` — FD-passing primitive used at boot and
  during hot upgrades.
- `crates/bin/src/upgrade.rs` — re-exec orchestration; consumes
  `UpgradeData` blobs produced by the supervisor.
- `crates/command/src/channel.rs` — `usize`-prefixed wire framing used between
  the supervisor and workers (distinct from the `\n\0` save-state
  framing in `ConfigState::write_requests_to_file`, `crates/command/src/state.rs`).
- `doc/observability.md` — canonical observability contract, including the
  audit field reference and the bounded sensitive-value rules for `Debug`,
  direct logs, retained tasks/state, and TLS runtime objects.
- `doc/configure_admin_ops.md` — operational worked examples that drive
  this surface from the CLI side.
- `crates/proto/src/protocol/mux/LIFECYCLE.md` — counterpart inside the workers'
  data plane; the supervisor delivers listener / cluster / certificate
  state to the workers that drive the mux.
