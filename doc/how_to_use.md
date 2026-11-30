# How to use Sōzu

> If you didn't take a look at the [configure documentation](./configure.md), we advise you to do so because you will need to know what to put in your configuration file.

## Run it

If you used the `cargo install` way, `sozu` is already in your `$PATH`.

    sozu start -c <path/to/your/config.toml>

However, if you built the project from source, `sozu` is placed in the `target` directory.

    ./target/release/sozu start -c <path/to/your/config.toml>

> `cargo build --release --locked` puts the resulting binary in `target/release` instead of `target/debug`.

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
executable path, use a command timeout long enough for the replacement to
prepare and activate:

```bash
sozu -c config.toml -t 30000 upgrade
```

Main-upgrade protocol v3, which 2.3.2 writes, transfers the command socket
clients, worker sessions, active and queued commands, worker-response
correlations, buffered IPC data and their existing monotonic deadlines to the
replacement main, as protocol v2 of 2.3.1 did, and adds the protected
health-check state (see
[Hot upgrade protocols and compatibility](#hot-upgrade-protocols-and-compatibility)).
Commands are continued from their saved state; they are not replayed. The
initiating CLI keeps its original connection and waits for one terminal response
from the new main.

The running main first probes the installed candidate. If the candidate does
not support the protocol the running main writes, the upgrade is rejected before
the current main gives up ownership. A running 2.2.1 main uses a separate legacy
import path described below; it cannot transfer pending control commands.

Before the handoff commits, a candidate failure is rolled back: the candidate
is reaped and the old main resumes. Once commit transmission starts, ownership
is irreversible. If activation then fails, the old main stays fenced to avoid
two processes executing or delivering the same command; recover with the
service manager. Signal the service unit during an upgrade instead of sending a
signal to a PID captured before the upgrade.

### Worker upgrades with many listeners

A hot worker upgrade transfers active HTTP, HTTPS, TCP and UDP listening
sockets with their kernel queues intact. Each SCM message is limited to 200
descriptors and a 4096-byte encoded manifest. With a new main and worker,
larger sets are transferred in batches while the old worker keeps listening.
The old worker releases its sockets after the main has received and validated
all batches. The main then has one `worker_timeout` (at least one second) to
forward the whole listener set to the replacement. If forwarding fails, the main
terminates the replacement and asks the original worker to rebind and activate
its listeners. Forwarding runs in the supervisor's control loop. While a
replacement stays connected without reading, management requests and timeouts
wait for that deadline; existing workers continue serving. The default
`worker_timeout` is ten seconds, and a larger setting lengthens that pause.

The single-message path remains compatible with older workers. An older
worker with a larger listener set keeps serving when a new main cannot
prepare a batched handoff. Use a controlled instance replacement or restart
to install the new worker on that first transition.

### First hot upgrade from 2.2.1

The replacement accepts the flat snapshot sent by release `2.2.1`
(`cd023104fab02084f948a93364315944748d74cd`) on Linux with `pidfd_open`
support (Linux 5.3 or later, permitted by the service's syscall policy).
It refuses a parent with PID 1: exiting a PID-namespace init would also kill
the replacement and workers. Containers must use a supervisor that survives
the old main, or use their normal container replacement procedure.
The first transition requires an idle control plane:

1. Suspend every producer of administrative commands, including controllers,
   health/status polling and event subscriptions. Let outstanding operations
   finish and close their command connections. Data-plane traffic may continue.
2. Install the replacement at the running main's executable path and run the
   **replacement CLI** with `sozu -c config.toml -t 30000 upgrade`. Keep the
   existing configuration until the main and all workers have upgraded.
3. Check the command's exit status, the published main PID, worker status and
   traffic. Resume controllers with fresh command connections only after
   verifying the result. Enable new features after all workers are replaced.

The legacy snapshot contains configuration, routing state, counters and worker
descriptors, but no client buffers, tasks or response correlations. The receiver
cannot prove that the old control plane is idle; the operator must establish
this precondition. Legacy worker-channel buffers are also absent: an asynchronous
worker event partially read by the old main can still be lost or leave its
channel out of frame. This bridge retains that v1 limitation; it does not offer
v2's lossless control-channel guarantee, even with administrative clients idle.
Worker upgrade failures must be investigated before the rollout is declared
complete. Use a controlled restart when that legacy limitation is unacceptable.
The old main returns its success response before it exits.
The replacement waits for that actual process to exit before using the shared
sockets, including the worker SCM channels. If this takes longer than
`worker_timeout`, it logs a diagnostic and keeps waiting without touching the
sockets or killing the old main. A CLI timeout is therefore an ambiguous result:
inspect the processes and logs before deciding on recovery or another upgrade.

**systemd limitation:** the legacy import refuses before acknowledgement when
`NOTIFY_SOCKET` is present. The shipped `Type=notify`/`NotifyAccess=main` units
can stop the service when the old main exits before accepting the new main's
identity. Use a controlled service restart for this first transition under
these units; unsetting `NOTIFY_SOCKET` is not a safe workaround. A hot transition
under systemd needs a separately verified supervision handoff. Other process
supervisors must also allow the replacement to outlive the original main.

A refusal leaves the old main serving, but 2.2.1 has already advanced its boot
generation and emitted a successful main-upgrade audit entry before asking the
replacement. Neither that entry nor the old main's first success response
proves that the replacement activated; verify its PID and worker results.

`sozu upgrade` upgrades the main and then all active workers, skipping workers
already draining or stopped. A worker failure makes the command exit nonzero
after collecting all worker results. This is a partial upgrade, not a rollback
of the main: inspect the reported worker IDs and retry or recover those workers.

### Hot upgrade protocols and compatibility

The handoff a running main sends to its replacement comes in three forms, and
the replacement is the process that has to understand it:

- **Legacy** (2.2.1): a flat snapshot with no protocol marker. A 2.3.2
  replacement reads it, under the idle-control-plane preconditions above.
- **Protocol v2** (written by 2.3.1): a 2.3.2 replacement reads it with its
  retained v2 reader.
- **Protocol v3** (written by 2.3.2): a 2.3.2 replacement reads it. A 2.3.2 main
  writes v3 only and never falls back to a v2 handoff, so a 2.3.1 replacement
  cannot read what it sends.

An absent protocol marker always means the 2.2.1 legacy form. Release 2.3.1 has
no protected health-check headers, so a v2 or legacy handoff holds none.

Protocol v3 transfers the protected health-check state of the main process: the
key that fingerprints header values and its epoch, and the values held in memory.
A 2.3.2 writer sends the complete possibly-sensitive snapshot over a dedicated
Unix socket as one bounded frame: no tempfile and no memfd, and it never falls
back to the v2 file transport. A 2.3.2 reader still accepts the v2 file input of
2.3.1 and the unmarked 2.2.1 legacy input. The fingerprints stay valid and the
probes keep their headers across the upgrade. The replacement does not read the `value_file` paths or standard input
again to compensate for the handoff. The key and the values live in the memory
of the running main, and a change to protected headers still in flight when you
upgrade must finish first: the main refuses the upgrade while a change fence or
an unresolved version exists.

What this means in practice:

- Finish and verify the 2.3.2 upgrade (main and every worker) before enabling
  `--header-file`; see
  [health_checks.md § Upgrades and rollback](./health_checks.md#upgrades-and-rollback).
- `sozu upgrade` is not a rollback to 2.3.1 once 2.3.2 runs: a 2.3.1 main cannot
  consume a v3 handoff, and a rollback is not transparent. Use a controlled
  restart from the configuration and saved state, after setting the protected
  health checks again without `--header-file` (or removing them) and removing
  their `headers` tables from the configuration file. A 2.3.1 peer ignores the
  unknown protobuf `headers` field and would probe without the headers, and the
  2.3.1 TOML parser does not understand the tables, so a configuration that
  still holds them fails to load.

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

In the restored-state case, an operator or controller must explicitly re-inject
the exact ordered protected values:

```bash
sozu -c config.toml cluster health-check set --id my-cluster --uri /health \
    --header-file Authorization=/run/secrets/sozu-probe-authorization
```

Include this step in the restart procedure of any cluster whose restored health
check sends headers, and check `sozu cluster health-check list` afterwards: the
epoch in the fingerprints must be the new one. See
[health_checks.md § After a cold restart](./health_checks.md#after-a-cold-restart).

## Run it with Docker

The repository provides a multi-stage [Dockerfile][df]. The builder stage is the official
`rust:1.95.0-alpine3.23` image, pinned by digest to the toolchain named in `rust-toolchain`,
and produces a statically linked musl binary; the runtime stage is a stable Alpine release
(`alpine:3.24` by default).

You can build the image by doing:

    docker build -t sozu .

There's also the [clevercloud/sozu](https://hub.docker.com/r/clevercloud/sozu/) image
following the master branch (outdated).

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

To build with another crypto provider (`crypto-ring` by default):

    docker build --build-arg CRYPTO_PROVIDER=crypto-aws-lc-rs -t sozu:main-aws-lc-rs .

### Using a custom `config.toml` configuration file

The default configuration for sozu can be found in `../os-build/docker/config.toml`.
If `/my/custom/config.toml` is the path and name of your custom configuration file, you can start your sozu container with this in a volume to override the default configuration (note that only the directory path of the custom config file is used in this command):

    docker run -v /my/custom:/etc/sozu sozu

### Using sozu command line with the docker container

To use `sozu` CLI from the host with the docker container you have to bind `/run/sozu` with the host by using a docker volume:

    docker run -v /run/sozu:/run/sozu sozu

To change the path of the configuration socket, modify the `command_socket` option in the configuration file (default value is `/var/lib/sozu/sock`).

### Provide an initial configuration state

Sōzu can use a JSON file to load an initial configuration state for its routing. You can mount it by using a volume, you can start your sozu container with this in a volume (note that only the directory path of the custom config file is used in this command):

    docker run -v /my/state:/var/lib/sozu sozu

To change the path of the saved state file, modify the `saved_state` option in the configuration file (default value is `/var/lib/sozu/state.json`).

[cfg]: ../bin/config.toml
[df]: ../Dockerfile

## Systemd integration

The repository provides a unit file [here][unit-file]. You can copy it to `/etc/systemd/system/` and invoke `systemctl daemon-reload`.

This will make systemd take notice of it, and now you can start the service with `systemctl start sozu.service`. Furthermore, you can enable it, so that it is activated by default on future boots with `systemctl enable sozu.service`.

`systemctl stop sozu.service` sends `SIGTERM` to every process of the unit, since the unit declares no
`ExecStop=`. The workers ignore that signal; the main process turns it into a soft stop, the same as
`sozu shutdown`: the workers stop accepting, finish their sessions, flush their logs and exit, then the
main process exits. A second `SIGTERM` while the workers still drain turns it into a hard stop, the
same as `sozu shutdown --hard`. A soft stop waits for sessions to end, and systemd bounds that wait:
once `TimeoutStopSec` (90 s by default) expires, it sends `SIGKILL` to the whole unit. Once the workers
are gone, the main process still sends each command client the responses it was owed, but waits for
them at most one `worker_timeout` (10 s by default): a client that holds unread bytes after that is
closed with a warning and the main process exits.

[unit-file]: ../os-build/systemd/sozu.service
