# How to use Sōzu

> If you didn't take a look at the [configure documentation](./configure.md), we advise you to do so because you will need to know what to put in your configuration file.

## Run it

If you used the `cargo install` way, `sozu` is already in your `$PATH`.

    sozu start -c <path/to/your/config.toml>

However, if you built the project from source, `sozu` is placed in the `target` directory.

    ./target/release/sozu start -c <path/to/your/config.toml>

> `cargo build -p sozu --release --locked` puts the resulting binary in `target/release` instead of `target/debug`.

You can find a working `config.toml` example [here][cfg].

To start the reverse proxy:

```bash
sozu start -c config.toml
```

You can edit the reverse proxy's configuration with the `config.toml` file. You can declare new clusters, their frontends and backends through that file.

**But** for more flexibility, you should use the command socket (you can find one end of that unix socket at the path designed by `command_socket` in the configuration file).

You can use the `sozu` binary as a CLI to interact with the reverse proxy.

Check out the command line [documentation](./configure_cli.md) for more information.

## Upgrade the main process without dropping control commands

After installing a compatible replacement at the running main process's
executable path, run:

```bash
sozu -c config.toml upgrade
```

The replacement has one `worker_timeout` to prepare and activate, and the command
waits for it during `ctl_command_timeout`, 30 seconds by default. If you raise
`worker_timeout`, keep the second one longer, or give the command a longer
`--timeout`, in milliseconds.

Main-upgrade protocol v3 transfers command clients, worker sessions, active and
queued commands, worker-response correlations, buffered IPC data, existing
monotonic deadlines and protected health-check state. Commands continue from
their saved state. The initiating CLI keeps its original connection and waits
for one terminal response from the new main.

The running main probes the installed candidate before starting the handoff.
The current main must hold a Linux pidfd for each worker whose exit has
yet to be confirmed. The candidate validates the transferred handles before
the old main commits. A worker record retained for a pending task or reply
can transfer without a pidfd once its process exit is confirmed. See
[Hot upgrade protocols and compatibility](#hot-upgrade-protocols-and-compatibility).

Before the handoff commits, a candidate failure is rolled back: the candidate
is reaped and the old main resumes. Once commit transmission starts, ownership
is irreversible. If activation then fails, the old main stays fenced to avoid
two processes executing or delivering the same command; recover with the
service manager. Signal the service unit during an upgrade instead of sending a
signal to a PID captured before the upgrade.

If an inherited worker's command channel closes, the new main removes it
from command routing and retains it in `ListWorkers` as `Stopped`. Its
slot stays occupied and fleet-wide changes and further main upgrades are
refused until the main confirms the process has exited. On Linux, a process
handle transferred by the old main allows the replacement to confirm exit
and restore worker capacity when automatic restart is enabled. If a
replacement confirms activation after the source channel closed, the upgrade
reply names the serving replacement and reports the unconfirmed source.
If the worker stays alive without its command channel, use the service
supervisor for a controlled restart or instance replacement when normal
shutdown cannot confirm exit. The saved PID is for reporting only.

### Worker upgrades with many listeners

A hot worker upgrade transfers active HTTP, HTTPS, TCP and UDP listening
sockets with their kernel queues intact. Each SCM message is limited to 200
descriptors and a 4096-byte encoded manifest. With a new main and worker,
larger sets are transferred in batches while the old worker keeps listening.
The old worker pauses ingress after the main has validated all batches, and
keeps the original sockets open. The replacement initially holds the same
sockets with ingress paused. It starts reading after its configuration replay
and readiness check succeed. The old worker drains after the replacement
confirms activation. It leaves its idle HTTP/1.1 connections open for
`drain_timeout_seconds`, 5 seconds when unset, and answers what they send
meanwhile with `Connection: close`: their clients come back to the replacement.
An upgrade from a version before 2.4.0 closes them at once, because the old
worker is the one that drains.

If the old worker does not send a batch within one `worker_timeout`, the upgrade
fails and this worker keeps serving. The main closes the copies that come later
as soon as the worker answers.

The main has one `worker_timeout` (at least one second) for the whole
forwarding step. It resumes sending when the replacement's SCM socket
becomes writable. Management requests and their deadlines continue to be
processed during backpressure. The default `worker_timeout` is ten seconds.

A lost source commit reply or a replacement failure before activation can
resume the original sockets and any traffic still queued on them. When forwarding setup fails
and the main cannot signal the registered replacement, it ends the SCM
stream. If the write shutdown fails, it closes its endpoint so a replacement
waiting for listeners can exit. The main confirms exit of the registered
replacement before asking the old worker to resume. If the activation reply
is missing, the main retries the same activation once and keeps the source
paused. If that retry cannot confirm activation, the upgrade returns an
error and retains the replacement, which may already be serving. A worker
command that exceeds the command buffer limit fails individually. If the
replacement loses its command connection, the main disconnects it so the
worker can exit on EOF. The main waits for confirmed exit before resuming
the source. Retry `sozu upgrade --worker` with the source worker ID to
reconcile activation, exit or source resume. The main can still verify its exit
after the source has gone. Traffic already read by a replacement cannot be
transferred back, and kernel queue limits still apply while ingress is paused.
A confirmed cutover can also return an error reporting an unfinished source
drain after one worker timeout. The replacement continues serving while the
source drains.

From the start of a reversible batched handoff, the main rejects listener
adds, updates, removals, activations and deactivations, as well as saved-state
loads and configuration reloads. Retry these commands after the replacement
confirms activation and the old worker begins draining, after the old worker
confirms it resumed, or after the main confirms replacement exit when the
source is gone. If the replacement may have activated and the main cannot
include it in command fan-out, the main refuses configuration changes,
`CloseSessions` and `SetMetricDetail` before sending them to any worker.
Read-only commands and the handoff retry remain available while the main is
running. A main upgrade must wait for the handoff to be resolved.

The single-message path remains compatible with older workers. An older
worker with a larger listener set keeps serving when a new main cannot
prepare a reversible batched handoff. Use a controlled instance replacement or restart
to install the new worker on that first transition.

A single-message replacement can serve before the main receives its readiness
reply. If readiness fails, the main confirms that exact child exited before
asking the old worker to bind again. While the child may still serve outside
command fan-out, the same configuration and runtime command refusals apply.
Retry `sozu upgrade --worker` with the original worker ID to continue
recovery. During shutdown, the main retains the child and waits for its exit.

A worker that says nothing for two `worker_timeout`, because it is frozen for
example, is not upgraded: the command fails, and says that this worker may accept
no new connection. The worker gives its listening sockets away when it wakes up,
and the main asks it to listen again as soon as it answers.

<a id="first-hot-upgrade-from-221"></a>

### First transition from 2.2.1

Use a controlled restart or rolling instance replacement for the first
transition from 2.2.1. Follow the
[restart procedure](#hot-upgrade-protocols-and-compatibility).

### Hot upgrade protocols and compatibility

- **Legacy** (2.2.1) uses a flat, unmarked snapshot. For a running fleet, the
  replacement replies `false` before restoring the Hub. The legacy main can
  log a successful audit and advance its boot generation before receiving
  that reply. Check the CLI result and published PID.
- **Protocol v2** (2.3.1) uses a file and carries no worker pidfds. A
  replacement refuses a handoff with workers before it sends `PREPARED`.
- **Protocol v3** (since 2.3.2) uses a dedicated Unix socket and a bounded
  frame. Published releases 2.3.2–2.3.7 lack worker pidfd transfer and
  acknowledgement. A v3 sender with pidfds passes them in snapshot order
  with `SCM_RIGHTS`. The receiver must explicitly acknowledge the validated
  handle count in `PREPARED` when workers are present, including zero for a
  snapshot consisting only of stopped records with confirmed exit.
  2.3.8 is the first published release that does so.

Live handoffs with workers need Linux pidfds, including permission to call
`pidfd_open` and `waitid(P_PIDFD)` (Linux 5.4 or later). A failed pidfd
acquisition leaves the current main able to supervise its own child. Main
handoff is refused while a worker still needs a pidfd and has none, or an
outstanding stop remains unconfirmed. Sending a signal alone leaves exit
unconfirmed. Workers can continue serving after a pre-commit refusal.

A fleet that runs 2.3.8 upgrades without a restart. Check first that the new binary
reads the configuration file: this version refuses a few settings that 2.3.8 took, and
`sozu upgrade` then stops before it asks anything of the running Sōzu.

```bash
/path/to/new/sozu -c config.toml config check
```

Install the new binary at the executable path of the running main process, then:

```bash
sozu -c config.toml status
sozu -c config.toml -t 30000 upgrade
sozu -c config.toml status
```

Keep the `-t 30000`. When the command stops with `Timeout is reached`, the main process
can be the new one while the workers are still those of 2.3.8. `sozu status` shows it: each
running worker must have another id and another pid than before. Upgrade one that was
left behind with `sozu -c config.toml -t 30000 upgrade --worker <id>`. Do not use an
option that is new since 2.3.8 before the main process and every worker are replaced:
[`sozu capabilities`](configure_cli.md#check-which-recent-orders-a-running-sōzu-knows)
tells whether they are.

**What the clients see.** The new workers take the listening sockets over, so a new
connection is served throughout. The connections that a replaced worker holds end as in any
[soft stop](configure.md#draining-tcp-and-websocket-sessions-on-soft-stop):

| Connection | What happens |
|------------|--------------|
| HTTP/1.1, response under way | The response is sent to its end. `sozu upgrade` waits for it, for 60 seconds at least: after that, or after a longer `-t`, it exits with an error while the old worker finishes alone. |
| HTTP/1.1, idle between two requests | It is closed at once. A client that sends a request at that moment gets no answer, and has to send it again. The new version does not change that, because the worker of 2.3.8 is the one that drains. From 2.4.0 on, an upgrade leaves the connection open for `drain_timeout_seconds`, 5 seconds when unset, and serves the request. |
| HTTP or HTTPS, just accepted or in its TLS handshake | A worker of 2.3.8 closes it at once, and its client has to connect again. From this version on, it has two seconds to send its first request, which is served: it counts for the next upgrade. |
| HTTP/2 | It gets a `GOAWAY`. The requests under way have `h2_graceful_shutdown_deadline_seconds` to end, 5 by default, then they are cut. |
| TCP, WebSocket | It is closed at once. `drain_timeout_seconds` changes that, but 2.3.8 does not know it. Once upgraded, set it with `sozu listener <protocol> update --drain-timeout-seconds`: it counts for the next upgrade. |
| UDP | The socket of the listener is kept and the flows start again: a datagram on its way can be lost. |

**Under systemd**, the unit can stay in the state `reloading` after an upgrade from 2.3.8,
until the start timeout of systemd (`TimeoutStartSec=`, 90 seconds by default, 45 on
Fedora), then it goes back to `active` by itself. Traffic is served meanwhile, and there
is nothing to do.

**The state stays as it is.** The listeners, clusters, frontends, backends and certificates
are those of before, and so are the values that 2.3.8 gave to what the configuration file
leaves out. The main one is `position`: 2.3.8 made each frontend without it a `PRE` rule,
where this version makes it a `TREE` one. After the upgrade such a frontend is still `PRE`,
and `sozu reload` skips it and says so (see
[Frontends on a reload](configure.md#frontends-on-a-reload)). To have it as a `TREE` rule,
stop and start Sōzu, or remove the frontend from the running one with
`sozu frontend <protocol> remove`, then run `sozu reload`: its requests are not served in
between.

This was tested on 2026-12-31 with the published 2.3.8 archive for
`x86_64-unknown-linux-gnu` with aws-lc-rs, and a release build of the commit `0aaf4041e`
with the same provider, two workers, and HTTP, HTTPS, TCP and UDP listeners under traffic,
with `saved_state` and without. The main process and both workers were replaced, every
request on a new connection was served, the saved state and the certificates served were
the same before and after, and the connections of the table went as it says. A new binary that could not
start was refused, and 2.3.8 went on serving. The other archives were not part of that test.

`sozu upgrade` does not go back to 2.3.8. That version cannot read what the running main
process hands over, not even with one listener and one cluster: the upgrade is refused
before it commits, and the main process and its workers go on serving. Use the controlled restart below. First
remove from the configuration file and from the running Sōzu the options that 2.3.8 does
not know, and save the state again
(`sozu state save --file <path>`).

For a running fleet migrating from 2.2.1 or 2.3.1–2.3.7, a rollback to those
versions or to 2.3.8, or a deployment that cannot transfer pidfds, use a controlled service
restart or a rolling replacement of instances. Drain the affected instance if
it serves traffic, persist the current routing state, and start the replacement
from compatible configuration and saved state. Reprovision the exact ordered
protected headers for restored health checks as described in
[Cold restart and protected health-check headers](#cold-restart-and-protected-health-check-headers).
Verify each worker, the expected traffic and any authenticated probes before
returning the instance to service. Under systemd, use the service unit and
keep its notify supervision configured. Follow the
[protected health-check rollback procedure](health_checks.md#upgrades-and-rollback)
before downgrading to a version without protected headers.

A supported v3 handoff preserves the fingerprint key and epoch together with
the protected health-check values held in memory. The replacement does not
reread `value_file` paths or standard input. Wait for any in-flight protected
header change to finish before retrying a refused upgrade.

`sozu upgrade` upgrades the main and then all active workers, skipping workers
already draining or stopped. A worker failure makes the command exit nonzero
after collecting all worker results. Inspect the reported worker IDs and
recover those workers while the new main continues serving.

### Cold restart and protected health-check headers

A cold start (a service restart, not a hot upgrade) does not carry the protected
values over: they are never written to the saved state, which holds only the
header names and fingerprints made under the previous key; the configuration
file holds the `value_file` references. The main process generates a fresh,
memory-only key and epoch. A saved state is authoritative for startup, reload and
`LoadState`, `RemoveCluster` included: a foreign or stale epoch cannot activate a
value by carrying the same cluster name, and the same-name `value_file` entry of
the configuration cannot resurrect a removal. If a restored saved state is
authoritative for a health check and carries fingerprints of another epoch, the
exact ordered metadata lacks its values: until they are provided again and the
complete ordered header list matches that state, the health check sends no probe
and counts `health_check.missing_secret`. A cluster the saved state leaves alone
starts from the configuration, and its `value_file` references are read as
described in `doc/health_checks.md`.

In the restored-state case, run `sozu reload` once Sōzu runs when the configuration
file declares the headers. It also replaces the HTTP and HTTPS frontends that differ
from the file (see [Frontends on a reload](configure.md#frontends-on-a-reload)).
Otherwise, an operator or controller must explicitly
re-inject the exact ordered protected values:

```bash
sozu -c config.toml cluster health-check set --id my-cluster --uri /health \
    --header-file Authorization=/run/secrets/sozu-probe-authorization
```

Include this step in the restart procedure of any cluster whose restored health
check sends headers, and check `sozu cluster health-check list` afterwards: the
epoch in the fingerprints must be the new one. For a health check inside TLS, give the
same `--tls`, `--sni`, `--ca-file` and `--verify` too: `health-check set` replaces the
whole check. See
[health_checks.md § After a cold restart](./health_checks.md#after-a-cold-restart).

## Run it with Docker

The repository provides a multi-stage [Dockerfile][df]. The builder stage is the official
`rust:1.98.0-alpine3.23` image, pinned by digest to the toolchain named in `rust-toolchain`,
and produces a statically linked musl binary; the runtime stage is a stable Alpine release
(`alpine:3.24` by default).

You can build the image by doing:

    docker build -t sozu .

Images are also published on [Docker Hub](https://hub.docker.com/r/clevercloud/sozu/):
`clevercloud/sozu:<VERSION>` and `clevercloud/sozu:latest` for a stable release, and
`clevercloud/sozu:<commit hash>` for a push to `main`. A release candidate has no image.

Run it with the command:

```bash
docker run \
  --ulimit nofile=262144:262144 \
  --name sozu-proxy \
  -v /run/sozu:/run/sozu \
  -v /path/to/config/file:/etc/sozu \
  -v /my/state/:/var/lib/sozu \
  -p 8080:80 \
  -p 8443:443 \
  sozu
```

To run the image on another Alpine release (this selects the runtime stage only; the builder
stays on the pinned Rust image):

    docker build --build-arg ALPINE_VERSION=3.23 -t sozu:main-alpine-3.23 .

To build with another crypto provider (`crypto-aws-lc-rs` by default), for instance ring:

    docker build --build-arg CRYPTO_PROVIDER=crypto-ring -t sozu:main-ring .

Link-time optimisation takes most of the build. To try a change out without it:

    docker build --build-arg CARGO_PROFILE_RELEASE_LTO=off --build-arg CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 -t sozu:try .

### Using a custom `config.toml` configuration file

The default configuration for sozu can be found in [`os-build/config.toml`](../os-build/config.toml).
If `/my/custom/config.toml` is the path and name of your custom configuration file, you can start your sozu container with this in a volume to override the default configuration (note that only the directory path of the custom config file is used in this command):

    docker run -v /my/custom:/etc/sozu sozu

### Using sozu command line with the docker container

To use `sozu` CLI from the host with the docker container you have to bind `/run/sozu` with the host by using a docker volume:

    docker run -v /run/sozu:/run/sozu sozu

To change the path of the configuration socket, modify the `command_socket` option in the configuration file (the image sets it to `/run/sozu/sozu.sock`).

### Provide an initial configuration state

Sōzu can use a JSON file to load an initial configuration state for its routing. You can mount it by using a volume, you can start your sozu container with this in a volume (note that only the directory path of the custom config file is used in this command):

    docker run -v /my/state:/var/lib/sozu sozu

To change the path of the saved state file, modify the `saved_state` option in the configuration file (default value is `/var/lib/sozu/state.json`).

[cfg]: ../crates/bin/config.toml
[df]: ../Dockerfile

## Systemd integration

The repository provides a unit file [here][unit-file]. You can copy it to `/etc/systemd/system/` and invoke `systemctl daemon-reload`.

This will make systemd take notice of it, and now you can start the service with `systemctl start sozu.service`. Furthermore, you can enable it, so that it is activated by default on future boots with `systemctl enable sozu.service`.

`systemctl stop sozu.service` sends `SIGTERM` to every process of the unit, since the unit declares no
`ExecStop=`. The workers ignore that signal; the main process turns it into a soft stop, the same as
`sozu shutdown`: the workers stop accepting, finish their sessions, flush their logs and exit, then the
main process exits. A second `SIGTERM` while the workers still drain turns it into a hard stop, the
same as `sozu shutdown --hard`. A soft stop waits for sessions to end, and systemd bounds that wait:
once `TimeoutStopSec` (90 s by default, 45 s on Fedora) expires, it sends `SIGKILL` to the whole unit.
A stop lasts up to 5 seconds, or the `drain_timeout_seconds` of their listener, if HTTP/1.1
connections are idle between two requests at the stop or become so during it. That time has to stay below
`TimeoutStopSec`. New connections are refused while the stop waits.
Set `drain_timeout_seconds = 0` to close the idle connections at once, or run `sozu shutdown --hard`,
which cuts the requests under way too. See "Draining TCP and WebSocket sessions on soft stop" in
`doc/configure.md`.

Shutdown takes over replacements retained by worker upgrades. A replacement
that may be serving, including a legacy single-frame replacement, receives
the stop if its command channel is usable. A child retained after failed
batched listener setup goes straight to process exit verification, even if
its command socket is open. After serving workers finish draining, or once
the hard-stop orders settle or reach their deadline, the main waits up to
one `worker_timeout` (at least one second) to confirm each retained child's
exit. If exit remains unconfirmed, the command reports the worker ID and
the main keeps ownership of the child. A first `SIGTERM` logs the same
failure when there is no waiting client. `sozu shutdown --hard` can retry
reconciliation.

Shutdown also reports failure and keeps the main up when a `Stopped`
worker still has an unconfirmed exit. This can follow a failed termination
request to a child or a lost command link to an inherited worker. The failure
names the affected workers. Retry after the main has reaped an owned child.
On Linux a transferred worker pidfd can also confirm exit after a main
upgrade. Retry once the main has observed it. When the main has no way to
verify exit, use a controlled service restart through its supervisor.

A main that stays up after such a failure does not go back to normal: every
worker that it can reach was told to leave and stops listening, and `sozu
upgrade` is refused, with or without `--worker`. A worker whose exit is
unconfirmed can hold its own listening sockets until its process ends. A
shutdown also ends a worker upgrade that is under way. New clients are then
refused, whether or not the worker had begun to hand its listening sockets over.

Once the workers are gone, the main process still sends each command client
the responses it was owed, but waits for
them at most one `worker_timeout` (10 s by default): a client that holds unread bytes after that is
closed with a warning and the main process exits.

[unit-file]: ../os-build/systemd/sozu.service
