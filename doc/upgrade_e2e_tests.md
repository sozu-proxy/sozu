# Worker Upgrade End-to-End Tests

## Context

Sozu supports hot worker upgrades: replacing a running worker with a new one
without dropping in-flight requests. The main process orchestrates this by
transferring listen sockets via SCM_RIGHTS and draining the old worker
gracefully.

Until now, this mechanism had **zero test coverage**. An upgrade test existed in
`crates/testing/e2e/src/tests/tests.rs` since September 2022 but was marked "not working" and
never promoted to a `#[test]`. The root cause was twofold:

1. `Worker::send_proxy_request()` never tracked configuration state — a
   commented-out `dispatch` call left `ConfigState` empty, so the new worker
   received no routing configuration during upgrade.

2. `Worker::upgrade()` passed the full state (with listeners marked active) to
   `start_new_worker`. At the time, the worker replayed state before receiving
   SCM listeners, so `ActivateListener` fell back to `server_bind()`.

## Worker readiness in production

The replacement receives inherited listener sockets before replaying its
initial state. That state includes activation orders for active listeners.
A configuration dispatch error or a failure response from an initial order
blocks the startup handshake. The replacement exits before
acknowledging `Status` and reports the failed request ID and reason. The
supervisor treats the closed command channel as a readiness failure, aborts
the upgrade before sending `SoftStop` to the old worker. For a batched
handoff, the old worker keeps its original sockets with ingress paused and
resumes them after the replacement is fenced. The replacement also starts
with ingress paused, so its replay and readiness check leave the queues
intact. For the legacy single-message path, replay enables ingress before the
supervisor receives the readiness reply. On failure, the supervisor confirms
replacement exit before the old worker binds fresh sockets. Rebinding loses
work still queued on the original sockets.
If the replacement answers readiness but its activation reply is missing,
the supervisor retries activation without fencing it. After another
unconfirmed activation, the client gets a terminal failure and can retry by
source ID. The source remains paused unless the supervisor confirms
replacement exit. Traffic the replacement already read cannot be replayed.
The supervisor refuses listener changes, saved-state loads and configuration
reloads throughout a reversible handoff, including unresolved rollback. It
admits them again after confirmed source resume or replacement activation.
With the source gone, confirmed replacement exit settles the rollback. The
supervisor also holds all configuration changes while a replacement that
may have activated is excluded from command fan-out and has no confirmed exit.
The upgrade reports whether the old worker confirmed it was listening again.

`reversible_listener_handoff_preserves_queued_ingress` in
`crates/proto/src/server.rs` uses real TCP and UDP sockets and SCM batches. It runs the
source commit, closes the staged copies, delivers readiness while ingress is
paused, and checks both original queues after a correlated resume.
`replacement_listener_handoff_waits_to_read_its_inherited_queues` drives
initial replay against inherited TCP and UDP sockets and checks that the
replacement can drain the same queues after authorization without a fresh
poll edge.

The supervisor regression `stalled_listener_forward_does_not_delay_unrelated_status_timeout`
uses a real Unix socket pair and SCM_RIGHTS batches. The replacement peer
stays connected without reading while an unrelated worker-backed Status task
reaches its own deadline. Run it with
`cargo test --locked -p sozu --lib stalled_listener_forward_does_not_delay_unrelated_status_timeout`.

`reversible_setup_failure_retains_the_unfenced_child_for_retry` makes mio
reject SCM registration while the exact replacement child is still waitable
after an injected signal failure. It checks the record under the source ID,
EOF on the bootstrap SCM stream, and that retry reaps that child before
sending a source resume.

`reversible_setup_failure_releases_scm_when_half_close_fails` also injects
`EPERM`, `EINTR` and `ENOTCONN` from the write shutdown. In the connected
cases a waitable child reads from the SCM peer and exits on real EOF. Closing
the peer without ending the child keeps the exit check pending. Retrying by
source ID reaps the exact child before ordering the source to resume.

The `reversible_setup_failure_shutdown` supervisor tests retain a waitable
child with an open command channel after failed SCM registration and an
injected `SIGKILL` denial. They advance the task clock past `worker_timeout`
with a serving worker still draining, then check for a terminal failure
from `SoftStop` and an error log from the first `SIGTERM`. A subsequent hard
stop reaps the same child when the signal is allowed. Run both with
`cargo test --locked -p sozu --lib reversible_setup_failure_shutdown`.

`reversible_handoff_refuses_listener_changes_until_replacement_activation`
holds the activation acknowledgement on a real worker command channel and
checks that a listener activation never reaches the paused replacement.
It also checks refusal of both bulk replay commands, successful unrelated
commands, and admission while the source drains.

`reversible_activation_timeout_preserves_consumed_tcp_and_udp` launches a
real paused replacement and queues a TCP connection and UDP datagram on its
inherited sockets. It observes both payloads at their backends, discards the
activation reply, rejects an oversized local order, advances the supervisor
past the deadline, and proves both existing traffic paths still receive
replies. The automatic retry confirms activation and orders the source to
drain. Run it with
`cargo test --locked -p sozu --lib reversible_activation_timeout_preserves_consumed_tcp_and_udp`.

`reversible_activation_half_close_recovers_after_live_replacement_exits`
uses the same live replacement and half-closes the command connection after
the worker consumed TCP and UDP ingress. It checks that the remaining
direction is shut down, the child is reaped before source resume, the two
supervisor descriptors are released, and fleet mutations are admitted after
recovery. The source test session acknowledges resume on its command socket.

`reversible_activation_unconfirmed_retains_ownership_after_client_deadline`
checks that silence after the automatic retry returns a terminal reply and
leaves the source paused until a later explicit retry confirms activation.
`reversible_activation_rejection_fences_but_disconnect_waits_for_exit`
exercises a correlated rejection and a synthesized channel-close failure.
The latter leaves the waitable child alive and orders source resume only
after observing its exit.

`reversible_recovery_refuses_configuration_when_activation_exit_is_unconfirmed`
reads the activation order from a worker command channel, simulates a
disconnected worker whose termination is unconfirmed, and verifies refusal
before and after the task sweep. It checks that no frontend removal reaches
the source and that a read-only query succeeds.
`reversible_recovery_survives_source_collection_and_fence_timeout` uses a
waitable stand-in child and an injected termination result. It verifies that
the source session can be collected while the replacement fence survives
its timeout, that a retry by source ID can finish the exit check, and that confirmed
replacement exit releases the main-upgrade barrier. These supervisor tests
control acknowledgements and termination results in the harness.

The `legacy_replacement_` supervisor tests launch a real single-frame
replacement and check HTTP traffic on its inherited socket while the fixture
holds its `Status` reply. An injected `EPERM` leaves the child alive after
the readiness timeout. The tests check command refusal, recovery by source
ID, and ownership through both soft and hard stop after a stop reply and EOF.

## How the upgrade works in the e2e framework

The e2e framework runs workers as **threads** (not processes), communicating
over `UnixStream` pairs for commands and `ScmSocket` for file descriptor
passing. The harness has its own sequence in `Worker::upgrade()`
(`crates/testing/e2e/src/sozu/worker.rs`).

```
1. Send ReturnListenSockets to old worker
2. Old worker deregisters listen sockets from its mio poll
3. Old worker sends listen socket FDs back via SCM_RIGHTS
4. Test thread receives the FDs
5. Soft-stop old worker (begins draining sessions)
6. Start new worker thread with:
   - Same ServerConfig
   - Listen socket FDs via SCM_RIGHTS
   - Config state (clusters, frontends, backends) — but listeners
     marked inactive to avoid premature activation
7. Send ActivateListener requests to new worker (now that it has
   received the SCM FDs)
8. New worker activates listeners and starts accepting connections
```

The old worker continues processing in-flight sessions until they complete,
then shuts down. The new worker accepts new connections immediately after
activation.

## Test scenarios

Seven tests cover the upgrade mechanism, each validating a different aspect.
The six below use `repeat_until_error_or(10, ...)`, which is a **stability check, not
a retry**: it loops while the inner test keeps succeeding and returns `Fail` on
the first bad trial, so it requires ten *consecutive* clean runs. `n = 10`
therefore does not account for timing sensitivity — it multiplies the exposure
to it by ten. The value is left as it stands because changing it changes what
these tests assert; read `repeat_until_error_or`'s doc comment in
`crates/testing/e2e/src/tests/mod.rs` and issue #1410 before copying it into a new test.

The seventh, `try_upgrade_interface_bound_listener`, runs on Linux only and asks for three
runs. Its listener is bound to an interface (`lo`), and eight new connections after the
upgrade must all be served: the new worker has the socket of the old one.

### 1. `try_upgrade` — Original test (preserved)

The original test from 2022, now functional. Validates the basic upgrade flow
with one in-flight request.

```
Client          Old Worker       New Worker       Backend
  │                │                                │
  ├──GET /api─────►│                                │
  │                ├──connect────────────────────────►
  │                │◄─────────────response───────────┤
  │◄──200 OK───────┤                                │
  │                │                                │
  ├──GET /api─────►│               ┌────────┐       │
  │                ├──forward──────►│ in     │──────►│  request received
  │                │               │ flight │       │  by backend
  │          ┌─────┤               └────────┘       │
  │          │ UPGRADE                              │
  │          │  ReturnListenSockets                 │
  │          │  SoftStop old                        │
  │          │  Start new + activate                │
  │          └─────┤               ┌────────┐       │
  │                │               │  ready │       │
  │                │               └────────┘       │
  │                │                                ├──response
  │◄───200 OK──────┤ (old worker still forwards)    │
  │                │                                │
  ├──reconnect────►│               │                │
  ├──GET /api──────┼──────────────►│                │
  │                │               ├──connect──────►│
  │                │               │◄──response─────┤
  │◄──200 OK───────┼───────────────┤                │
  │                │               │                │
  │              stop            stop               │
```

**Validates**: basic in-flight preservation, new connections on new worker.

### 2. `try_upgrade_in_flight_request` — Thorough in-flight

A more structured version of the original test with explicit baseline
verification and clear separation between pre-upgrade, mid-upgrade, and
post-upgrade phases.

```
Client          Old Worker       New Worker       Backend
  │                │                                │
  │  ── baseline round-trip (verify worker works) ──│
  ├──GET /api─────►├──────────────────────────────►│
  │◄──200 OK───────┤◄─────────────────────────────┤
  │                │                                │
  │  ── send request, hold response ────────────────│
  ├──GET /api─────►├──forward──────────────────────►│  backend holds
  │                │                                │
  │          ┌─────┤                                │
  │          │ UPGRADE (200ms grace)                │
  │          └─────┤               ┌────────┐       │
  │                │               │  ready │       │
  │                │               └────────┘       │
  │                │                                │
  │                │                                ├──response (finally)
  │◄──200 OK───────┤  old worker drains in-flight   │
  │                │                                │
  │  ── verify new worker ──────────────────────────│
  ├──reconnect────►│               │                │
  ├──GET /api──────┼──────────────►├───────────────►│
  │◄──200 OK───────┼───────────────┤◄──────────────┤
  │                │               │                │
  │              stop            stop               │
```

**Validates**: in-flight request completes through draining old worker, new
worker serves fresh connections.

### 3. `try_upgrade_new_connections_after` — Post-upgrade routing

Tests that the new worker correctly routes traffic from multiple new clients
and that keep-alive connections remain stable after upgrade.

```
Client₁         Old Worker       New Worker       Backend
  │                │                                │
  │  ── baseline ───────────────────────────────────│
  ├──GET /api─────►├──────────────────────────────►│
  │◄──200 OK───────┤◄─────────────────────────────┤
  │                │                                │
  │          ┌─────┤                                │
  │          │ UPGRADE (no in-flight)               │
  │          └─────┤               ┌────────┐       │
  │                │               │  ready │       │
                                   └────────┘
Client₂ (new)                      │                │
  ├──connect──────────────────────►│                │
  ├──GET /api─────────────────────►├───────────────►│
  │◄──200 OK───────────────────────┤◄──────────────┤
  │                                │                │
  │  ── 3× keep-alive requests ────│                │
  ├──GET──────────────────────────►├───────────────►│
  │◄──200──────────────────────────┤◄──────────────┤  ×3
  │                                │                │
Client₃ (another new)             │                │
  ├──connect──────────────────────►│                │
  ├──GET /api─────────────────────►├───────────────►│
  │◄──200 OK───────────────────────┤◄──────────────┤
  │                                │                │
                                 stop               │
```

**Validates**: multiple new clients, keep-alive stability, routing consistency.

### 4. `try_upgrade_multiple_in_flight` — 3 concurrent in-flight

The most demanding sync test: three clients each have a request in-flight when
the upgrade triggers. All three must complete through the old worker.

```
Client₀         Old Worker       New Worker       Backend
Client₁            │                                │
Client₂            │                                │
  │                │                                │
  │  ── each client: baseline keep-alive ───────────│
  ├──GET──────────►├──────────────────────────────►│
  │◄──200──────────┤◄─────────────────────────────┤  ×3 clients
  │                │                                │
  │  ── all 3 send requests simultaneously ─────────│
  C₀──GET─────────►│                                │
  C₁──GET─────────►├──forward all 3────────────────►│  3 requests
  C₂──GET─────────►│                                │  held by backend
  │                │                                │
  │          ┌─────┤                                │
  │          │ UPGRADE (3 in-flight!)               │
  │          └─────┤               ┌────────┐       │
  │                │               │  ready │       │
  │                │               └────────┘       │
  │                │                                │
  │                │                                ├──3 responses
  C₀◄──200─────────┤                                │
  C₁◄──200─────────┤  old worker drains all 3       │
  C₂◄──200─────────┤                                │
  │                │                                │
  │  ── verify new worker ──────────────────────────│
  C₀──reconnect───►│               │                │
  C₀──GET──────────┼──────────────►├───────────────►│
  C₀◄──200─────────┼───────────────┤◄──────────────┤
  │                │               │                │
  │              stop            stop               │
```

**Validates**: concurrent session draining, no request loss under load.

### 5. `try_upgrade_keepalive_reconnect` — Idle connection behavior

Tests what happens to an idle keep-alive connection (no in-flight request) when
the worker upgrades. The old worker leaves it open for `drain_timeout_seconds`, 5
seconds when unset: a request that comes meanwhile is served and its answer
announces the close. Then the old worker closes it.

```
Client          Old Worker       New Worker       Backend
  │                │                                │
  │  ── establish keep-alive ───────────────────────│
  ├──GET /api─────►├──────────────────────────────►│
  │◄──200 OK───────┤◄─────────────────────────────┤
  │                │                                │
  │  ── client is IDLE (no in-flight request) ──────│
  │    (keep-alive)│                                │
  │          ┌─────┤                                │
  │          │ UPGRADE                              │
  │          │  SoftStop → idle sessions drain      │
  │          └─────┤               ┌────────┐       │
  │                │               │  ready │       │
  │                │               └────────┘       │
  │                │                                │
  ├──GET /api─────►│  try old connection            │
  │  send ok?──────┤                                │
  │    │ yes: may get response or EOF               │
  │    │ no:  connection already closed              │
  │    └── both outcomes acceptable ────────────────│
  │                │                                │
  │  ── reconnect to new worker ────────────────────│
  ├──reconnect────►│               │                │
  ├──GET /api──────┼──────────────►├───────────────►│
  │◄──200 OK───────┼───────────────┤◄──────────────┤
  │                │               │                │
  │  ── 3× keep-alive on new worker ───────────────│
  ├──GET──────────►┼──────────────►├───────────────►│
  │◄──200──────────┼───────────────┤◄──────────────┤  ×3
  │                │               │                │
  │              stop            stop               │
```

**Validates**: idle session cleanup during drain, reconnect to new worker,
keep-alive stability on new worker.

### 6. `try_upgrade_async` — Concurrent clients with async backends

Uses auto-responding async backends (instead of manually-stepped sync backends)
with two load-balanced backends and three concurrent clients. This is the
closest to real-world traffic patterns.

```
Client₀                                    Backend₀ (auto-reply)
Client₁         Old Worker    New Worker    Backend₁ (auto-reply)
Client₂            │                          │
  │                │                          │
  │  ── 5 rounds: all 3 clients send ─────────│
  ├──GET──────────►├─────────────────────────►│
  │◄──200──────────┤◄────────────────────────┤  ×5 rounds
  │                │        (load-balanced)   │  ×3 clients
  │                │                          │
  │          ┌─────┤                          │
  │          │ UPGRADE (300ms grace)          │
  │          └─────┤          ┌────────┐      │
  │                │          │  ready │      │
  │                │          └────────┘      │
  │                │                          │
  │  ── all 3 reconnect to new worker ────────│
  ├──reconnect────►│          │               │
  │                │          │               │
  │  ── 5 rounds: all 3 clients send ─────────│
  ├──GET──────────►┼─────────►├──────────────►│
  │◄──200──────────┼──────────┤◄─────────────┤  ×5 rounds
  │                │          │               │  ×3 clients
  │                │          │               │
  │              stop       stop              │
  │                                           │
  │  ── assert: each client received ≥5 ──────│
  │  ── assert: backends handled requests ────│
```

**Validates**: load balancing across upgrade boundary, async request handling,
aggregate throughput (each client must receive at least 5 post-upgrade
responses).

## Main-process handoff tests

The `sozu` crate also has Linux-only process tests for the command-Hub
handoff. They are ignored in the ordinary unit suite because they fork real
main and worker processes and bind local sockets; run them explicitly and
serially. Of the compatibility matrix
(`crates/bin/tests/main_upgrade_compatibility_matrix_e2e.rs`), CI runs
the refusals of 2.2.1 and 2.3.6 and the upgrade between two current binaries. The
other cases need a legacy binary in `SOZU_MATRIX_LEGACY` and stay manual:
`option3_sender_rejects_legacy_candidate_before_adoption`,
`legacy_2_2_1_preserves_authority_when_candidate_exits_nonzero` and
`legacy_2_2_1_upgrade_refuses_notify_supervision_before_ack`.
`published_2_3_8_workers_are_said_to_know_nothing` upgrades from 2.3.8, the first
published release that supports it, to read what `sozu capabilities` says while the
workers are still those of 2.3.8. It holds no traffic across the upgrade: `RELEASE.md`
has the steps to do that by hand.

`upgrade_main_preserves_in_flight_worker_command_and_original_client_response`
starts a real proxy, holds an HTTP request behind a backend barrier, and starts
a worker upgrade through client A. Client B then upgrades the main process.
After the handoff, releasing the backend must produce the HTTP 200 response,
one terminal success on A's original command connection, and a successful
command from client C. This proves the replacement continued the existing
worker task and correlation instead of replaying it.

`inherited_worker_exit_restores_capacity_after_main_handoff` transfers one
live worker across two main-only upgrades, with a failed candidate between
them. The fixture uses its own pidfd to end the original worker after both
handoffs. It requires automatic worker recovery, another main handoff and
successful shutdown of the recovered fleet.

`rejected_candidate_keeps_old_hub_authoritative_and_reaps_child` atomically
replaces the test executable with a candidate that exits during the pre-commit
probe. The old main PID must remain authoritative, the held command and HTTP
request must complete once, a new command must succeed, the boot generation
must stay unchanged, no successful `main_upgraded` audit may appear, and the
candidate must be reaped with no descendant left behind.

`sigterm_during_prepare_aborts_upgrade_then_stops_the_old_main` holds a V2
replacement before it can send `PREPARED`, sends `SIGTERM` to the old main,
then releases the replacement. The transfer must abort before `COMMIT`, reap
the replacement, return a failure to the upgrade client, and let the old event
loop consume the preserved stop intention and exit cleanly. A signal aimed
only at the old PID after the final pre-commit observation is outside this
contract; service managers should signal the service control group.

`unwritable_pid_file_rolls_back_main_upgrade_and_keeps_serving` replaces the
pid file with a directory before a main upgrade. The replacement must fail
while opening the pid file, before `PREPARED`, so the upgrade client gets a
failure while the old main, its worker and the frontend keep serving. A
replacement that failed only after `COMMIT` would have stopped every process,
because the fenced old main exits and its workers follow their closed command
channels.

`dangling_pid_file_symlink_rolls_back_main_upgrade_and_keeps_serving` replaces
it with a dangling symlink into a missing directory: `O_CREAT` follows the link,
so the pre-`PREPARED` check tests the final target's parent and the upgrade must
roll back the same way. Create failures that cannot be detected without
creating a file (`ENOSPC`, quota, a security-module denial) still surface only
after `COMMIT`, where they are logged and the new main keeps running.

`a_main_upgrade_hands_the_main_pid_over_and_ends_ready`
(`main_upgrade_notify_e2e`) plays systemd's side of a `Type=notify`,
`NotifyAccess=main` unit: it passes a datagram socket as `NOTIFY_SOCKET`, reads
each sender from `SCM_CREDENTIALS`, and drops what does not come from the main
PID it knows, as systemd does. After `sozu upgrade` the main PID must be the
one in the new pid file, handed over by the old main's `MAINPID=` before
`COMMIT`, and the reload window the old main opened with `RELOADING=1` must be
closed by the new main's `READY=1`. Without the hand-over both of the new
main's notifications are dropped, and a real unit stays `reloading` until
systemd's reload timeout; `os-build/systemd/test-hardening.sh` checks the same
under a real systemd.

`a_main_upgrade_without_a_worker_ends_ready` does the same with no worker, and
under a launcher that ignores `SIGCHLD`. The launch of a worker resets
`SIGCHLD`, and its upgrade sends another `READY=1`. Without a worker, only the
old main's own reset lets it wait for the protocol probe, and only the new
main's own `READY=1` closes the reload window.

```bash
cargo test -p sozu --test upgrade_keeps_draining_worker_e2e --locked \
  upgrade_main_preserves_in_flight_worker_command_and_original_client_response \
  -- --ignored --exact --nocapture --test-threads=1

cargo test -p sozu --test upgrade_fd_inheritance_e2e --locked \
  inherited_worker_exit_restores_capacity_after_main_handoff -- --ignored --exact

cargo test -p sozu --test main_upgrade_transfer_rejection_e2e --locked \
  rejected_candidate_keeps_old_hub_authoritative_and_reaps_child \
  -- --ignored --exact --nocapture --test-threads=1

cargo test -p sozu --test main_upgrade_transfer_rejection_e2e --locked \
  sigterm_during_prepare_aborts_upgrade_then_stops_the_old_main \
  -- --ignored --exact --nocapture --test-threads=1

cargo test -p sozu --test upgrade_pid_file_failure_e2e --locked \
  -- --ignored --nocapture --test-threads=1

cargo test -p sozu --test main_upgrade_notify_e2e --locked -- --ignored

SOZU_MATRIX_PREVIOUS=/path/to/verified-sozu-2.3.6 \
SOZU_MATRIX_LEGACY=/path/to/legacy-sozu \
SOZU_MATRIX_OPTION3=/path/to/replacement-sozu \
cargo test -p sozu --test main_upgrade_compatibility_matrix_e2e --locked \
  -- --ignored --nocapture --test-threads=1
```

`legacy_2_2_1_main_upgrade_is_refused_with_traffic_intact` and
`published_2_3_6_main_upgrade_is_refused_with_traffic_intact` hold an HTTP request,
install the checkout's candidate and attempt a handoff. They require a refusal
with controlled-restart guidance, the same authoritative main and workers,
unchanged saved routing state and certificate material, and uninterrupted
HTTP/HTTPS/TCP/UDP. The 2.3.6 case checks the exact PIDs and cluster state of both
workers. Use the verified published binaries with embedded revisions `cd02310`
and `c609809`, respectively. HTTPS uses `curl` with environment proxies and user
configuration disabled and accepts the repository's self-signed fixture.

`legacy_2_2_1_upgrade_refuses_notify_supervision_before_ack` verifies that the old
main remains available when `NOTIFY_SOCKET` is set.
`legacy_2_2_1_preserves_authority_when_candidate_exits_nonzero` verifies the
same property when the candidate exits before acknowledging. The outgoing v2
case verifies refusal of a legacy candidate with no successful audit, boot
generation change or leaked candidate. A legacy sender can advance its boot
generation and emit its audit before receiving the refusal.

`current_main_upgrade_drains_all_workers` exercises the supported path with
two workers. It requires exit of the old main and workers, checks the exact
replacement executables and per-process cluster state, and verifies the same
saved state and traffic with a request draining across the upgrade.

```bash
SOZU_MATRIX_PREVIOUS=/path/to/verified-sozu-2.3.6 \
cargo test -p sozu --test main_upgrade_compatibility_matrix_e2e --locked \
  published_2_3_6_main_upgrade_is_refused_with_traffic_intact \
  -- --ignored --exact --nocapture --test-threads=1

SOZU_MATRIX_2_3_8=/path/to/verified-sozu-2.3.8 \
cargo test -p sozu --test main_upgrade_compatibility_matrix_e2e --locked \
  published_2_3_8_workers_are_said_to_know_nothing \
  -- --ignored --exact --nocapture --test-threads=1

cargo test -p sozu --test main_upgrade_compatibility_matrix_e2e --locked \
  current_main_upgrade_drains_all_workers \
  -- --ignored --exact --nocapture --test-threads=1
```

The crypto-ring `proc-observer-e2e` CI cell verifies the official 2.3.6 and
2.2.1 archives and executables before running their refusal cases, and those of
2.3.8 before `published_2_3_8_workers_are_said_to_know_nothing`
(`SOZU_MATRIX_2_3_8`). It also runs the supported two-worker handoff. Every
process-observer cell selects exactly one
`inherited_worker_exit_restores_capacity_after_main_handoff` test. The test covers two main handoffs, a pre-commit abort and recovery of
worker capacity after the inherited worker exits.

The v3 process suite also runs a receiver under an isolated sender with
`SIGCHLD=SIG_IGN`. It uses a pidfd to confirm that the candidate remains
alive between refusal and the sender's abort for both transactional
protocols. The frozen 2.3.1 metadata test checks v2 refusal, retained serving
state and a controlled restart with legacy saved state, followed by a
supported hot upgrade. For the operational procedure when crossing from
2.2.1 or 2.3.1–2.3.7, including reprovisioning protected header values after
a restart, see [Hot upgrade protocols and compatibility](how_to_use.md#hot-upgrade-protocols-and-compatibility).

The ordinary `upgrade_cli_result` tests use a scripted command peer to check
that full upgrades report a worker failure with a nonzero exit status, still
attempt all active workers and skip already draining/stopped workers:

```bash
cargo test -p sozu --test upgrade_cli_result --locked
```

## Coverage matrix

| Scenario | In-flight preserved | New connections | Keep-alive | Concurrency |
|----------|:---:|:---:|:---:|:---:|
| `try_upgrade` | 1 request | 1 client | — | — |
| `try_upgrade_in_flight_request` | 1 request | 1 client | — | — |
| `try_upgrade_new_connections_after` | — | 3 clients | 3 rounds | — |
| `try_upgrade_multiple_in_flight` | 3 requests | 1 client | — | 3 clients |
| `try_upgrade_keepalive_reconnect` | — | 1 client | idle + reconnect | — |
| `try_upgrade_async` | — | 3 clients | — | 3 clients × 2 backends |
| `try_upgrade_interface_bound_listener` | — | 8 clients | — | — |

## Running the tests

```bash
# All upgrade tests
cargo test -p sozu-e2e test_upgrade

# A specific test
cargo test -p sozu-e2e test_upgrade_multiple_in_flight -- --nocapture

# Full e2e suite
cargo test -p sozu-e2e
```

## Key files

| File | Role |
|------|------|
| `crates/testing/e2e/src/sozu/worker.rs` | `Worker::upgrade()` — e2e upgrade orchestration |
| `crates/testing/e2e/src/tests/tests.rs` | All `try_upgrade_*` test functions and `#[test]` wrappers |
| `crates/testing/e2e/src/tests/mod.rs` | `setup_sync_test`, `setup_async_test`, `repeat_until_error_or` |
| `crates/testing/e2e/src/mock/sync_backend.rs` | Manually-stepped backend for precise ordering |
| `crates/testing/e2e/src/mock/async_backend.rs` | Auto-responding backend for throughput tests |
| `crates/testing/e2e/src/mock/chunked_flush_h1_backend.rs` | Keep-alive H1 backend with TCP_NODELAY + per-chunk `flush()` + sleep for the H2 large-asset repro suite (C1/C2/C3) |
| `crates/proto/src/server.rs` | `Worker::notify_activate_listener` — SCM FD activation |
| `crates/command/src/state.rs` | `ConfigState::generate_requests` — state replay including listeners |
