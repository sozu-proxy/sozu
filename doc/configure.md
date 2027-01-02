# Configure Sōzu

> Before a deep dive in the configuration part of the proxy, you should take a
> look at the [getting started documentation](./getting_started.md) if you
> haven't yet.

## Configuration file

> The configuration file uses the [.toml](https://github.com/toml-lang/toml)
> format.

Sōzu configuration process involves 3 major sources of parameters:

- The `global` section, which sets process-wide parameters.
- The definition of the protocols like `https`, `http`, `tcp`.
- The clusters sections under: `[clusters]`.
- The frontends that several clusters share, if any: `[[frontends]]`, see [Sharing the requests of
  a frontend between clusters](#sharing-the-requests-of-a-frontend-between-clusters).

A file can be valid and still hold something to look at, such as a key that
has no effect or a limit that is easy to misread. Sōzu logs a warning for each
when it starts, and when `sozu reload` makes it read a file. `sozu config
check` writes the same warnings on its standard error, one per line after
`warning: `, and still finds the file valid. The other `sozu` commands read the
file to find the command socket and do not repeat them.

An unknown key in a table refuses the file. At the top level, before the first
table header or as a header of its own, it gives such a warning instead.

**The next major version of Sōzu will refuse a file with a key that does
nothing**: an unknown key at the top level, a `certificate` without its `key` or
the reverse, a key of another protocol, such as `required_auth` on a `tcp`
frontend, or `cipher_suites` on a listener. Until then such a file loads, and the
warning about each of these keys ends with that announcement. Before that version,
run `sozu config check`, then remove each key that it names, or write it where
Sōzu reads it.

### Entries that Sōzu leaves out

Some errors do not stop Sōzu. It leaves the entry out, writes one line at `warn` in
its log, and serves the rest: a frontend whose route another frontend already has, a
hostname that the router refuses, such as `.example.com`, a private key that does
not go with its certificate, an answer page that does not compile. **If that entry
protects a path, the path is open.**

`sozu config check` runs each entry through what a start runs it through. It names on
the standard error each one that would be left out, and fails:

```
frontend guard/example.com (prefix '/admin') on 0.0.0.0:80: cluster app already has this route
TCP frontend db-2 on 0.0.0.0:5432: cluster db-1 already has this route
```

- Two frontends have the same route when their address, hostname, path, method and
  header predicates are the same, whatever the case of the hostname and whatever their
  `position`. A `tcp` frontend without `hostname` and a `udp` one have only an address.
- Sōzu keeps the first one: it reads the clusters in the order of their ids, and the
  frontends of a cluster in the order of the file. The `[[frontends]]` of the top level come
  last, in the order of the file. To protect a route that is already
  there, change that frontend, or give the new one a more precise route.
- A frontend that [several clusters share](#sharing-the-requests-of-a-frontend-between-clusters)
  is named with all of them, `blue,green/example.com`, and holds its route for each.
- When the second frontend has the same cluster and the same settings, nothing is lost:
  the check names it in a `warning:` line, and the file stays valid.
- What goes with an entry is not named: the frontends of a listener that is left out,
  the backends of a cluster.

The check knows the file alone. It does not see what `saved_state` holds, whether an
address is free, or whether a backend answers.

### Reloading the file

`sozu reload`, which `systemctl reload sozu` runs, makes the main process read
again the file it was started with, and the files that it names: certificates
and keys, client CAs and CRLs, answer pages. The host names of the backends are
resolved again. `sozu reload --file <path>` reads that file instead.

A file that does not load changes nothing: a syntax error, a CRL that cannot be
read or a name that does not resolve fails the command with a non-zero exit
status and the reason, and the proxy keeps the configuration it runs.
`sozu config check` finds the same errors beforehand, and those of the
[previous section](#entries-that-sōzu-leaves-out).

The main process answers no other command while it reads the files and resolves
the names. When that takes longer than `ctl_command_timeout` (30 seconds by
default), `sozu reload` fails with a timeout although the reload goes on: raise
that key, or give the command a longer `--timeout`, in milliseconds.

A reload sends the listeners and the clusters of the file, with their frontends and
their backends. It removes nothing that the file no longer holds. It changes nothing in
a running listener but its client authentication (see "Refreshing CRLs and CAs"). An
`http` or `https` frontend that differs in the file is replaced (see
[below](#frontends-on-a-reload)); a `tcp` or `udp` one that is already there is left as
it is. The global parameters keep the values they had at the start, except that
`disable_cluster_metrics = true` in the file that is read also applies to the running
workers.

`sozu reload --file <path>` does not change which file a plain `sozu reload`
reads. A plain `sozu reload` that follows it applies the file of the start
again: the clusters of that file, and their `http` and `https` frontends, take back the
settings they have there, and the clusters that only `<path>` holds stay. One case
differs. If a health check in
`<path>` has a header with a `value_file`, that file becomes the configuration
in use once the workers have confirmed the headers: a plain `sozu reload` then
reads `<path>`, and a worker started later takes its global parameters from it.

#### Frontends on a reload

For each `http` and `https` frontend of the file, named by its address, hostname, path,
method and header predicates, a reload does this:

| The running Sōzu has                              | The reload                                                       |
|---------------------------------------------------|------------------------------------------------------------------|
| no such frontend                                  | adds it                                                          |
| the same one                                      | sends nothing                                                    |
| one with other settings, or on another cluster    | replaces it (see [Replacing a frontend](#replacing-a-frontend))  |
| one at another `position`                         | leaves it as it is, its other settings included, and says so     |

- **The file wins over a command.** A change that a command made to a frontend of the
  file is lost at the next reload. **A `required_auth` that only a command added is
  dropped, and the frontend is open again**, whatever the reload was for: a new CRL, a
  new backend. Write in the file what must stay. A frontend that the file does not
  declare is left alone.
- **A changed position is not applied.** The client and the log, at `warn`, get
  `Skipping a frontend of <address> (cluster <id>) whose position changed in the file`.
  The rest of the file is applied, except what the next point says, and the reload
  succeeds. Remove the frontend and reload, or stop Sōzu and start it again.
- **A reload that skips a frontend opens nothing by a replacement.** The skipped one, for
  its position or because it is not valid, may be the one that protects a path. The
  reload then holds back every replacement that could open a path: a protected frontend
  that opens or whose priority falls, and an open one whose priority rises. It succeeds,
  and says so for each at `warn` and to the client:
  `Holding back the change of a frontend of <address> (cluster <id>)`. Fix the skipped
  frontend, then reload again. A frontend that the file adds is not held back.
- **A frontend declared twice in the file** keeps its first declaration, in the order in
  which the clusters are sent, that of their ids. The other one is skipped with a warning.
  If the first one is not valid, a route that Sōzu does not have yet takes the second
  one, and a route that it has keeps what it has.
- **The order.** The replacements come after everything else in the file, so a route that
  moves to a new cluster finds its backends there. The replacements that could open a
  path go last. Apart from that, they follow the order of the file. A request that the
  frontends refuse before the reload and after it is thus refused after each replacement
  too. "Refuse" here means that the request is not forwarded without credentials: the
  frontend has `required_auth`, a `redirect` other than `forward`, or no cluster. The
  settings of the cluster, `https_redirect` included, do not count.
- **A reload is not atomic.** Each frontend changes at once, and several do not change
  together: requests are routed between two orders. **A new open frontend can answer
  before the ones that protect its path are in place**, because the frontends that the
  file adds come before any replacement, in the order of the file, and it does so for
  good if the reload skips the one that protects. A replacement that a worker refuses
  does not stop the next ones either. If a path depends on it, make two reloads: the
  first with what protects, and the second, once the first succeeded and skipped nothing,
  with what opens.
- **Equal priorities.** Between two frontends of one priority, when nothing else decides,
  the first to arrive answers in `PRE` and `POST`, and in `TREE` it is often the last:
  two `PREFIX` rules of the same length, one with a `method` and one without, for
  example. A start has them arrive by cluster id, then by their order in the file, and
  those that several clusters share after all the others. In a
  reload, a frontend whose priority changed arrives after those that already have the new
  one, and the replacements that could open a path arrive after the others. So a reload
  can leave **an open frontend to answer where a start would have the protected one
  answer**. In `TREE`, it takes an open one that arrives after the protected one, because
  it rises to the new priority of the protected one, or because the protected one had
  that priority already. In `PRE` and `POST`, it takes a protected one that arrives after
  the open one. Nothing warns of it: give different priorities to an open frontend and to
  the one that protects its path.

The last answer of `sozu reload` and the log, at `warn`, say how many frontends the
reload replaces. The answer also counts those skipped for their position and those held
back.

**When a replacement fails, the reload fails**, like for any other order of the file.
The other orders stay applied, and the old frontend comes back if no worker took the new
one. The [protected health check headers](health_checks.md) of the file are applied only
once everything else succeeded, so they are not changed by that reload.

A worker that predates the replacement orders does not answer them. The reload then
fails after its timeout, `worker_timeout` plus 10 milliseconds for each order and at most
ten times `worker_timeout`, and that worker keeps the old frontend. Upgrade every worker
first. **Another reload does not repair a worker that missed a replacement**, because the
main process already has the frontend of the file: restart that worker
(`sozu upgrade --worker <id>`).

### Global parameters

Parameters in the global section allow you to define the global settings shared
by the main process and workers (like the log level):

| parameter                     | description                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | possible values                           |
| ----------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------- |
| `saved_state`                 | path from which sozu tries to load its state at startup. A relative path starts from the directory of the configuration file. Sōzu creates the file, empty and readable by its owner only, if it is missing when it starts or when `sozu reload` reads the configuration file; the other `sozu` commands do not. What a start keeps of it when a worker dies or stays silent: [below](#when-a-worker-does-not-answer-at-the-start)                                                                                                                                                                                                                                                                                                         |                                           |
| `automatic_state_save`        | if `true`, writes the state to the file of `saved_state` each time a client changes it, so that the next start has the change: see [Saving the state after each change](#saving-the-state-after-each-change). Refused at config-load without `saved_state`. Defaults to `false`                                                                                                                                                                                                                                                                                                                                                                                                                                                            | `true`, `false`                           |
| `log_level`                   | what is written to `log_target`: a level, `off` for nothing, or filters on the modules, such as `error,sozu_lib::protocol::mux=debug`. The longest module name that matches a line decides, in whatever order they are written. A level that Sōzu does not know logs every line, and a filter that it cannot read is ignored: Sōzu warns of both at startup and in `sozu config check`. The environment variable `RUST_LOG`, when it is set, takes the place of `log_level`                                                                                                                                                                                                                                                                | `debug`, `trace`, `error`, `warn`, `info` |
| `log_target`                  | possible values are                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | `stdout`, `udp://<ip>:<port>`, `tcp://<host>:<port>`, `unix://<path>`, `file://<path>` |
| `log_colored`                 | emit ANSI colour codes on the main log stream. Only honoured when `log_target` is `stdout` (tcp / udp / unix / file sinks ignore this flag). Defaults to `false`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | `true`, `false`                           |
| `access_logs_target`          | possible values are (if activated, sends access logs to a separate target)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | `stdout`, `udp://<ip>:<port>`, `tcp://<host>:<port>`, `unix://<path>`, `file://<path>` |
| `access_logs_format`          | wire format of access logs. Defaults to `ascii`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | `ascii`, `protobuf`                       |
| `access_logs_colored`         | emit ANSI colour codes on access logs. Only honoured when the access-log target is `stdout`. If unset, inherits `log_colored`. Defaults to `false`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | `true`, `false`                           |
| `command_socket`              | path to the unix socket command                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |                                           |
| `command_socket_mode`         | permission bits of the command socket, as an octal string: `"0660"` or `"660"`, at most `"0777"`. Setuid, setgid and sticky bits, non-octal digits, and a mode without owner read and write (such as `"0066"`, which would lock out the proxy's own user) are rejected at config load (`ConfigError::InvalidCommandSocketMode`); a TOML integer fails earlier, as a TOML type error (`ConfigError::DeserializeToml`). Defaults to `"0600"`, the proxy's own user only. Connecting requires write permission, so a group needs `rw` (`0660`). A client that can connect to the command socket can drive the proxy (listeners, routes, certificates, backends, shutdown, upgrade) and thereby use what Sōzu's processes may do, as root in the default deployment: bind any port, serve under any certificate it supplies, and reach as a backend any address or Unix socket the workers can connect to. Admit only accounts trusted with that: `0660` with a dedicated group limits it to chosen users, `0666` opens it to every local account. What such an account does not get is a file of its choice opened with the rights of the main process: unless the client is root or the user Sōzu runs as, `state save`, `state load` and `reload --file` are confined, see [who may name a file](configure_cli.md#who-may-name-a-file). Nor does it get the private keys of the certificates: the lists that it asks for say `[redacted]` in their place. Sōzu sets the mode only; give the socket its group outside Sōzu, with a setgid parent directory or `chgrp` after each start. When `command_allowed_uids` is set, it must also list the added users. The added user also needs search (`x`) permission on every parent directory of the socket. Its `sozu` client loads the whole `-c` configuration, including every TLS certificate and key path, and fails on an unreadable one before touching the socket: give that user a minimal configuration holding only `command_socket` (plus `command_buffer_size` / `max_command_buffer_size` when not default) pointing at the same socket. Applied once, when `sozu start` creates the socket and before anybody can connect to it: a main upgrade and a configuration reload keep the socket and its mode, so a change takes effect at the next restart. | `"0660"` |
| `events_socket`               | path of a dedicated, **read-only** unix socket on which the main process publishes one message per backend state change (`BACKEND_DOWN`, `BACKEND_UP`, `HEALTH_CHECK_HEALTHY`, `HEALTH_CHECK_UNHEALTHY`, `NO_AVAILABLE_BACKENDS`, `CLUSTER_RECOVERED`). Absent disables the feature entirely, and is the default; every other `events_socket_*` key is then refused at config load, so a typo in this path cannot leave the feature silently off while its tuning is accepted. The message is `BackendEvent` in `crates/command/src/command.proto`, wrapped in the same `Response` envelope and the same length-prefixed framing the command socket uses, so `sozu-client` reads it unchanged. It carries the cluster, the backend, the reporting worker id, a strictly increasing `sequence`, a timestamp, and **the cluster's tags folded from its frontends** (the view `sozu cluster tags` prints: a key keeps every distinct value it takes, since two frontends of one cluster may disagree). `SubscribeEvents` on the command socket keeps working unchanged and still carries the plain, tagless `Event`. Nothing on this socket can change the proxy: a consumer that only wants backend health no longer needs a command-socket connection, which can also mutate the configuration. Resolved relative to the configuration file's directory, exactly like `command_socket`, and it may not resolve to the same path (both are unlinked before `bind(2)`, so one would destroy the other). Note the whole path must stay under `SUN_LEN` (~108 bytes) or `sozu start` refuses. **Delivery is at-most-once per reader**: see `events_socket_queue_size`. | `"/run/sozu/events.sock"` |
| `events_socket_mode`          | permission bits of the events socket, as an octal string, same spelling rules as `command_socket_mode`. Defaults to `"0600"`. **Stricter than `command_socket_mode` on purpose: any "other" bit is refused**, so `"0644"` is valid for the command socket and invalid here. This socket publishes cluster ids and access-log tags, which Sōzu otherwise redacts from its own error text (it logs only tag counts and lengths), so a world-readable socket of exactly that material should not be expressible by accident; widen access with a group bit (`"0640"`, `"0660"`) and give the socket its group outside Sōzu, as for the command socket. Applied once, when the socket is bound. | `"0640"` |
| `events_socket_queue_size`    | events held for one reader that has stopped draining, before the publisher starts dropping. A stuck reader must never hold up the main process, so beyond this bound new events are **dropped and counted** (`events_socket.dropped`, plus one log line per episode) and the reader stays connected and resumes when it drains. Alert on that counter: it is how loss becomes visible. Size it with **workers** in mind rather than events — `NO_AVAILABLE_BACKENDS` and `CLUSTER_RECOVERED` are worker-local transitions, so a flapping cluster emits them once per worker, and a cluster losing N backends emits N `BACKEND_DOWN` plus N `HEALTH_CHECK_UNHEALTHY` per worker. At 16 workers the default buys roughly 32 flaps of headroom. In `1..=1000000`, default `1024`. | `4096` |
| `events_socket_max_readers`   | readers admitted on the events socket at once; beyond it a connection is accepted and immediately closed, so the peer sees EOF rather than a silent backlog. In `1..=256`, default `8`. Each reader owns a channel whose buffer may grow to `max_command_buffer_size`, with its queue behind that, so the two add up per reader: Sōzu warns at startup when `events_socket_max_readers * (max_command_buffer_size + queue budget)` becomes large. | `4` |
| `events_socket_allowed_uids`  | optional allowlist of POSIX UIDs permitted to connect to the events socket, checked at `accept(2)` via `SO_PEERCRED`. Omitted lets every peer the socket mode admits connect, which is the default. Unlike `command_allowed_uids` this is an *accept-time* gate, because a read-only socket has no request layer to gate instead. An empty list is refused, since it would mean nobody. A peer whose credentials cannot be read is refused while a list is set. Refusals increment `events_socket.refused`. | TOML array of integers, e.g. `[1000]` |
| `events_socket_allowed_gids`  | the same gate on the peer's primary GID. Both lists, when set, must admit the peer. | TOML array of integers, e.g. `[1000]` |
| `command_buffer_size`         | initial size, in bytes, of a command channel's two buffers, and the size a grown one shrinks back to. Must not exceed `max_command_buffer_size`; config load is rejected otherwise (`ConfigError::CommandBufferSizeExceedsMax`, sozu-proxy/sozu#1416). It sizes the supervisor↔worker channels and the end of the command socket that a `sozu` command holds, but **not** the main process's end: `CommandHub::register_client` passes `CLIENT_CHANNEL_INITIAL_BUFFER_SIZE` (4096 bytes) instead, which no key configures — see `doc/configure_admin_ops.md` §5.2. Only `max_command_buffer_size` applies there, and below 4096 it clamps: `Channel::new` starts the channel at that ceiling, with a warning, never above. Defaults to `1000000`              |                                           |
| `max_command_buffer_size`     | ceiling every command channel buffer may grow to by doubling, **and** the bound a peer-declared message length is rejected against. Unlike the row above, it applies to all three channel kinds — the main process's command-socket client channels included. Defaults to `2000000`. `sozu state load` and the boot-time `saved_state` load read a record of up to six times this size (never below 1.2 MB): that is the longest JSON of an order that the channels take, an HTTPS listener with its client CA and CRL contents included.                                                                                                                                                                                                                                                                                                                                                                                                                                                        |                                           |
| `worker_count`                | number of workers                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |                                           |
| `worker_automatic_restart`    | if activated, workers that panicked or crashed are restarted (activated by default). When a worker cannot start, the next one waits for a second, then twice as long each time, up to 30 seconds                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |                                           |
| `worker_timeout`              | maximum time (in seconds) the main process waits for a worker reply before marking it `NotAnswering`, and, once the main process is stopping, how long it keeps waiting for a command client to read the responses it was owed before closing that client (at least one second). Defaults to `10`. The load of the configuration file and of `saved_state` has more time: see [below](#when-a-worker-does-not-answer-at-the-start)                                                                                                                                                                                                                                                                                                         | seconds                                   |
| `disable_cluster_metrics`     | if `true`, the workers keep no metric of a cluster nor of a backend in memory, and `sozu metrics get` shows none. Each worker applies the key when it starts, the replacement of a dead one included. What goes to statsd does not change: the `detail` key of [`[metrics]`](#metrics) decides it, and `process` drops the cluster and the backend. `sozu metrics enable` and `sozu metrics disable` change it for the workers that run, and a worker started later applies the key again. A `sozu reload` of a file where the key is `true` applies it to the workers that run. After a `sozu reload` of a file where the key is back to `false`, they keep these metrics again only once `sozu metrics enable` is sent. In both cases a worker started later can still apply the previous value: restart Sōzu to change the key for all of them. Defaults to `false` | `true`, `false`                           |
| `handle_process_affinity`     | pin each worker to one of the CPUs the main process may run on, Linux only ([details](#cpu-affinity-of-the-workers)). Defaults to `false`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |                                           |
| `max_connections`             | maximum number of simultaneous frontend connections per worker. `0` does not mean unlimited: the worker would close every connection, so it is refused at load in a file with an HTTP, HTTPS or TCP listener (UDP flows do not count, but the value caps an automatic `max_flows`). A connection counts from the moment it is accepted, whether or not its client has sent anything yet. It is one of three caps on the accept gate, with the slab and the buffer pool (`max_buffers`); the first one reached closes the gate, and at the defaults the pool is reached first. A connection whose client has sent nothing is evicted to make room for a new one once the worker is full, see `evict_on_queue_full` |                                           |
| `max_buffers`                 | maximum number of buffers used for proxying. A session holds two of them before it can serve anything: a plain HTTP or TCP connection takes them when it is accepted, an HTTPS one (or an HTTP one that expects a PROXY header or sniffs an h2c preface) when that first stage ends. The pool therefore backs `max_buffers / 2` sessions, and a worker refuses new connections (it closes its accept gate and counts `listener.connection_capped`) once fewer than two buffers are free, whatever `max_connections` allows: at the defaults, 1000 buffers back 500 sessions against a `max_connections` of 10000. The lowest value is therefore `2`: `1` is refused at load in a file with an HTTP, HTTPS or TCP listener, and `0` in any file, since a worker cannot start without a buffer. An HTTP/2 connection, to a client or to a backend, holds one more buffer of its own, so `2` serves HTTP/1.1 and TCP only. The pool starts with `min_buffers` buffers and doubles each time it runs out, up to this value. When the system refuses it the memory first (`RLIMIT_DATA`, strict overcommit), the worker logs an error and does with the buffers it has. It is also the real bound on the stale-upstream replay captures: a capture lives only on a request stream and `Stream::new` performs exactly two `BufferSource::checkout` calls, each served by the worker's `Pool`, so at most `(max_buffers / 2) * buffer_size` bytes of captured request exist at once, on the global allocator, where no buffer accounting sees them. At the defaults (1000, 16393) that is ~8.2 MB carried; the obvious `max_connections * buffer_size` estimate gives ~160 MB, wrong by 20x. A worker-wide ceiling of 512 armed captures makes that heap a constant instead, ~16.8 MB allocated at worst, however high this value is raised. See "Capture budget" |                                           |
| `min_buffers`                 | number of buffers preallocated for proxying, `0` for none. The pool then grows on demand, up to `max_buffers`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |                                           |
| `buffer_size`                 | size, in bytes, of requests buffer used by the workers. Must be at least 16393 for HTTP/2 (16384 max frame size + 9 byte frame header). The head of an HTTP/1.1 message, its first line and its headers, must fit in it: a request with a larger one is answered `413`, and a response with a larger one is replaced with a `507`. A buffer is cleared, every byte of it, each time it goes back to the pool, so that no session finds the bytes of the one before it; a buffer therefore keeps its whole size resident once it has served a session, and a worker's pool keeps as many buffers resident as it once had in use at the same time, at most `max_buffers * buffer_size` (16.4 MB at the defaults) | |
| `slab_entries_per_connection` | how many slab entries each `max_connections` reserves. Defaults to 4 (1 frontend + up to 3 backend H2 connections). Raise for fan-out topologies that exceed 4 backends per session; clamped to [2, 32]. Slab capacity starts at `10 + slab_entries_per_connection * max_connections`. Listener headroom is reserved above it in powers of two (1, 2, 4, …), independently from the session allocation; listener slots are not charged to `max_connections`, nor are those of UDP flows, which `max_flows` bounds.                                                                                                                                                                                                              | integer 2-32                              |
| `splice_pipe_capacity_bytes`  | requested kernel-pipe capacity, in bytes, per `splice(2)` direction on `Protocol::TCP` listeners (Linux only, requires the `splice` cargo feature). Omitted or `None` keeps the kernel default of 64 KiB. Applied via `fcntl(F_SETPIPE_SZ)` per pipe at session start; the kernel rounds up to a page boundary and clamps at `/proc/sys/fs/pipe-max-size` (default 1 MiB unprivileged; CAP_SYS_RESOURCE goes higher). The realised capacity is read back via `fcntl(F_GETPIPE_SZ)` and used as the per-call `len` for `splice_in`. Larger values amortise syscalls and reduce wakeups for bulk-transfer workloads at the cost of per-session pinned memory; raise `/proc/sys/fs/pipe-max-size` first if you want above 1 MiB without root. | integer (bytes), e.g. `262144`            |
| `command_allowed_uids`        | optional allowlist of POSIX UIDs permitted to invoke command-socket requests (PR #1209). Omitted or `None` lets every process the socket mode admits (`command_socket_mode`: the same UID by default, plus the socket's group or every account with a wider mode) send any request. When set, every request from a UID outside the list is rejected, reads included — e.g. `[<operator_uid>]` even when other same-UID daemons coexist (CI runners, monitoring scrapers). Rejected requests appear in the audit trail, one line a minute at most for the same UID and the same request, and increment `config.request_refused` ([refused requests](observability.md#refused-requests)).                                                                                                                                                                                                                                                                                                                                                          | TOML array of integers, e.g. `[1000]`     |
| `ctl_command_timeout`         | maximum time (in milliseconds) the command line will wait for the next message of the main process, `0` disables it; a soft `shutdown` ignores it and waits for the drain. Keep it longer than twice `worker_timeout`, so that the main process has the time to tell which worker did not answer. Defaults to `30000`                                                                                                                                                                                                                                                                                                                                                                                                                      | milliseconds                              |
| `pid_file_path`               | path of a file that holds the pid of the main process. When the key is absent, the path is the value of the `SOZU_PID_FILE_PATH` environment variable when Sōzu was built, for a package that sets it, and otherwise no file is written. Sōzu does not start if it cannot write the file                                                                                                                                                                                                                                                                                                                                                                                                                                                   |                                           |
| `front_timeout`               | maximum time of inactivity for a front socket (seconds). Defaults to `60`. On an HTTP/1.1 frontend it also bounds a request's whole backend connection failover; see "Backend connection failover". While a response is in progress and the client has taken every byte so far, the client is waiting on the backend: this timeout then leaves the response to `back_timeout` instead of cutting it (#1906). A client that stops reading is closed too, once it has taken nothing, during a whole `front_timeout`, of the output Sōzu holds for it. What an HTTP/1.1 client sends behind a complete request is not activity until the response has ended. On a TCP listener, and after a WebSocket upgrade, `front_timeout` and `back_timeout` form one idle timeout: a byte received from either side restarts both, and the shorter one closes the connection. To keep idle connections longer, raise both. An idle HTTP/2 client is told with a `GOAWAY(NO_ERROR)` before its connection ends: see "End of an idle HTTP/2 connection".                                       |                                           |
| `back_timeout`                | maximum time of inactivity for a backend socket (seconds). Defaults to `30`. Can be overridden per listener. While Sōzu still holds response bytes the client has not taken, it stops reading the backend itself: this timeout then leaves the response to `front_timeout` instead of cutting it, so a slow client is never charged to the backend (#1906). It is also how long a backend connection waits for its next request before Sōzu closes it, see "Shared backend connections"; the session of a client goes on meanwhile, and keeps a connection that only this client may use as long as it lasts. On a TCP listener, and after a WebSocket upgrade, the shorter of `front_timeout` and `back_timeout` applies: see `front_timeout`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | seconds                                   |
| `connect_timeout`             | maximum time to establish a backend connection (seconds). Defaults to `3`; on expiry an HTTP request fails over to another backend while `max_connection_attempts` lasts, a TCP session is closed; either way the timeout is counted against the backend |                                           |
| `max_connection_attempts`     | how many backend connections a request may try, the first included, before it is answered `503` (HTTP) or closed (TCP). A failed connection — refused, timed out on `connect_timeout`, or reporting a socket error — is counted against its backend and the request goes to another backend while attempts remain. Defaults to `5` (the hard-coded `CONN_RETRIES` of earlier versions allowed `3`). Must lie in `1`-`255`; a value outside it is rejected at config-load time. Each cluster may override it, and `sozu connection-attempts set` changes it on running workers. See "Backend connection failover". | integer (1-255, default 5)                |
| `accept_queue_timeout`        | maximum time (in seconds) a TCP connection stays in sozu's accept queue before being dropped. Defaults to `60`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | seconds                                   |
| `request_timeout`             | maximum time an HTTP/1.1 client gets to send the head of a request (seconds). Defaults to `10`. It runs from the start of the connection (the end of the handshake over TLS) for the first request, and from its first byte for a later one. The bytes of the head do not push it out: a head that is not whole by then is answered `408` and the connection closed. Between two requests, and between two bytes of a body, `front_timeout` applies                                                                                                                                                                                                                                                                                        |                                           |
| `zombie_check_interval`       | duration between checks for zombie sessions                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |                                           |
| `evict_on_queue_full`         | evict the least-recently-active sessions when the worker is full (`max_connections` reached, slab at capacity, or the buffer pool unable to back one more session), making room for new accepts. Sessions whose client has not sent a single byte yet are evicted first, oldest first, and are evicted **even with this knob at `false`**: they have asked for nothing, so closing one loses no request, and leaving them alone is what let a source holding silent connections lock a worker out (sozu-proxy/sozu#1960). A session accepted during the current event-loop turn is never evicted, since it has not yet had a poll to show its first bytes; a plain TCP session never counts as silent, since its backend may speak first. This knob governs only the sessions that have sent something, and takes them only once no silent session is left, not even one accepted during the current turn: the new connection then waits for the next turn, which the worker runs at once. One exception, with this knob: a silent session accepted less than 100 ms ago, whose client may be about to send its request, keeps its place, and the least recently active session goes instead. The worker does this for at most one session in ten of what it can hold (see below), so that connections that never send a byte cannot push out the clients that do; past that, the oldest silent one goes first again. Defaults to `false`: during a DDoS the existing connections are more likely to be legitimate clients than the queued ones, so refusing new accepts is the safer mitigation. Enable when overload is dominated by normal traffic spikes. Only sessions that hold what the worker lacks are evicted: when the buffer pool is what ran out, a connection still in its TLS handshake, which holds no buffer, is not. The worker also looks for sessions to evict when its accept gate is already closed and clients wait behind it, at most four times a second. Silent sessions also give their buffers back when the pool runs short under a client that was already accepted and needs more: one that ends its TLS handshake or its PROXY header, which is when it takes its first buffers, one that opens an HTTP/2 stream, or one whose request opens an HTTP/2 connection to a backend. With this knob, a client whose session holds no more buffers than a new one may also take those of the least recently active sessions, as a new connection does. Each eviction round closes 1% of what the worker can hold (the lower of `max_connections` and `max_buffers / 2`), at least one session. Triggers a config-load `warn!` when that capacity is below 100, because the batch then clamps to 1 (so the per-round share grows). | `true`, `false` (default: `false`)        |
| `activate_listeners`          | automatically start listeners                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |                                           |
| `max_connections_per_ip`      | global default per-(cluster, source-IP) connection limit. `0` disables the feature (default). The source IP is taken from the parsed PROXY-protocol header when present, else `peer_addr`. A PROXY-v2 header carrying the `LOCAL` command (ver/cmd `0x20`) describes a connection the upstream proxy originated itself, so its address block is discarded per the HAProxy PROXY protocol specification §2.2 — a `LOCAL` header may legally carry a populated address block, and honouring it would let any peer choose the counter it is charged against. A TCP listener then charges the connection to `peer_addr`; an HTTP or HTTPS listener with `expect_proxy = true` closes the session at the expect upgrade instead (`HttpSession::upgrade_expect` in `crates/proto/src/http.rs`, `HttpsSession::upgrade_expect` in `crates/proto/src/https.rs`), so it never reaches a counter at all — which was already the outcome for the `AF_UNSPEC` block HAProxy actually emits, so only a forged populated block changes behaviour. HTTP/HTTPS clients hitting the limit receive `429 Too Many Requests`; TCP clients see a graceful FIN. Each cluster may override via its own `max_connections_per_ip` field (`None` inherits, `Some(0)` is explicit unlimited, `Some(n > 0)` overrides). Counters are kept per `(cluster_id, source_ip)`, so two clusters never share a counter. Turning the default off on a running worker, with `sozu connection-limit set 0`, forgets no open connection: a cluster with its own limit goes on counting them. This global default does not apply to UDP listeners; only a cluster's own `max_connections_per_ip` limits UDP flows (see "UDP clusters").                                                                                                                                                                                                 | integer (0 = unlimited)                   |
| `retry_after`                 | global default `Retry-After` header value (seconds) for HTTP 429 responses. `0` omits the header — `Retry-After: 0` invites an immediate retry that defeats the limit. Each cluster may override. TCP listeners ignore this value (no HTTP envelope).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | integer (0 = omit)                        |
| `max_connections_per_subnet`  | global default per-(cluster, source-SUBNET) connection limit. `0` disables the feature (default), which leaves the per-IP behaviour above strictly unchanged. This is a **second, independent** counter standing beside `max_connections_per_ip`, not a replacement for it: the per-IP cap serves the API-gateway case (one abusive client on one address), the per-subnet cap serves the denial-of-service case, where an attacker holding a routed prefix — an ordinary residential IPv6 `/64` — defeats a per-address counter outright by taking a fresh address for every connection ([#1270](https://github.com/sozu-proxy/sozu/issues/1270)). Both gates are consulted and **both must admit**, so `max_connections_per_ip = 10` together with `max_connections_per_subnet = 100` expresses "10 per IP **and** 100 per subnet". Source IP selection, cluster overrides, and reject behaviour (429 for HTTP/HTTPS, graceful FIN for TCP) are identical to the per-IP cap. Counters are kept per `(cluster_id, masked_source_ip)`, so two clusters never share a counter. As for the per-IP cap, turning the default off forgets no open connection. As for the per-IP cap, this global default does not apply to UDP listeners. | integer (0 = unlimited)                   |
| `subnet_ipv4_prefix`          | IPv4 prefix length, in bits, that defines a "subnet" for `max_connections_per_subnet`. Valid range `0`-`32`; a value outside it is **rejected at config-load time**, never silently clamped. Defaults to `32`, which masks nothing — so enabling only `max_connections_per_subnet` yields a per-address counter rather than a surprising aggregation. **`24` is the recommended starting point** for a public-facing listener. Boot-time only: changing a mask would re-key every live counter, so it takes a restart and there is no runtime setter for it. | integer (0-32, default 32)                |
| `subnet_ipv6_prefix`          | IPv6 prefix length, in bits, for the same counter. Valid range `0`-`128`, rejected outside it. Defaults to `128`, which masks nothing. **`56` is the recommended starting point** — it is what the reporter of [#1270](https://github.com/sozu-proxy/sozu/issues/1270) recommends in the equivalent Caddy module's documentation, and it groups a residential allocation without merging unrelated subscribers the way a shorter prefix would. An IPv4-mapped IPv6 source (`::ffff:a.b.c.d`, what a dual-stack `[::]` listener reports for an IPv4 client) is canonicalised to its IPv4 form **first** and masked with `subnet_ipv4_prefix` instead, so IPv4 clients are not all collapsed into a single `::/56` bucket. Boot-time only, as above. | integer (0-128, default 128)              |

A worker reads what its peers sent before it judges their `front_timeout`,
`back_timeout`, `connect_timeout` and `request_timeout`, so a pause of the worker does
not cut a peer that spoke in time. A silent peer is cut by the first turn of the loop
whose wait for events began after that date. It is cut later only while more than 1024
sockets of the worker are ready at every turn of its loop, which serves 1024 of them:
the worker then goes round all its sockets before it judges, for less than a second and
a half, plus what two of these turns last beyond half a second. The idle timeout of a
UDP flow is put off in the same way while its listener has more datagrams to read than
one turn takes. See "A deadline is judged after a wait" in [the lifetime of a
session](./lifetime_of_a_session.md).

_Example:_

```toml
command_socket = "./command_folder/sock"
saved_state = "./state.json"
log_level = "info"
log_target = "stdout"
command_buffer_size = 16384
worker_count = 2
handle_process_affinity = false
max_connections = 500
max_buffers = 500
buffer_size = 16393
activate_listeners = true
```

#### Saving the state after each change

With `automatic_state_save = true`, the main process writes its state to the
file of `saved_state` after each order that changes a listener, a cluster, a
frontend, a backend, a certificate or a health check, whether it comes from the
command line or from a connector, and after `sozu state load` and `sozu reload`.
The main process that `sozu upgrade` starts writes it once too. An order that
changes none of these, such as `sozu logging` or `sozu metrics enable`, is not
saved, as with `sozu state save`.

A change is written at once, and those of the following second are written
together when it is over: a main process that is killed can lose the changes of
its last second. One that stops (`sozu shutdown`, `SIGTERM`) writes them before
it ends. An order that the workers have not answered yet may be in the file. When
the main process undoes it because none of them accepted it, the file is written
again without it. The main process answers no command while it writes: about 0.2
seconds for 5,000 clusters, 10,000 backends and 20,000 HTTP frontends, and longer when
the disk is slow. The traffic goes on.

The file replaces the previous one and holds the whole state, with the objects of
the configuration file. The next start loads the configuration file first, then the
saved state:

- a listener, a cluster, a frontend or a backend that you delete from the
  configuration file is still there, until you remove it with the command line too;
- a cluster of the configuration file that a client removed is back;
- a cluster or a backend that both files hold takes the settings of the saved state.
  When you change these settings in the configuration file, run `sozu reload`
  before you restart Sōzu: the change is then in the saved state too, and otherwise
  the restart ignores it;
- a cluster whose health check has a header with a `value_file` is not probed: the
  saved state holds the fingerprint of the value, never the value, and only the
  process that made the fingerprint can check it. Run `sozu reload` after each
  restart to give the values again. `health_check.missing_secret` counts the check
  cycles that sent no probe (see
  [After a cold restart](health_checks.md#after-a-cold-restart));
- a listener or a frontend that both files hold keeps the settings of the
  configuration file, and the main process logs a warning for each one
  (`skipping an entry the state refused`). The next change of a client replaces the
  settings of the saved state with these.

It is written like the file of `sozu state save`. It holds the TLS private keys
and the Basic-auth hashes, so its mode is `0600`. It is a new file, renamed over the
previous one, so the account Sōzu runs as needs write access to its directory,
and a `saved_state` that is a symbolic link is refused. When the main process cannot
write it, it logs an error, keeps running, and tries again every 10 seconds.

Nothing is written at the start: the first change or the first `sozu upgrade`
replaces the file. The main process may not have loaded all of it. A damaged record,
or an order that only a later version of Sōzu knows, ends the load, and what comes
after it is not read. Other records are refused, by the main process or by all the
workers, or [no worker answers them in time](#when-a-worker-does-not-answer-at-the-start).
In these cases, the main process copies the file beside it before it
replaces it, as `<file>.kept-1`, or `<file>.kept-2` if there is one already, and so on.
It logs what it could not load, then a warning with the name of the copy. An upgrade
from version 2.3.8 or older makes a copy too, because that version does not say what
it loaded.

To get the lost records back, put them in a file of their own, corrected, and load it
with `sozu state load`. To load the whole copy would also bring back what was removed
since the start. Each record ends with a NUL byte. Sōzu never deletes the copies. They
hold the private keys too, with the same mode `0600`: delete those that you no longer
need.

There is no copy in two cases. A setting that a later version added to an order that
this version knows is ignored, and the next change removes it from the file. A file
that you put in place of this one while Sōzu runs is replaced by the next change: load
it with `sozu state load` instead.

#### When a worker does not answer at the start

At its start, Sōzu gives the workers the entries of the configuration file, then those of
`saved_state`. The workers have `worker_timeout` to answer, plus 10 milliseconds for each
entry, and at most ten times `worker_timeout`. The main process then undoes the
listeners and frontends that a worker refused and none accepted, and the frontends of a
refused listener. For the others:

| No worker accepted the entry, and         | Configuration file | `saved_state` |
|-------------------------------------------|--------------------|---------------|
| the workers that had to answer it died    | kept               | kept          |
| a worker did not answer it in time        | kept               | undone        |

What is undone is also undone on the workers that did not answer in time. A slow worker
applies the entry late, then removes it. It therefore stops serving the entries of
`saved_state` that the main process has forgotten.

An entry that is kept goes to the worker that replaces a dead one. The log counts them:
`kept entries that no worker confirmed: <number>`. Two things follow:

- An entry that itself kills each worker is kept, and given to each replacement. The main
  process launches these further and further apart, up to 30 seconds. Remove the entry
  from the configuration file, and from the file of `saved_state` if a save wrote it there,
  then restart Sōzu.
- A refusal that comes after the deadline is not heard. The entry is kept, and a worker
  that is started later stops at once if it refuses the entry too.

What a client asks for (an order, a `sozu reload`, a `sozu state load`) follows a stricter
rule: a listener or a frontend that no worker accepted is undone in all these cases, and
the client is told of the failure.

#### CPU affinity of the workers

With `handle_process_affinity = true`, the main process pins each worker to
one CPU. This only works on Linux; the key has no effect on other systems.

The CPUs shared out are those the main process may run on, as
`sched_getaffinity(2)` reports them, so a cpuset, `taskset` or systemd's
`CPUAffinity=` decides which CPUs the workers get. The workers take them in
the order of their ids, one each, and start over from the first CPU when
there are more workers than CPUs: with `worker_count = 4` under
`taskset -c 2,5 sozu start …`, workers 0 and 2 run on CPU 2 and workers 1
and 3 on CPU 5, and the main process logs a warning.

A worker started later, by `worker_automatic_restart` or by
`sozu upgrade --worker`, is pinned too. The CPUs are shared out again over the
running workers each time that set changes, so a worker that was already
running can move to another CPU.

The main process itself is not pinned: it keeps the CPUs it started with, and
so does a main process started by `sozu upgrade`. A worker the kernel refuses
to pin keeps running on those CPUs, and the refusal is logged as a warning.

#### Privacy note on logs and retention

`log_target` at `debug`/`trace` emits per-connection context on every protocol
log line, including:

- peer IP (client source address)
- SNI (TLS hostname the client requested) on TLS listeners
- a per-session ULID generated at connection accept
- mio frontend token and cluster/backend identifiers

Each of these is an identifier under most data-protection regimes (GDPR, CNIL
guidance on proxy logs). Keep production workers at `log_level = "info"` or
tighter unless debugging; access logs (`access_logs_target`) carry the same
fields in a shape meant for long-term retention and should be the durable store.

Retention of the live log stream depends on the sink:

- `stdout`: inherited from the surrounding process supervisor (journald, the
  init system, the container runtime). On Clever Cloud ADCs the journald cap is
  size-bounded at ~4 GB — time coverage varies with traffic.
- `tcp://` / `udp://`: forwarded to the remote collector; retention becomes the
  collector's responsibility. Confirm DPA coverage before routing logs to a
  third party. What Sōzu does with its records while a `tcp://` collector is
  slow or away is in [`debugging_strategies.md`](debugging_strategies.md#when-a-tcp-collector-is-slow-or-away).
- `unix://`: the process that reads the socket retains them.
- `file://`: Sōzu appends to the file and keeps it open. Rotating and
  retaining it are the operator's to arrange.

A file Sōzu creates for a `file://` target is readable and writable by its
owner and readable by its group, mode `0640`, which the umask can only narrow:
the other accounts of the machine do not read the addresses of the clients. A
file that exists keeps its mode: a log file created by a release up to 2.3.8
is still `0644`, so run `chmod 640` on it. To let a log shipper that runs
under another account read the log, give that account the file's group, or
create the file beforehand with the mode you want.

Sōzu follows a symbolic link at the path of a log file. Keep the directory of
a log file writable only by root and by the account Sōzu runs as: whoever can
write that directory can make Sōzu append its log to another file.

The `sozu` commands (`sozu status`, `sozu state save`, …) never open these
targets: a command writes its own log lines to its standard output, at
`log_level`. `sozu connector acme`, `sozu connector pki`,
`sozu connector pulsar`, `sozu exporter prometheus` and `sozu exporter pulsar`
run as services and do use them, with `--json` too. Their errors, warnings and information lines go there as
`log_level` says; their debug and trace lines are never written, even with
`log_level = "trace"`.

`sozu config check` reads the two targets without opening them, so it creates
no file and connects to no collector. It tells what the proxy will do at its
start with a target that is not written as one (an unknown scheme, a `udp://`
address that is not one, a `tcp://` target without a host or a port, a
`unix://` path that is empty or too long for a socket), and with a `file://`
path that is a directory or lies in a directory that does not exist: such a
`log_target` is reported on the standard error and the configuration stays
valid, because the proxy then logs to its standard output; such an
`access_logs_target` is an error, because the proxy does not start. A file the
proxy has no right to write, a host name that does not exist, and a collector
that does not answer, only show when the proxy starts.

If logs egress beyond Clever Cloud infrastructure, the per-session ULID plus
peer IP plus SNI combination is a durable cross-system correlator — treat it
accordingly in your privacy impact assessment.

### Listeners

The _listener_ section describes a set of listening sockets accepting client
connections. You can define as many listeners as you want. They follow the
format:

_General parameters:_

```toml
[[listeners]]
# possible values are http, https, tcp or udp
protocol = "http"
# listening address
address = "0.0.0.0:8080"
# address = "[::]:8080"

# the address clients reach, when it differs from the listening address (behind a
# NAT or a load balancer, for instance). HTTP and HTTPS listeners announce it to
# the backends in `Forwarded` (`by=`), and its port in `X-Forwarded-Port`. TCP and
# UDP listeners announce it as the destination of the PROXY protocol header they
# send (see "Configuring Sōzu to send a PROXY Protocol header"). It appears in no
# log. Unset, HTTP, HTTPS and UDP listeners announce the listening address, and TCP
# listeners the local address of the client's connection.
# public_address = "1.2.3.4:80"

# Configures the client socket to receive a PROXY protocol header
# (TCP listeners only — not supported on UDP listeners)
# expect_proxy = false

# The peers allowed to send that header, as IP addresses and CIDR networks.
# A connection from any other peer is closed when it is accepted. Requires
# expect_proxy = true. Unset: any peer that can reach the listener is believed
# (see "Restricting who may send a PROXY protocol header").
# proxy_protocol_trusted_sources = ["192.0.2.7", "10.0.0.0/8"]
```

#### Binding a listener to a network interface

`interface` binds the listening socket to one network interface
(`SO_BINDTODEVICE`), for an interface whose address is not known ahead or not
stable, such as a WireGuard `wg0`: listen on the wildcard address and let the
interface select the traffic.

```toml
[[listeners]]
protocol = "https"
address = "0.0.0.0:443"
interface = "wg0"
```

- Available on `http`, `https`, `tcp` and `udp` listeners. **Linux only**: on
  any other platform the key is refused when the configuration is loaded, never
  ignored. The name must be a valid interface name (at most 15 bytes, no `/`,
  `:`, `%` or whitespace).
- The interface must exist when the listener is activated. Binding a socket to
  an interface needs the `CAP_NET_RAW` capability on Linux kernels before 5.7;
  from 5.7 on, an unprivileged process may do it. Activation fails with an error
  naming the listener address and the interface otherwise. The systemd units in
  `os-build/systemd/` run Sōzu as root without a capability bounding set, so
  they need nothing more; a unit that drops privileges (`User=`,
  `CapabilityBoundingSet=`, `AmbientCapabilities=`) on a kernel before 5.7 must
  keep `CAP_NET_RAW` in both sets. The opt-in drop-in
  `os-build/systemd/hardening.conf` is one such unit: see
  [Running Sōzu as an unprivileged user under systemd](./recipes.md#running-sōzu-as-an-unprivileged-user-under-systemd).
- A definitive runtime refusal of an activation restores an inactive listener
  in both main-process and worker configuration state, and the activation can
  be retried after correcting the bind failure. A fan-out timeout is
  indeterminate: when no acknowledgement arrived the main process restores its
  inactive flag, but a worker may still complete the bind and answer late.
  Restart or reconcile the workers before retrying after such a timeout.
- The interface is part of the listener identity: two listeners may share an
  `address` when their interfaces differ (`0.0.0.0:443` on `wg0` and on
  `eth1`), and a listener without `interface` is the one it always was. On the
  command line, `sozu listener <protocol> add|remove|activate|deactivate` take
  `--interface`, and `sozu listener list` shows it; state files and the
  `ListListeners` answer key such a listener `<address>%<interface>`.
- Frontends and certificates name their listener by `address` alone, so they
  apply to every listener of their protocol sharing that address, including one
  added later: a listener added next to one already on its address (with
  `sozu listener <protocol> add --interface` or a configuration reload) takes
  over that listener's frontends and certificates when it is created. In the
  configuration file, listeners sharing an address must use the same protocol,
  because a file frontend finds its listener's protocol from its address.
  Per-interface routing is not supported.
- Removing the last listener on an address does not remove its frontends or TLS
  certificates from the configuration state. Adding a listener for that
  protocol and address again restores those retained objects before the add is
  acknowledged, in the order the rules were added (see "Rule order within `PRE`
  and `POST`"). If restoration fails, the worker
  discards only the new listener and reports the add as failed; existing
  listeners are left intact. A worker that starts in the meantime retains these
  objects too.
- While that listener is away, its frontends and certificates can be removed
  (`sozu frontend <protocol> remove`, `sozu certificate remove`) or replaced: the
  listener comes back with what is left of them. A frontend cannot be added at an
  address that has no listener of its protocol: each worker refuses it with
  `found no listener at <address>`.
- `interface` cannot be patched with `sozu listener <protocol> update`: moving a
  listener to another interface means removing it and adding it again. An update
  names its listener by address, and is refused when several listeners share
  that address.
- The binding survives a worker or main-process upgrade: the socket is handed
  over with its interface.
- **Upgrade the main process and every worker before adding a listener with
  `interface`.** A Sōzu that predates the key ignores it: an older worker would
  bind such a listener on every interface, and would activate, deactivate or
  remove listeners by address alone. Downgrading is not supported while a
  listener names an interface: an older Sōzu cannot read the
  `<address>%<interface>` key in a saved state or an upgrade hand-off.

#### Draining TCP and WebSocket sessions on soft stop

A soft stop (`sozu shutdown`, or the old worker of `sozu upgrade`) stops
accepting at once, then lets each session end where its protocol allows it: an
HTTP/1.1 session once its response is out, or once `front_timeout` closes a
client that stopped reading it, an HTTP/2 connection after `GOAWAY`, within
`h2_graceful_shutdown_deadline_seconds`. An HTTP or HTTPS client whose connection
is still opening, such as one in the middle of its TLS handshake, has two seconds
to send its first request, which is then served like the others; one that has gone
quiet does not hold the worker. A TCP session, or a WebSocket session an
HTTP or HTTPS listener upgraded, has no such point, and by default the soft stop
closes it on its first pass. `drain_timeout_seconds` lets it run to its end
instead, up to a deadline:

```toml
[[listeners]]
protocol = "tcp"
address = "0.0.0.0:5432"
# keep TCP sessions forwarding for up to 300 s after a soft stop
drain_timeout_seconds = 300

[[listeners]]
protocol = "https"
address = "0.0.0.0:443"
# keep wss:// sessions forwarding for up to 120 s after a soft stop
drain_timeout_seconds = 120
```

- Available on `tcp`, `http` and `https` listeners. On `http` and `https` it
  applies to WebSocket (upgraded) sessions and to the HTTP/1.1 connections
  between two requests: every other HTTP session ends as described above, whatever
  the value. A `udp` listener refuses a nonzero value when the configuration is
  loaded, since a soft stop closes its flows at once.
- Absent or `0`, the default: the TCP or WebSocket session closes on the first
  pass of the soft stop, exactly as before the key existed. For the HTTP/1.1
  connections between two requests, absent means 5 seconds.
- Otherwise the session keeps forwarding both ways until either peer closes it,
  or until `drain_timeout_seconds` have passed since the soft stop reached the
  worker; the worker then closes it. The deadline counts from the soft stop, not
  from the session's start: a session upgraded to WebSocket during the drain
  gets only what is left of it. The listener stops accepting at the soft stop
  either way.
- A worker answers its soft stop, and exits, once its last session is gone, so
  the largest `drain_timeout_seconds` of its listeners bounds how long a
  soft-stopped worker lives (its HTTP/2 connections remain bounded by
  `h2_graceful_shutdown_deadline_seconds`, which starts with the `GOAWAY`: two
  seconds later at most for one that was still opening).
- A hard stop (`sozu shutdown --hard`) closes every session at once, draining or
  not. `sozu cluster close-sessions` does not drain either: it closes a TCP or
  WebSocket session at once (see `doc/configure_cli.md`).
- The value is read from the listener for as long as the soft stop runs, so a patch
  (`sozu listener <protocol> update --drain-timeout-seconds`) applies to every
  session already open, not only to new ones. A patch sent while a worker drains
  applies to the sessions that it drains: the new deadline still counts from the
  soft stop, and one that has passed closes them at once.
- The CLI sets it with `--drain-timeout-seconds` on `sozu listener {tcp,http,https}
  add` and `update`; `sozu listener list` shows it.
- Three gauges follow a draining worker, `server.drain.tcp_sessions`,
  `server.drain.websocket_sessions` and `server.drain.http1_sessions` (see
  "Infrastructure" under metrics), and the worker logs at `info` when the drain
  starts, with the number of sessions and the last deadline, and each time a deadline
  closes sessions, with their count.
- **Upgrade the workers before setting it.** A worker that predates the key
  ignores it and closes these sessions at once, as before.

**Idle HTTP/1.1 connections on soft stop.** HTTP/1.1 has no way to say that an
idle connection is about to close, so a client that sends its next request at that
moment loses it. A soft stop therefore leaves the connections that had a request and
have none under way open for `drain_timeout_seconds`, or for 5 seconds when the
listener does not set it. A client that has just connected is not one of them: it has
the two seconds of the beginning of this section for its first request, whatever
`drain_timeout_seconds` says, and a connection on which it never sent a byte is closed
after about 50 milliseconds. A worker leaves once both times are over:

- A request that comes meanwhile is served, and its answer carries
  `Connection: close`: the client opens a new connection for the next one, which
  the new worker of an upgrade accepts.
- At the deadline the connections that still wait for a request close. One whose client
  is in the middle of a request head closes too, unless the rest of that head is in
  the socket by then: that request is served, as is one that is there whole. This holds
  for as many sockets as the worker takes from the kernel in one turn, 1,024. When more
  than that are ready at the deadline, the clients behind them are cut, as all of them
  were before 2.4.0. A request under way ends as before, however long it takes.
- This time holds while the worker has buffers to spare. When they run out, the worker
  stops as it does without it: the first request or connection that lacks a buffer, or a
  slot among the `max_connections`, while some of these connections are open closes them
  all at once, and the worker leaves none open until it is gone. One request is enough for
  that. One whose next request is already waiting to be read is served first. When none is
  idle at that moment, nothing changes: one that becomes idle later
  has its time, until somebody lacks room again. A worker has
  1,000 buffers by default (`max_buffers`) and an idle connection takes two, so 500 idle
  connections use them all. One client can open that many: no limit per address is set by
  default (`max_connections_per_ip`). With fewer than four buffers free, the worker may
  close them for a client that needs fewer than it has: it counts the most that a client
  who ends its TLS handshake, or an HTTP/2 client that sends something, can need. The
  closed connections are counted in `sessions.evicted`, and the worker logs how many they
  are.
- A connection that is left idle counts neither for `max_connections_per_ip` nor for
  `max_connections_per_subnet`, as if it were closed. Its next request counts again, and
  is answered 429 if other connections have taken the places meanwhile.
- It holds no connection to a backend, and no place among the `max_connections` of one,
  unless its connection is for this client alone (see "Shared backend connections"). Its
  next request takes a connection that waits for one, or opens its own. The worker does
  not wait for the backend connections that nobody uses: it closes them as it leaves.
- A request that comes on such a connection is served with the buffers that it holds. With
  a buffer pool that is nearly empty, a client that comes later can then be refused for
  want of them, as when any other request is under way.
- A stop can last up to the 5 seconds if a keep-alive connection is idle at the stop or
  becomes idle during it. One with many waits once: they all have the same deadline.
  This holds for `sozu shutdown`, `SIGTERM` and `systemctl stop` too. No worker takes
  the listeners over then, as the new one of `sozu upgrade` does:
  **new connections are refused while the stop waits**. To avoid the wait, set
  `drain_timeout_seconds = 0` on the listener, which closes the idle connections at
  once and leaves the two seconds of the clients that have just connected, or use
  `sozu shutdown --hard`, which also cuts the requests under way.
- systemd kills what is left once `TimeoutStopSec` expires. The 5 seconds fit in its
  default, 90 seconds (45 on Fedora). Keep a larger `drain_timeout_seconds` below it.
- A request can still be lost: when its client sends it after the deadline, or when its
  client ignores `Connection: close`.
- A client that sends its next request without waiting for the answer to the first one
  (HTTP pipelining) can lose it too, when the first answer began before the stop and ends
  after the deadline. That answer could not announce the close. The client sees the
  connection close after the first answer, and the second request gets no answer. Sōzu
  sent it to no backend, so the client can send it again, which HTTP allows it to do by
  itself when the request is idempotent.
- A client that asks for a WebSocket meanwhile on such a connection gets the ordinary
  answer of its backend, often an error such as 400 or 426, with `Connection: close`. It
  has to connect again for its WebSocket. The backend sees the request without `Upgrade`.
- An upgrade from a version before 2.4.0 gains nothing: the old worker is the one that
  drains, and it closes its idle connections at once.

**What the command line waits for during a worker upgrade.** The old worker
answers its `SoftStop` only once its drain is over, so the drain shows up in how
long an upgrade takes to report:

- `sozu upgrade --worker <id>` waits for that answer, reading each message from
  the main process within `ctl_command_timeout` (30000 ms by default) or
  `--timeout`. The main process sends "Soft stopping worker with id <id>", then
  nothing until the old worker has drained, so with a drain longer than that
  timeout the command fails with a read timeout (`Timeout is reached`) while the
  upgrade goes on: the new worker serves, and the old one keeps draining and
  exits on its own. With `--timeout 0` the command waits for the whole drain,
  then prints `Upgrade successful`.
- `sozu upgrade` (the main process, then every worker) reads each worker's
  upgrade with a timeout of 60 s per message, or `--timeout` (else
  `ctl_command_timeout`) when that is longer: a shorter value does not shorten
  this phase. It reports a worker whose drain
  outlasts it as failed (`main upgraded, but some worker upgrades failed`),
  although that worker's upgrade goes on as above. With `--timeout 0` it waits
  for every drain.
- In the main process, the usual upgrade, whose listeners fit one hand-off
  frame, waits for the old worker's answer without a deadline. An upgrade that
  hands its listeners over in batches (more listeners than one frame carries)
  waits `worker_timeout` plus the longest drain of the listeners when the old worker
  was told to stop: 5 seconds for an HTTP or HTTPS listener that does not set
  `drain_timeout_seconds`, none for such a TCP listener. An old worker that takes
  longer, for a long response or after a patch that lengthens a drain, ends the upgrade
  with "Source worker <id> did not confirm completion of its soft stop before the
  deadline", while the new worker serves and the old one keeps draining.
- A soft `sozu shutdown` ignores `ctl_command_timeout` and waits for every
  drain.

#### Options specific to HTTP and HTTPS listeners

Since version 1.0.0, Sōzu allows custom HTTP answers defined for HTTP and HTTPS
listeners.

These answers are customizable:

- 301 Moved Permanently
- 302 Found
- 303 See Other
- 307 Temporary Redirect
- 308 Permanent Redirect
- 400 Bad Request
- 401 Unauthorized
- 403 Forbidden
- 404 Not Found
- 408 Request Timeout
- 413 Payload Too Large
- 421 Misdirected Request
- 429 Too Many Requests
- 500 Internal Server Error
- 502 Bad Gateway
- 503 Service Unavailable
- 504 Gateway Timeout
- 507 Insufficient Storage

Each of them can be set in the `answers` map of the listener. The section
[Custom HTTP answer templates](#custom-http-answer-templates) describes that map
and the one of a cluster. All but 302, 303, 307, 308, 403 and 500 also have a listener key
of their own, the path of a file: `answer_404` for the 404. When a listener sets
both for one status, the entry of the map wins.

These answers are to be provided in plain text files of whichever extension (we
recommend `.http` for clarity) and may look like this:

```html
HTTP/1.1 404 Not Found
Cache-Control: no-cache
Content-Type: text/html; charset=utf-8
X-Content-Type-Options: nosniff
Connection: close
Sozu-Id: %REQUEST_ID

<style>
  pre {
    background: #eee;
    padding: 10px;
    border: 1px solid #aaa;
    border-radius: 5px;
  }
</style>
<h1>404 Not Found</h1>

<p>
  insert your custom text here, in fact, all HTML is changeable, including the
  CSS.
</p>

<pre>
{
    "route": "%ROUTE",
    "request_id": "%REQUEST_ID",
}
</pre>
<footer>This is an automatic answer by Sozu.</footer>
```

There are a number of available template variables, like `REQUEST_ID` or
`CLUSTER_ID`, that will be replaced by the proxying logic when producing the
error. A value written into the body is escaped for the `Content-Type` the
template declares, and as HTML when it declares none: see
[Custom HTTP answer templates](#custom-http-answer-templates) before writing a
body that is not HTML.

To create your own custom HTTP answers, we highly suggest you first copy the
default answers present in `crates/proto/src/protocol/kawa_h1/answers.rs`, and then
change them to your liking. Feel free to remove the `\r` newlines of the default
strings for clarity. Sōzu will parse your file and replace whatever newline
symbol(s) you use.

Then, for each listener, provide the absolute paths of each custom answer.

```toml
[[listeners]]
protocol = "http"
address = "0.0.0.0:8080"
# a 404 response is sent when sozu does not know about the requested domain or path
answer_404 = "/path/to/my-404-answer.http"
# a 503 response is sent if there are no backend servers available
answer_503 = "/path/to/my-503-answer.http"
# answer_507 = ...
```

Runtime cluster additions can also carry per-cluster answer templates. Sōzu
parses those templates in the main process before it records an `AddCluster`:
an invalid initial addition, upsert or state replay is refused without changing
the prior cluster state or the answer already serving traffic. When both forms
provide status 503, the `answers["503"]` map entry overrides the legacy
`answer_503` field, matching the HTTP and HTTPS worker registries. This
pre-dispatch check prevents new invalid state; it does not automatically repair
a malformed cluster entry persisted by an older Sōzu version.

An `AddCluster` upsert replaces the cluster's answer templates as a whole, on
the workers as in the main process: a status the new `answers` map no longer
carries, or an empty map, goes back to the listener's template at once, without
a `RemoveCluster`. An HTTP or HTTPS listener added after a cluster serves that
cluster's answer templates like the listeners that were there before it; a
cluster whose templates do not compile (one accepted while the worker had no
listener of that kind) is logged and served the listener's own pages, and the
listener is still added.

`sticky_session` is a key of the cluster (`sticky_session = true`); the name of
the cookie is a key of the listener:

```toml
[[listeners]]
protocol = "http"
address = "0.0.0.0:8080"
# defines the sticky session cookie's name, if `sticky_session` is activated for
# a cluster. Defaults to "SOZUBALANCEID"
sticky_name = "SOZUBALANCEID"
```

The cookie holds the `sticky_id` of the backend that answered, or its backend id
when it has none, and the client comes back to that backend as long as it is
available. A client that does not send the cookie back gets a new choice of
backend and a new `Set-Cookie` with each request, also on one connection. The
default backend id, `<cluster_id>-<index>-<address>`, shows the
client the internal address of the backend: set a `sticky_id` to hide it. When
the `address` of a backend is a host name, the address it resolves to is at the
end of both, whatever they are set to.

#### Options specific to HTTP listeners

##### HTTP/2 over cleartext (h2c) by prior knowledge

An HTTP listener speaks HTTP/1.x. With `h2c_prior_knowledge = true` it also
serves HTTP/2 to a client that opens the connection with the 24-byte HTTP/2
connection preface `PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n` (RFC 9113 §3.3, "prior
knowledge"): cleartext gRPC clients, `curl --http2-prior-knowledge`, and the
Kubernetes Gateway API `GRPCRoute` conformance suite connect this way. Such a
connection gets an HTTP/2 frontend, exactly as an HTTPS connection that
negotiated `h2` through ALPN: the same H2 flood thresholds, connection tuning,
stream idle timeout and graceful-shutdown deadline apply, from this listener's
`h2_*` keys. Every other connection stays HTTP/1.x.

```toml
[[listeners]]
protocol = "http"
address = "0.0.0.0:8080"
# Serve cleartext HTTP/2 to clients that open with the connection preface.
# Default: false.
h2c_prior_knowledge = true
```

- **Detection** peeks at the first bytes of the connection without consuming
  them (`H2cPrefaceSniff`, `crates/proto/src/protocol/h2c.rs`). The preface makes the
  connection HTTP/2; the first byte that differs from it makes the connection
  HTTP/1.x; a strict prefix of it waits for more bytes, bounded by
  `request_timeout`. A connection that sends nothing, or only a strict prefix
  of the preface, before `request_timeout` is closed without an answer: its
  protocol is still unknown, so the `408` an HTTP/1.x-only listener sends a
  silent client is not sent here. With `expect_proxy = true` the sniff runs
  on the bytes that follow the PROXY header.
- **Scheme**: the listener is still cleartext, so the request scheme stays
  `http` — `:scheme` towards an HTTP/2 backend, `X-Forwarded-Proto: http` and
  `Forwarded: proto=http`. The TLS-only routing rules (`strict_sni_binding`,
  connection coalescing) never apply: there is no SNI.
- **No `Upgrade: h2c`.** The HTTP/1.1 `Upgrade: h2c` mechanism, which RFC 9113
  deprecates, is not supported with or without this option. Sōzu strips an h2c
  offer from the request it forwards and refuses a backend `101` that names
  h2c. Any other upgrade, a WebSocket for instance, is honoured only when the
  backend's `101` carries an `Upgrade` field and every protocol it names, each
  written as a token with an optional `/version` token, was offered by the
  request as forwarded (RFC 9110 §7.8); otherwise the backend connection is
  closed and the client is answered `502` (`http.backend.unsolicited_upgrade`).
  This narrows the class of backends that can be turned into a tunnel without
  closing it: a backend that answers `101` with `Upgrade: <offered protocol>`
  and keeps reading HTTP still receives the client's later requests unrouted,
  so path-scoped access control (`required_auth`, a frontend that denies a
  path) in front of a backend that can be made to answer `101` must also be
  enforced by the backend itself.
- **Off by default.** With `h2c_prior_knowledge` unset or `false`, no sniff
  runs and a client that sends the preface gets `400 Bad Request`, as on every
  release before the option existed.
- **Backends** are independent: the cluster's `http2` flag alone decides
  whether the request travels to the backend over HTTP/2 or HTTP/1.1.

The option is patchable with `sozu listener http update
--h2c-prior-knowledge` / `--no-h2c-prior-knowledge` and applies to connections
accepted after the patch. `sozu listener http add --h2c-prior-knowledge` sets
it on a new listener. Each connection served as HTTP/2 this way increments
`http.h2c.prior_knowledge`.

#### Options specific to HTTPS listeners

> **Crypto provider**: The cryptographic backend used by Rustls is a
> compile-time choice (feature flags `crypto-ring`, `crypto-aws-lc-rs`,
> `crypto-openssl`, `fips`). It cannot be changed at runtime. See
> [Getting started — Choosing a crypto provider](./getting_started.md#choosing-a-crypto-provider)
> for build instructions.

```toml
# TLS versions the listener accepts: "TLS_V12", "TLS_V13" or both, the default.
# An empty list means the default
tls_versions = ["TLS_V12", "TLS_V13"]
```

The TLS versions hold for every frontend of the listener: Sōzu opens a TLS
session with them before it reads the name the client asks for. The key loads
on a frontend but has no effect there, like `--tls-versions` on `sozu
certificate add` and `sozu certificate replace`, and Sōzu warns of both. To
accept other versions for some hostnames, give them a listener on another
address.

The names of older versions (`SSL_V2`, `SSL_V3`, `TLS_V10`, `TLS_V11`) load,
but Sōzu does not implement them: the workers log `unsupported TLS version` for
each and leave it out, and a listener left without any version is refused.

#### HSTS — HTTP Strict Transport Security (RFC 6797)

HSTS = HTTP Strict Transport Security ([RFC 6797](https://datatracker.ietf.org/doc/html/rfc6797)). When configured on an HTTPS listener or frontend, Sōzu emits the `Strict-Transport-Security` response header so conformant browsers refuse to talk to the host over plaintext HTTP for the configured `max-age` duration.

An `hsts` table on an HTTPS listener is the operator-default; per-frontend overrides live under `[clusters.<id>.frontends.hsts]`. Per-frontend `enabled = true` overrides the listener default; per-frontend `enabled = false` explicitly suppresses an inherited listener default for that frontend.

Per RFC 6797 §7.2 the `Strict-Transport-Security` header MUST NOT appear on plaintext-HTTP responses. Sōzu enforces this in three layers: (1) TOML config-load rejects an `hsts` table on a plain-HTTP listener or frontend (`ConfigError::HstsOnPlainHttp`), (2) the worker IPC entry rejects an `AddHttpFrontend` or a `ReplaceHttpFrontend` that carries an HSTS policy, enabled or not (`ProxyError::HstsOnPlainHttp` and the `http.hsts.suppressed_plaintext` counter); the main process already refuses such a replacement before it reaches a worker, and (3) the runtime per-stream snapshot copy is gated on `context.protocol == Protocol::HTTPS` so plaintext connections never apply HSTS edits even when one slips through.

##### Is an `hsts` table required?

**No** — it is optional everywhere. Omitting the block on every listener and every frontend is a fully valid configuration: no `Strict-Transport-Security` header is ever emitted.

| Surface                                                       | Required? | Notes                                                                                                                       |
|---------------------------------------------------------------|-----------|-----------------------------------------------------------------------------------------------------------------------------|
| `hsts` on a plain-HTTP listener / frontend                    | **N/A**   | The field does not exist on the HTTP listener proto. Setting it on an HTTP frontend is rejected at config-load (RFC §7.2).  |
| `hsts` on an HTTPS listener (operator default)                | Optional  | Omit the block and no listener-default HSTS is set. HTTPS frontends without their own block then carry no HSTS.             |
| `[clusters.<id>.frontends.hsts]` (per frontend)              | Optional  | Omit and the frontend inherits the listener default (or nothing if the listener has none).                                  |
| `hsts` directly under `[clusters.<id>]`                       | **N/A**   | HSTS lives on frontends (Caddy / Traefik shape), not on clusters.                                                           |
| `UpdateHttpsListenerConfig.hsts` (hot-reconfig partial patch) | Optional  | Absent in the patch preserves the current listener HSTS value. Present = full-object replacement (see below).               |

The only **conditional** required-field rule is inside the block itself: when an `hsts` table is present (a listener's `hsts = { … }` or `[listeners.hsts]`, a frontend's `[clusters.<id>.frontends.hsts]`, or a partial-update patch), the `enabled` field must also be present. This disambiguates three otherwise-conflated semantics:

| TOML / patch shape                          | Meaning                                                                                |
|---------------------------------------------|----------------------------------------------------------------------------------------|
| Block omitted                               | Inherit listener default (or no HSTS if the listener has none).                        |
| `hsts` table with `enabled = true`          | Explicitly enable HSTS at this scope. `max_age` defaults to `31_536_000` if omitted.   |
| `hsts` table with `enabled = false`         | Explicitly disable HSTS at this scope, suppressing any inherited listener default.     |
| `hsts` table without `enabled`              | **Error** — `ConfigError::HstsEnabledRequired` (TOML); on a partial update, `StateError::InvalidValue` in the main process and `ListenerError::HstsEnabledRequired` on a worker. |

A minimal HTTPS deployment with no HSTS is therefore just:

```toml
[[listeners]]
protocol = "https"
address  = "0.0.0.0:443"
# no hsts table on the listener — fine

[[clusters.api.frontends]]
address  = "0.0.0.0:443"
hostname = "api.example.com"
# no [clusters.api.frontends.hsts] table — fine
```

The listener default is written inside the listener's `[[listeners]]` entry. A TOML table header ends the keys of the entry above it, so a bare `[hsts]` header after `[[listeners]]` does not nest under the listener: it opens a root table that also takes every key written after it, `client_auth` and `tls_versions` included, and Sōzu refuses such a file at config-load (`ConfigError::RootHstsTable`). Write the policy as an inline table among the listener's keys:

```toml
# Listener-level default — every HTTPS frontend on this listener
# inherits unless it declares its own hsts block.
[[listeners]]
protocol = "https"
address  = "0.0.0.0:443"
# - `enabled` is REQUIRED whenever `hsts` is present. `false` is the
#   explicit-disable signal on a partial-update; new TOML deployments
#   will normally set `true`.
# - `max_age` renders `Strict-Transport-Security: max-age=<seconds>`.
#   When omitted with `enabled = true`, sozu substitutes 31_536_000
#   seconds (1 year — the Chrome HSTS preload list minimum) at
#   config-load.
# - `include_subdomains` appends `; includeSubDomains` to the header.
# - `preload` appends `; preload` to the header. Opt-in only — once
#   submitted to https://hstspreload.org/, removal is slow and partial
#   (RFC 6797 §14.2). NEVER default-true.
hsts = { enabled = true, max_age = 31536000, include_subdomains = true, preload = false }
# ... the listener's other keys (client_auth, tls_versions, ...) ...
```

or as a `[listeners.hsts]` sub-table of the last `[[listeners]]` entry, placed after that listener's last key, since any key written below the header belongs to the table:

```toml
[[listeners]]
protocol = "https"
address  = "0.0.0.0:443"
# ... every other key of this listener comes before the header ...

[listeners.hsts]
enabled            = true
max_age            = 31536000
include_subdomains = true
preload            = false
```

Per-frontend override or explicit disable:

```toml
[[clusters.api.frontends]]
address  = "0.0.0.0:443"
hostname = "api.example.com"

# Override the listener default with a longer 2-year max-age and
# opt the host into the preload list.
[clusters.api.frontends.hsts]
enabled            = true
max_age            = 63072000
include_subdomains = true
preload            = true

# Suppress the inherited listener default for a legacy frontend that
# cannot commit to HSTS yet:
[[clusters.legacy.frontends]]
address  = "0.0.0.0:443"
hostname = "legacy.example.com"

[clusters.legacy.frontends.hsts]
enabled = false
```

##### Validation matrix

| Configuration                                                 | Outcome                                                                                                                                                  |
|---------------------------------------------------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------|
| An `hsts` table (listener or frontend) without `enabled`      | **Error** `HstsEnabledRequired` at config-load. `enabled` is the explicit-disambiguator between disable / enable on partial updates.                     |
| An `hsts` table on a plain-HTTP listener or frontend          | **Error** `HstsOnPlainHttp` at config-load (and `ProxyError::HstsOnPlainHttp` if it slipped through to the worker). RFC 6797 §7.2.                       |
| A root-level `hsts` key, such as a bare `[hsts]` header written after `[[listeners]]` | **Error** `RootHstsTable` at config-load (`sozu config check`, start, `sozu reload`, and every other `sozu` command that reads the file), naming `hsts`, the type of its value and the keys it holds, never a value. No listener reads a root `hsts`, and the keys written after the header belong to it, so the listener would start without the HSTS policy and without those keys. Use `hsts = { … }` among the listener's keys, or `[listeners.hsts]` after its last key. |
| `enabled = true`, `max_age` omitted                           | Substituted to `DEFAULT_HSTS_MAX_AGE = 31_536_000` (1 year). Matches the HSTS preload list minimum.                                                      |
| `max_age = 0`                                                 | **Allowed silently** — RFC 6797 §11.4 kill switch. Conformant UAs stop treating the host as a Known HSTS Host.                                           |
| `0 < max_age < 86_400`                                        | **Warning** at config-load (likely misconfiguration — sub-day HSTS only makes sense for testing).                                                        |
| `preload = true` with `max_age < 31_536_000`                  | **Warning** at config-load. The Chrome HSTS preload list rejects hosts below the minimum.                                                                |
| `preload = true` without `include_subdomains = true`          | **Warning** at config-load. Same preload-list rejection.                                                                                                 |
| Backend emits its own `Strict-Transport-Security`             | Pass-through unchanged by default. Sōzu's HSTS edit uses `HeaderEditMode::SetIfAbsent` so a single header reaches the wire (RFC 6797 §6.1). Set `force_replace_backend = true` to override the backend value with sōzu's typed policy (`HeaderEditMode::Set` — delete-then-insert).  |
| Backend sends interim responses (`100`, `102`, `103`) first   | The header is on the response that follows them, not on them. A `101` ends the exchange and carries it.                                                  |
| HTTPS-served default answer (3xx redirect, 401, 503)          | Carries the HSTS header per RFC 6797 §8.1. The per-stream snapshot copy fires before the early returns in `mux/router.rs`, gated on `Protocol::HTTPS`.    |

##### Runtime CLI surface

Per-frontend override (replaces the listener default for one frontend):

```
sozu frontend https add \
  --address 0.0.0.0:443 \
  --hostname api.example.com \
  --hsts-max-age 31536000 \
  --hsts-include-subdomains \
  id <my_cluster_id>
```

Listener-default patch (replaces the policy for every frontend that inherits from the listener):

```
sozu listener https update \
  -a 0.0.0.0:443 \
  --hsts-max-age 31536000 \
  --hsts-include-subdomains
```

Both surfaces share the same flag set: `--hsts-max-age`, `--hsts-include-subdomains`, `--hsts-preload`, `--hsts-force-replace-backend`, and the kill-switch `--hsts-disabled`. The latter is mutually exclusive with the four enabling flags on either path; combining them surfaces `CtlError::ArgsNeeded` from the shared `build_hsts_from_cli` helper rather than a silent pick.

##### Hot-reconfig partial-update

`UpdateHttpsListenerConfig.hsts` follows full-object replacement semantics: when present in the patch, the entire HSTS block replaces the listener's current value. `enabled` is REQUIRED whenever `hsts` is present: the main process refuses an `enabled = None` block with `StateError::InvalidValue` before it reaches the workers, which refuse it with `ListenerError::HstsEnabledRequired`, and the whole patch is refused, its other fields included. Absent `hsts` field on the patch preserves the current value. The main process records the replacement in its state as the workers apply it, so `SaveState`, `ListListeners` and the state replayed to a restarted or upgraded worker carry the patched policy. The CLI surface above (`sozu listener https update --hsts-*`) feeds this same partial-update message; supplying any `--hsts-*` flag on the command line replaces the listener's HSTS policy and supplying `--hsts-disabled` substitutes the explicit-disable block (`enabled = Some(false)`).

**Inheriting frontends are refreshed automatically.** Patching the listener-default HSTS reflows the new policy onto every existing frontend that inherited from the listener (i.e. has no `[clusters.<id>.frontends.hsts]` table at add time). `Router::refresh_inheriting_hsts` walks the routing trie via two paths:

1. Existing `Route::Frontend` entries with `inherits_listener_hsts == true` have their `headers_response` rebuilt — any prior `Strict-Transport-Security` entry is stripped and a freshly rendered one appended.
2. Lightweight `Route::ClusterId` and `Route::Deny` entries — the routing fast path stores frontends without per-frontend policy fields (no redirect, no rewrite, no headers, no auth, no HSTS) under these compact variants, NOT as `Route::Frontend` — are **promoted in place** to a minimal `Route::Frontend` carrying just the HSTS edit on `headers_response`. The promoted entry is marked `inherits_listener_hsts = true` so subsequent patches refresh it through path 1. Routing semantics are preserved (the promoted Frontend forwards / denies identically to the original variant). When the new policy resolves to "no HSTS" (None / disabled) the lightweight routes are left untouched — no allocation is created just to hold an empty edit.

A frontend counts as inheriting when it declared no per-frontend `hsts` block, whether or not the listener had a default when it was added: a policy-carrying frontend added before any listener default is set still receives the default a later patch enables. The same resolution applies when a listener is added on an address another listener already serves (on another `interface`): it copies that listener's frontends, and each inheriting frontend takes the new listener's own default, so every listener on the address emits its own HSTS header.

Per-frontend explicit overrides (`inherits_listener_hsts == false` on path 1) are never touched. The `http.hsts.listener_default_patched` counter fires once per patch and `http.hsts.frontend_refreshed` increments per refreshed frontend (path 1 + path 2 promotions combined), so dashboards can correlate the rate of patches with the size of the affected fleet.

Path 2 was added after the initial HSTS rollout to fix a silent skip that affected fleets where most frontends are added without per-frontend policy fields (e.g. Clever Cloud `cleverapps.io` shared, where 91 k+ frontends were stored as `Route::ClusterId` and never received the listener-default HSTS edit).

##### Metrics

| Metric                              | Kind    | Emitted when                                                                                       |
|-------------------------------------|---------|----------------------------------------------------------------------------------------------------|
| `http.hsts.frontend_added`          | counter | A frontend is added or replaced with `hsts.enabled = true` and the HSTS edit is materialised in `headers_response`. Counts once for each listener of the address. A replacement that is then refused may count too. |
| `http.hsts.suppressed_plaintext`    | counter | A worker rejected an `AddHttpFrontend` or a `ReplaceHttpFrontend` because it carried an HSTS policy (RFC 6797 §7.2 defense in depth). A replacement sent to the main process is refused there, and does not count. |
| `http.hsts.unrendered`              | counter | Defense-in-depth: a frontend reached `Frontend::new` with `hsts.enabled = true` but `render_hsts` returned `None` (max_age missing). The TOML loader and the CLI helper both substitute `DEFAULT_HSTS_MAX_AGE` so this counter only fires when a programmatic IPC sender ships an ill-formed `HstsConfig`. |
| `http.hsts.listener_default_patched`| counter | A `UpdateHttpsListenerConfig.hsts` patch was applied. Fires once per patch. |
| `http.hsts.frontend_refreshed`      | counter | An inheriting frontend was refreshed during a listener-default HSTS patch (one increment per refreshed entry). Sum across a patch interval = number of frontends touched by that patch. |

#### mTLS — client certificate authentication

Mutual TLS makes the client prove its identity during the handshake, on top of the server certificate Sōzu already presents. When enabled on an HTTPS listener, Sōzu sends a TLS `CertificateRequest` and validates the certificate the client returns against a listener-scoped bundle of trusted CAs, optionally consulting certificate revocation lists (CRLs).

Three keys drive it, all under an `[[listeners]]` entry with `protocol = "https"`:

```toml
[[listeners]]
protocol = "https"
address  = "0.0.0.0:443"

# "none" (default) | "optional" | "required"
client_auth = "required"

# Filesystem paths to PEM-encoded CA certificates a client certificate must
# chain to. Required whenever client_auth is not "none". Each file may hold a
# concatenated PEM chain; several files may be listed.
client_ca_certificates = ["/etc/sozu/client-ca.pem"]

# Optional: filesystem paths to PEM-encoded CRLs. When present, revocation is
# checked across the whole client chain and fails closed — see "Revocation"
# below before supplying a partial CRL set.
client_ca_crls = ["/etc/sozu/client-ca.crl.pem"]
```

Both path lists are read from disk at config-load and their PEM contents inlined into the listener configuration, so the files are not re-read until the next `sozu reload` (see "Refreshing CRLs and CAs" below). Unlike `certificate` and `key`, whose read errors are logged and skipped, an unreadable CA or CRL path aborts the whole configuration: starting a listener with a reduced trust set or without the revocation data the operator asked for would weaken authentication silently.

##### Modes

| `client_auth` | `CertificateRequest` sent | Client presents no certificate | Client presents a certificate                          |
|---------------|---------------------------|--------------------------------|--------------------------------------------------------|
| `"none"` (default) | No                   | Connection proceeds            | Never requested, never inspected                       |
| `"optional"`  | Yes                       | Connection proceeds            | Fully chain-validated; handshake aborts if it fails    |
| `"required"`  | Yes                       | **Handshake aborts**           | Fully chain-validated; handshake aborts if it fails    |

`"optional"` is not a bypass: a certificate that *is* presented gets the same validation as under `"required"`. It only tolerates clients that present none, which is the mode to use while migrating a fleet to mTLS.

A state file written before mTLS existed carries none of the three keys and loads unchanged: the absent `client_auth` decodes to `"none"` and the two path lists default to empty.

##### Validation matrix

The configuration is rejected rather than silently degraded in every case below. mTLS that fails open is worse than mTLS that fails to start.

| Configuration                                                        | Outcome                                                                                                                                     |
|----------------------------------------------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------|
| `client_auth` with a value other than the three above                | **Error** at config-load, from TOML parsing. A typo is never folded to `none`.                                                               |
| `client_auth = "optional"` / `"required"` with no trusted CA         | **Error** `ListenerError::ClientAuth` when the main process validates the listener, before it reaches a worker — client auth was requested with an empty trust set, which no client could ever satisfy. |
| A `client_ca_certificates` or `client_ca_crls` path cannot be read   | **Error** at config-materialization. A dropped CA weakens trust; a dropped CRL silently disables revocation.                                 |
| A CA entry parses to zero certificates (empty file, wrong PEM section) | **Error**. Skipping it would start the listener with a subset of the configured trust anchors, and clients issued by the omitted CA would fail with no visible cause. |
| A CRL entry parses to zero revocation lists                          | **Error**. Same reasoning: revocation would be silently disabled.                                                                           |
| Two configured CRLs of one CA cover overlapping certificates (the same distribution point, or one of them has none) | **Error** `ListenerError::ClientAuth` when the listener is built. Only the first would be consulted, so the order alone would decide whether the second one's revocations apply. Partitions with distinct distribution points are accepted. |
| `client_auth` / `client_ca_certificates` / `client_ca_crls` on an HTTP, TCP, or UDP listener | **Error** `ConfigError::ClientAuthOnNonHttps` at config-load. Those listeners have no field to carry the policy, so it would be discarded.  |
| `client_ca_certificates` / `client_ca_crls` with no `client_auth` key | **Error** `ConfigError::ClientAuthModeMissing` at config-load. The mode would default to `none` and ignore the files, starting the listener without the client authentication they suggest. |
| `client_auth` / `client_ca_certificates` / `client_ca_crls` written after a bare `[hsts]` header in the listener | **Error** `ConfigError::RootHstsTable` at config-load. The header ends the listener's keys, so these keys belong to a root `hsts` table instead, which no listener reads. See the HSTS section above for the two spellings that stay inside the listener. |
| `client_auth = "none"` with stale CA/CRL paths still present         | **Allowed, with a warning** — the paths are not read at all in `none` mode, so a leftover path never blocks configuration loading.          |
| A configured CRL already past its `nextUpdate`                       | **Error** `ListenerError::ClientAuth` when the main process accepts a listener or a policy patch an operator states (configuration load, reload, a client request): it would reject every client it covers. A CRL that lapses while the listener runs is **rejected at handshake**, since Sōzu enables `enforce_revocation_expiration()` (rustls defaults to ignoring expiration, which would keep trusting a stale CRL); workers, and the replay of a saved state, still build such a listener, so the reload that brings a current CRL can patch it. |

One case is not refused: unknown top-level keys and tables are ignored, with a warning. A table other than `hsts` written bare after a `[[listeners]]` entry, `[answers]` for example (the listener's own is `[listeners.answers]`), takes every key written after it, `client_auth` included, away from the listener. The file loads, `sozu config check` finds it valid, and the only sign is `warning: …: the top-level key "answers" is unknown`. Write the mTLS keys before the listener's first table header, and once Sōzu runs on the file, check with `sozu listener list` that the listener shows the client authentication you configured.

The rejections above happen at two distinct stages, both in the main process. Reading the CA/CRL files and refusing mTLS keys on a non-HTTPS listener happen at config-load. Parsing the PEM bodies and building the verifier happen when the main process validates the listener (or a policy patch) before committing it to its state, so a listener it refuses never reaches a worker; each worker builds the verifier again when it creates the listener, as a second check. In every case the listener is never activated without its verifier: `create_rustls_context` returns an error, so there is no fallback to an unauthenticated listener.

##### Revocation

`client_ca_crls` is not a best-effort filter. Sōzu passes the configured CRLs to
rustls with `with_crls(...).enforce_revocation_expiration()` and keeps rustls's
defaults for the other two revocation knobs, so as soon as at least one CRL is
configured a handshake is rejected in **three** distinct cases, not just one:

| Situation                                                                 | Outcome                                                                                                                     |
|---------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------|
| A certificate in the chain is listed as revoked                            | **Rejected.** The expected case.                                                                                            |
| Revocation status cannot be established for a certificate in the chain     | **Rejected.** rustls defaults to `UnknownStatusPolicy::Deny`; "no CRL covers this issuer" is treated as revoked, not as OK.  |
| A CRL that does cover the chain is past its `nextUpdate`                   | **Rejected.** `enforce_revocation_expiration()` is enabled; rustls would otherwise keep trusting a stale CRL.                |

Revocation is checked over the **whole chain** (rustls's default
`RevocationCheckDepth::Chain`), not only the end-entity certificate. The
practical consequence is that supplying CRLs is an all-or-nothing commitment:

- Every issuing CA in every accepted chain — intermediates included — must be
  covered by a configured CRL. A CRL set that covers the leaf issuer but not an
  intermediate's issuer locks out otherwise valid clients.
- Every configured CRL must be refreshed, with a configuration reload, before
  its `nextUpdate`: an expired CRL rejects the clients it covers, even those it
  never listed as revoked. See "Refreshing CRLs and CAs" below.
- Configure **one CRL per issuing CA**, or one per distribution point when the
  CA partitions its list (each partition carrying its own
  `IssuingDistributionPoint`). A listener given two CRLs of one CA that cover
  the same certificates fails to build: rustls only consults the first CRL
  that covers a certificate, so an old CRL listed before its replacement would
  hide every revocation the replacement adds. When rotating a CRL, replace the
  file rather than adding the new one next to it.
- A CRL must be signed by the CA that issued the certificates it covers, and if
  that CA's certificate carries a KeyUsage extension it must include
  `cRLSign`; a CRL that fails either check rejects the handshake. CRL files are
  PEM (`-----BEGIN X509 CRL-----`); a DER file holds no PEM CRL and is refused
  at listener creation.

Before deploying a CRL, check its issuer and expiry, and that it gives the
verdict you expect for a client certificate:

```bash
openssl crl -in client-ca.crl.pem -noout -issuer -nextupdate
openssl verify -crl_check -CAfile client-ca.pem -CRLfile client-ca.crl.pem client.pem
```

This is a deliberate fail-closed posture: a revocation check that silently
degrades to "allow" is indistinguishable from having no revocation at all. If
maintaining complete, current CRL coverage for the full chain is not
operationally feasible, leave `client_ca_crls` empty rather than configuring a
partial set — chain validation against `client_ca_certificates` still applies.

##### Refreshing CRLs and CAs

Edit the CRL or CA files, or the three keys, then run `sozu reload`. For an
HTTPS listener that is already running, the reload compares the policy it
reads (mode, CA contents, CRL contents) with the one the listener runs, and
when they differ it replaces the policy in place with an
`UpdateHttpsListenerConfig` carrying `client_auth_policy`. The listener keeps
its socket, its certificates and its frontends. Every other key of a running
listener is still left as it is by a reload.

- The replacement is complete: a CA or CRL missing from the new configuration
  is dropped, not kept. Removing the three keys and reloading turns client
  authentication off on the running listener.
- It applies to new handshakes only. Connections already established keep the
  verdict they were given.
- The new policy is checked by the main process before anything changes; a CA
  or CRL a worker could not use fails the reload entry and the listener keeps
  its current policy.
- A worker that predates this change cannot decode the patch and fails it
  rather than keeping its old CRLs (see the note on mixed versions below).

Schedule the reload ahead of each CRL's `nextUpdate`: once a CRL has lapsed,
every client it covers is rejected until a reload brings a current one.

Such a reload applies the rest of the file too. A `required_auth` that a command added
to a frontend of the file, and that the file does not have, is dropped (see
[Frontends on a reload](#frontends-on-a-reload)).

##### Notes

- The policy is per-listener, not per-frontend. Every frontend served by an HTTPS listener with `client_auth = "required"` requires a client certificate.
- **The client identity is not passed to backends.** Sōzu sets no header with the verification result or the certificate subject, so a backend cannot tell an authenticated client from another. Client authentication is therefore only an admission control on the listener: with `required`, any client holding a certificate from a trusted CA reaches every frontend of the listener, with no per-frontend or per-identity authorization; with `optional`, a client that presents no certificate gets exactly the same access as one that does, so `optional` grants nothing that no client authentication would not.
- A running listener's policy changes only through a full `client_auth_policy` replacement (a reload, or an `UpdateHttpsListenerConfig` sent by a client), never through the other patch fields.
- The verifier is built with the same explicitly selected `CryptoProvider` as the server config, so it works in single-provider builds (`crypto-openssl` only) and in multi-provider builds where no process-default provider is installed.
- A listener with `client_auth` other than `none` is sent to the workers as `AddHttpsListenerWithClientAuth`, and a policy patch as `UpdateHttpsListenerWithClientAuth`, not as the historical `AddHttpsListener` / `UpdateHttpsListener`. A worker that predates mutual TLS cannot decode them, so it never builds the listener, or never applies the patch, rather than building it without client authentication or keeping its old CRLs. Between `sozu upgrade` and the replacement of the last old worker, such a listener is therefore served only by the upgraded workers, and each old worker is counted as failed once `worker_timeout` expires, since it does not answer a request it cannot decode. Listeners without client authentication keep the historical verbs and work across versions as before.
- **Rolling back to a version that predates mutual TLS**: such a version stops reading a saved state file at the first `AddHttpsListenerWithClientAuth` record, and every record after it is lost, not just that listener. Saved state lists listeners before clusters, frontends and certificates, so that is most of the state. Before rolling back, remove the listeners that use client authentication, along with their keys in the configuration file (an older version refuses those keys), then save the state again.
- A listener's saved state record carries its CA and CRL contents. The worker channels take an order of up to `max_command_buffer_size` bytes: keep CA bundles and CRLs below it. `sozu state load` reads the record of every such order.

#### Options specific to Rustls based HTTPS listeners

##### Cipher suites

```toml
# Sets the cipher suites the listener accepts. The order is not a preference:
# the listener takes the first suite of the client's list that this one holds
# and that fits the negotiated TLS version and the certificate's key type.
# If omitted or empty, the following default list is used (written in ANSSI's order):
cipher_list = [
    # TLS 1.3 cipher suites
    "TLS13_AES_256_GCM_SHA384",
    "TLS13_AES_128_GCM_SHA256",
    "TLS13_CHACHA20_POLY1305_SHA256",
    # TLS 1.2 cipher suites
    "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
    "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
    "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
    "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
    "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
    "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
]
```

`cipher_list` holds the suites of both TLS versions, by their rustls name. The
default list holds every name Sōzu knows. The workers log an error for another
name, such as `TLS_AES_256_GCM_SHA384` for `TLS13_AES_256_GCM_SHA384`, and skip
it; a listener left without any suite is refused. A list without a `TLS13_…`
name turns TLS 1.3 off.

`cipher_suites` has no effect: it dates from OpenSSL, which takes the TLS 1.3
suites apart from the others. The key still loads, with a warning, until the next
major version. `sozu listener list` shows its value as `cipher suites (unused)`:
move its names to `cipher_list`. The signature algorithms are those of the crypto
provider, and no key chooses them.

#### HTTP/2 support and ALPN protocols

HTTP/2 is available on HTTPS listeners through ALPN (Application-Layer Protocol
Negotiation). During the TLS handshake, Sōzu advertises protocols from the
`alpn_protocols` list. The server selects the first protocol from its list that
the client also supports.

By default, Sōzu advertises both `h2` and `http/1.1`, preferring HTTP/2:

```toml
# Default: both protocols, H2 preferred
alpn_protocols = ["h2", "http/1.1"]
```

| Value      | Protocol | Notes                                      |
| ---------- | -------- | ------------------------------------------ |
| `h2`       | HTTP/2   | Multiplexed, binary framing (RFC 9113)     |
| `http/1.1` | HTTP/1.1 | Traditional text-based protocol (RFC 9112) |

Invalid values are rejected at configuration load time. Order matters: the first
entry is the most preferred protocol.

**Examples:**

```toml
# HTTP/1.1 only — disables HTTP/2 on this listener
alpn_protocols = ["http/1.1"]

# HTTP/2 only: see below what each of the two keys refuses
alpn_protocols = ["h2"]
disable_http11 = true

# Prefer HTTP/1.1 over HTTP/2
alpn_protocols = ["http/1.1", "h2"]
```

When `alpn_protocols` is omitted or empty, the default `["h2", "http/1.1"]` is
used. Clients that do not send an ALPN extension default to HTTP/1.1.

`alpn_protocols = ["h2"]` alone does not require HTTP/2. It refuses, during the
TLS handshake, a client that offers protocols without `h2`. A client that sends
no ALPN extension is still served HTTP/1.1, unless `disable_http11 = true`
closes its connection (see "Security and protocol settings"). Sōzu logs a
warning at start for a listener with the first key and not the second.

> **Note:** ALPN belongs to TLS. An HTTP listener serves HTTP/1.1, and with
> `h2c_prior_knowledge = true` it also serves HTTP/2 to a client that opens the
> connection with the HTTP/2 preface: see
> [HTTP/2 over cleartext (h2c) by prior knowledge](#http2-over-cleartext-h2c-by-prior-knowledge).

> **Note**: When using the `fips` crypto provider, CHACHA20_POLY1305 cipher
> suites are not available. Only AES-GCM suites are FIPS-approved. Sōzu's
> `cipher_suite_by_name` filters its result through the active provider's
> supported set so a misconfigured `cipher_list` cannot silently downgrade an
> FIPS build.

##### Key exchange groups

The `groups_list` option is the set of key exchange groups the listener
accepts during the TLS handshake. Its order is not a preference, and neither
is the client's: among the groups of the client's `supported_groups` that
`groups_list` also holds, the listener takes the one rustls ranks highest.
Post-quantum hybrids (`X25519MLKEM768`, `SecP384r1MLKEM1024`,
`SecP256r1MLKEM768`) come first, then `P-384`, then `x25519` and `P-256`; the
client's order only breaks a tie between two groups of the same rank, such as
`x25519` and `P-256`, or two hybrids: whatever the order of `groups_list`, a
client that lists `SecP384r1MLKEM1024` before `X25519MLKEM768` negotiates the
former, provided `groups_list` holds it. When the
client sent no key share for the chosen group, a TLS 1.3 listener asks for one
with a HelloRetryRequest, which costs the client one more round trip. So a
client that ranks `x25519` above `X25519MLKEM768` still negotiates
`X25519MLKEM768`, and a client that offers `P-384` but sends a key share for
`x25519` only, as OpenSSL before 3.5 does by default, negotiates `P-384` after
a HelloRetryRequest whenever `groups_list` holds `P-384`, as the default does.
Go before 1.24 and Java offer the same. A `groups_list` without `P-384` keeps
those clients on `x25519` in one round trip; `P-256` is mandatory to implement
in TLS 1.3, so every conforming client still shares a group with it. The
ranking is the one rustls applies since 0.23.49 (`NamedGroup::rank`); earlier
releases took the first group of the client's list.

The only way to require post-quantum key exchange is to list only hybrid
groups. A client that supports none of them is then refused, and so is every
TLS 1.2 client: the hybrids are TLS 1.3 only, and TLS 1.2 needs a classical
group. A listener whose `tls_versions` leave out `TLS_V13` still builds with
such a list, but refuses every client.

This recipe fails open. When the compiled provider resolves none of the
listed hybrids, the listener is not refused: it falls back to the provider's
default groups, which are then classical only, as described below. That is
the case on `crypto-ring`, on `crypto-openssl` linked against an OpenSSL older
than 3.5, and on `crypto-openssl` for a list holding only `SecP256r1MLKEM768`,
`SecP384r1MLKEM1024` or both, whatever the OpenSSL version, since
rustls-openssl 0.4.2 lacks these groups. The warning to look for contains
`falling back to its default groups` and ends with `post-quantum key exchange
is NOT offered, only classical groups are served`.

A listener left with hybrid groups only says so too, each time its TLS context
is built. The warning names the listener and its groups and contains `this
configuration leaves only hybrid key exchange groups`. It then says that clients
without one of them and every TLS 1.2 client are refused, or that every client
is when TLS 1.3 is not enabled. Skipped names do not count: `X25519MLKEM768`
beside a mistyped name, or beside `x25519` in a `fips` build, leaves a hybrid
only. If refusing them is what you want, there is
nothing to do. If it is not, add a classical group such as `P-256`. The main
process builds the TLS context of every listener it is asked to add, before it
notices that the listener exists already. So a reload can log this warning, and
the fallback one, for the `groups_list` of the file while the listener keeps
running with its old one.

To check a listener, connect with a client that offers only classical
groups, which must be refused, then with one that offers a hybrid, which must
succeed. `<address>:<port>` is the listener and `<hostname>` a name it has a
certificate for. Sōzu refuses a ClientHello without SNI before it looks at the
key exchange, and `openssl s_client` sends none when `-connect` names an IP
address, so `-servername` is required:

```bash
openssl s_client -connect <address>:<port> -servername <hostname> -tls1_3 -groups X25519:P-256 </dev/null
openssl s_client -connect <address>:<port> -servername <hostname> -tls1_3 -groups X25519MLKEM768 </dev/null
```

A refusal for want of a common group ends with `SSL alert number 40`
(handshake failure). A missing SNI ends with `SSL alert number 49` (access
denied) instead, and Sōzu logs `cannot look up certificate: no SNI from
session`. The successful handshake prints `Negotiated TLS1.3 group:
X25519MLKEM768` (OpenSSL 3.5 or later).

```toml
# Default: ["X25519MLKEM768", "SecP384r1MLKEM1024", "x25519", "P-256", "P-384"]
groups_list = ["X25519MLKEM768", "SecP384r1MLKEM1024", "x25519", "P-256", "P-384"]
```

| Group name                                  | Description                                    | `crypto-ring` | `crypto-aws-lc-rs` | `crypto-openssl`                 | `fips` |
| ------------------------------------------- | ---------------------------------------------- | ------------- | ------------------ | -------------------------------- | ------ |
| `x25519` / `X25519`                         | Curve25519 ECDHE                               | yes           | yes                | yes                              | no     |
| `secp256r1` / `P-256`                       | NIST P-256 ECDHE                               | yes           | yes                | yes                              | yes    |
| `secp384r1` / `P-384`                       | NIST P-384 ECDHE                               | yes           | yes                | yes                              | yes    |
| `X25519MLKEM768`                            | Post-quantum hybrid (X25519 + ML-KEM 768)      | no            | yes                | OpenSSL 3.5+                     | yes    |
| `SecP256r1MLKEM768` / `secp256r1MLKEM768`   | Post-quantum hybrid (NIST P-256 + ML-KEM 768)  | no            | yes                | no (not in rustls-openssl 0.4.2) | yes    |
| `SecP384r1MLKEM1024` / `secp384r1MLKEM1024` | Post-quantum hybrid (NIST P-384 + ML-KEM 1024) | no            | yes                | no (not in rustls-openssl 0.4.2) | yes    |

The P-256 and P-384 hybrids are missing from `crypto-openssl` because
rustls-openssl 0.4.2, which that feature uses, does not provide them; OpenSSL
itself implements them since 3.5.

The default list is the same for every provider, and each build offers the
groups of it that its provider has: `crypto-ring` offers no hybrid,
`crypto-openssl` lacks `SecP384r1MLKEM1024`, and `X25519MLKEM768` too before
OpenSSL 3.5, and `fips` lacks `x25519`.

Names are matched exactly as written: each group accepts the spellings shown
and no other case. They are looked up among every group the compiled provider
implements, not only the ones it offers by default: aws-lc-rs implements
`SecP384r1MLKEM1024` and `SecP256r1MLKEM768` but offers neither by default.
Sōzu's default `groups_list` names the first. It leaves out the second, which
carries the same ML-KEM 768 as `X25519MLKEM768`, so a listener accepts it only
when it is listed. A group the provider implements but this table does not
name, such as the pure `MLKEM768`, cannot be selected. A `crypto-openssl` build
only considers the groups the linked OpenSSL implements.

An empty list, `groups_list = []`, is not the default list: it selects the
groups the crypto provider itself offers by default, which do not include
`SecP384r1MLKEM1024`.

A `fips` build only considers the groups rustls allows in FIPS mode; rustls
rates a hybrid by its first component, ML-KEM for `X25519MLKEM768`, P-256 for
`SecP256r1MLKEM768` and P-384 for `SecP384r1MLKEM1024`. rustls counts ML-KEM as
allowed in FIPS mode, and `ServerConfig::fips()` reports that rustls policy,
not a CMVP validation.
Whether ML-KEM is inside the validated boundary depends on the version of the
AWS-LC FIPS module linked: check that module's CMVP certificate. Where the key
exchange must use a validated algorithm and the certificate does not cover
ML-KEM, list only `P-256` and `P-384`.

Unknown or unsupported group names are skipped. One warning gives their count,
shows at most the first 8, each cut to 32 characters, and names the compiled
crypto provider (`crypto-ring`, `crypto-aws-lc-rs`, `crypto-openssl` or
`fips`). The main process and each worker log each distinct such warning once,
not once per listener, remembering up to 32 distinct warnings, after which
every occurrence is logged. This allows using the same configuration across
different crypto providers — for example, a `crypto-ring` build skips
`X25519MLKEM768` and `SecP384r1MLKEM1024`, so with the default `groups_list` it
logs that warning once in the main process and once in each worker.

There is no such warning for the default `groups_list` as long as the listener
still offers a hybrid, which is the case with `fips` and with `crypto-openssl`
on OpenSSL 3.5 or later: nobody asked for the missing groups by name. A
`groups_list` that states exactly the default is treated the same way.

If none of the configured names is supported, the listener is not refused: it
offers the provider's default groups, the ones an empty `groups_list` selects,
and a warning naming the listener and listing them is logged each time the
listener's TLS context is built. Under `fips` those defaults are already
limited to the groups a `fips` build offers for an empty `groups_list`, so the
fallback never adds one.

When the listener is left with no ML-KEM group, because a skipped name asked
for one or the fallback defaults have none, the warning says plainly that
post-quantum key exchange is NOT offered and only classical groups are served.
These warnings are logged at the `warn` level: `log_level` must be `warn` or
more verbose (`info`, `debug`, `trace`) for them to appear.

`groups_list` is fixed when a listener is created. A `sozu reload`, a `sozu
upgrade` and a saved state all keep the groups of a listener that already runs,
and so does a release that changes the default list. To give it the new ones,
remove the listener and add it again, or stop Sōzu and start it from its
configuration file. `sozu listener https add` has no option for the groups: it
always uses the default list, so state another one in the configuration file or
in the `groups_list` field of the `HttpsListenerConfig` message.

**Examples:**

```toml
# Post-quantum enabled (default). A client that offers X25519MLKEM768 or
# SecP384r1MLKEM1024 negotiates it, the first in its own order if it offers
# both; any other client negotiates P-384 if it offers it, else the first of
# x25519 and P-256 in its own order.
groups_list = ["X25519MLKEM768", "SecP384r1MLKEM1024", "x25519", "P-256", "P-384"]

# The default of the releases before SecP384r1MLKEM1024 joined it.
groups_list = ["X25519MLKEM768", "x25519", "P-256", "P-384"]

# Post-quantum enabled, without P-384: a client that offers P-384 but sends an
# x25519 key share only (OpenSSL before 3.5, Go before 1.24, Java) keeps x25519
# instead of negotiating P-384 after a HelloRetryRequest.
groups_list = ["X25519MLKEM768", "x25519", "P-256"]

# Also accept the P-256 hybrid (crypto-aws-lc-rs or fips), for clients that
# offer SecP256r1MLKEM768 rather than X25519MLKEM768.
groups_list = ["X25519MLKEM768", "SecP384r1MLKEM1024", "SecP256r1MLKEM768", "x25519", "P-256", "P-384"]

# Require post-quantum key exchange: clients without one of these hybrids,
# and every TLS 1.2 client, are refused. This fails open: on a build that
# resolves none of them (crypto-ring, or crypto-openssl before OpenSSL 3.5),
# the listener falls back to the provider's classical default groups and only
# logs a warning containing "falling back to its default groups".
groups_list = ["X25519MLKEM768", "SecP384r1MLKEM1024", "SecP256r1MLKEM768"]

# Classical only (explicitly disable post-quantum)
groups_list = ["x25519", "P-256", "P-384"]

# fips build, classical groups only: under fips these are the NIST curves,
# since X25519 is not allowed
groups_list = ["P-256", "P-384"]
```

> **Post-quantum key exchange**: X25519MLKEM768 is a hybrid scheme that combines
> classical X25519 with the ML-KEM 768 post-quantum algorithm,
> SecP256r1MLKEM768 combines NIST P-256 with the same ML-KEM 768, and
> SecP384r1MLKEM1024 combines NIST P-384 with ML-KEM 1024, the strongest ML-KEM
> parameter set. They protect against future quantum computer attacks while
> maintaining security against current classical attacks. The handshake is
> larger: a key share takes 1665 bytes each way with SecP384r1MLKEM1024, and
> 1216 bytes from the client and 1120 from the server with X25519MLKEM768,
> where x25519 takes 32. Clients that do not support them negotiate a classical
> group, unless `groups_list` holds no classical group.

##### Certificates

Sōzu chooses the certificate of a connection by the server name (SNI) the
client sends. A client that sends none is refused, whatever the configuration,
and one that asks for a name no certificate covers gets a generated certificate
(see [A name no certificate covers](#a-name-no-certificate-covers)).

TLS certificates can be configured in two ways:

**1. On the HTTPS listener**, for the frontends of that listener that declare
none of their own. Loading the file copies the certificate, its chain and its
key to each of them; when every frontend has its own, or the listener has no
frontend in the file, the one of the listener is never served:

```toml
[[listeners]]
protocol = "https"
address = "0.0.0.0:8443"
certificate = "/path/to/certificate.pem"
certificate_chain = "/path/to/chain.pem"
key = "/path/to/private-key.pem"

[clusters.MyCluster]
protocol = "http"
frontends = [
    { address = "0.0.0.0:8443", hostname = "example.com" },
]
backends = [
    { address = "127.0.0.1:8080" }
]
```

**2. On each frontend** (recommended):

```toml
[[listeners]]
protocol = "https"
address = "0.0.0.0:8443"

[clusters.MyCluster]
protocol = "http"
backends = [
    { address = "127.0.0.1:8080" }
]

[[clusters.MyCluster.frontends]]
address = "0.0.0.0:8443"
hostname = "example.com"
certificate = "/path/to/example.com.pem"
certificate_chain = "/path/to/chain.pem"
key = "/path/to/example.com.key"
```

Sōzu supports the following certificate and key types:

| Type        | Key format           | Notes                                   |
| ----------- | -------------------- | --------------------------------------- |
| RSA 2048+   | PKCS#1 or PKCS#8 PEM | Most common, widely supported           |
| ECDSA P-256 | SEC1 or PKCS#8 PEM   | Faster handshakes, smaller certificates |
| ECDSA P-384 | SEC1 or PKCS#8 PEM   | Higher security margin                  |

All certificate files must be PEM-encoded. The `certificate_chain` should
contain intermediate CA certificates (not the root CA).

Everything in the `certificate_chain` is sent to the clients, so Sōzu keeps its
`CERTIFICATE` blocks and leaves out any other, with a warning: a private key
does not belong there. Releases 0.14.0 to 2.3.8 could send such a key to the
clients. If one of them served a chain that holds a private key, replace the key
and have its certificate revoked.

Runtime `AddCertificate` and `ReplaceCertificate` commands validate the PEM,
signing-key buildability, demonstrable certificate/key consistency and every
normalised SNI name before the main process records the command. Workers run the
same validator before mutating their resolver. A refusal therefore keeps saved
state and the certificate already serving traffic unchanged. Some crypto
providers cannot expose the public-key material needed for a consistency check;
rustls reports `InconsistentKeys::Unknown` in that case, which Sōzu accepts to
match rustls' `CertifiedKey::from_der` contract. This proves buildability, but it
does not claim that such a provider preflighted certificate/key equality.

`ReplaceCertificate` canonicalises an empty `names` list from the replacement
certificate's SAN/CN before recording it, exactly like `AddCertificate`.
Reusing the same leaf fingerprint is a strict no-op only when the canonical
certificate material and effective expiration are also identical. A changed
chain, key, protocol-version list, name list or expiration refreshes the worker
resolver atomically; an identical retry preserves the existing SNI tie ordering
and does not republish the expiration gauge.

The main process records two pieces of selection metadata beside each
certificate: the effective `expired_at` override and a per-listener insertion
order. The certificate with the latest effective expiration serves a matching
name; the later insertion wins when expirations are equal. `SaveState`,
`LoadState`, main-process handoff, worker bootstrap and worker upgrade retain
both values. Consequently, removing the last HTTPS listener and adding it back
also rebuilds the same resolver selection, rather than replaying an unordered
certificate map with no overrides.

`ConfigState::certificate_metadata` is a serialized sidecar keyed like the
existing public `ConfigState::certificates` map. The map and command protobufs
remain unchanged, but adding the public field is a Rust source compatibility
change for downstream code that constructs `ConfigState` with an exhaustive
struct literal. Serialized JSON from older versions has no sidecar and remains
readable. Entries missing metadata come first in fingerprint order; known
entries follow their stored ordinal, with the fingerprint breaking equal
ordinals. The resulting order, including any gaps, is normalized to contiguous
ordinals on the first state-changing certificate command. A duplicate
`AddCertificate` and a
strictly identical `ReplaceCertificate` remain no-ops and therefore do not
normalize by themselves. Code that mutates the public `certificates` map
directly bypasses sidecar maintenance; use `ConfigState::dispatch` for writes.
Appending to a canonical index is `O(1)`. `RemoveCertificate` and effective
`ReplaceCertificate` reuse a trusted index without sorting, then compact the
remaining ordinals in `O(N)` for that address. A reconciliation that must move
or replace `N` certificates can consequently take `O(N²)` state work.

When reconciliation sees the same certificate set in a different order, it
keeps the longest target prefix already present as a subsequence and moves the
remaining suffix with `RemoveCertificate` followed by `AddCertificate`. A
fresh diff after any interrupted request converges to the target order, but the
pair is not atomic. A name found only on the certificate being moved can fall
back to another certificate or become temporarily unavailable. Replacing the
whole set can temporarily leave no certificate. Operators must verify the
served fingerprint after reconciliation rather than treating an intermediate
acknowledgement as an all-or-nothing transaction.

The first upgrade from 2.3.1 has a one-time boundary: that main process did not
store expiration overrides or resolver insertion order. The new main accepts
its legacy state, records `expired_at = None` and derives deterministic fallback
order, but it cannot reconstruct the discarded values. Between `UpgradeMain`
and replacement of every worker, an older worker can keep serving its historical
resolver while queries against the new main report another winner. Upgrading
the worker converges runtime selection and the expiration gauge to the new main
and can change the certificate served. Subsequent saves, replays and upgrades
preserve that normalized state. If explicit overrides must survive the first
worker replacement, re-emit `ReplaceCertificate` commands from the
authoritative certificate source after the main upgrade and before upgrading
workers. Loading a new saved state into 2.3.1 likewise loses these values again
inside its main process, even though its workers accept `expired_at` on the wire.
An actual 2.3.1 SaveState file emits `AddCertificate` requests in one concrete
but arbitrary `HashMap` iteration order. Loading that file into the new main
records the order carried by the request stream; it does not infer the earlier
resolver order.

**Generating test certificates:**

```bash
# RSA 2048
openssl req -newkey rsa:2048 -nodes -keyout rsa.key -x509 -days 365 \
    -subj "/CN=example.com" -addext "subjectAltName=DNS:example.com" -out rsa.pem

# ECDSA P-256
openssl ecparam -name prime256v1 -genkey -out ecdsa.key
openssl req -new -key ecdsa.key -x509 -days 365 \
    -subj "/CN=example.com" -addext "subjectAltName=DNS:example.com" -out ecdsa.pem
```

> **Important**: Certificates must include a Subject Alternative Name (SAN)
> extension matching the frontend hostname. Certificates without SANs may cause
> TLS handshake failures.

#### Options specific to TCP listeners

A `protocol = "tcp"` listener forwards raw bytes to a cluster's backends
without terminating TLS. By default one TCP listener routes to exactly one
cluster (the legacy shape). Since [#1279](https://github.com/sozu-proxy/sozu/issues/1279)
a TCP listener can instead fan out to **multiple** clusters on the same
`address:port` by reading the TLS ClientHello's SNI (RFC 6066 §3) and, per
route entry, ALPN (RFC 7301 §3.1) — all **without decrypting or terminating**
the connection. The backend still performs its own TLS handshake with the
unmodified client bytes.

```toml
[[listeners]]
protocol = "tcp"
address  = "0.0.0.0:8443"

# Time allowed to receive enough bytes of the TLS ClientHello to read the SNI
# extension, in seconds. Only meaningful once at least one SNI-scoped
# frontend (see below) targets this listener — a listener with only
# no-SNI (legacy) frontends never prereads and ignores this value.
# Defaults to 5. Must not exceed this listener's front_timeout
# (rejected at TOML config-load; see the validation matrix below).
sni_preread_timeout = 5

# Maximum bytes buffered while prereading the ClientHello looking for the SNI
# extension. Only meaningful under the same condition as above. Clamped to
# the global buffer_size at runtime (>= sni_preread_max_bytes is required at
# TOML config-load; see the validation matrix below). Defaults to 16384.
sni_preread_max_bytes = 16384
```

A TCP frontend opts into SNI-scoped routing with `hostname` (mapped to the
wire `sni` field) and, optionally, `alpn`:

```toml
[clusters.web-a]
protocol  = "tcp"
frontends = [
  { address = "0.0.0.0:8443", hostname = "a.example.com" },
]

[clusters.web-b]
protocol  = "tcp"
frontends = [
  # Only matches when the client also offers "h2" in its ALPN extension.
  { address = "0.0.0.0:8443", hostname = "b.example.com", alpn = ["h2"] },
]

[clusters.web-b-fallback]
protocol  = "tcp"
frontends = [
  # Catch-all for b.example.com when the client's ALPN offer doesn't match
  # any explicit entry above (or offers no ALPN at all). At most one
  # catch-all (empty `alpn`) per (address, hostname) is allowed.
  { address = "0.0.0.0:8443", hostname = "b.example.com" },
]

[clusters.legacy-passthrough]
protocol  = "tcp"
frontends = [
  # No `hostname` at all: the legacy single-cluster catch-all. A listener
  # cannot mix this shape with any SNI-scoped frontend above.
  { address = "0.0.0.0:9443" },
]
```

##### SNI matching

`hostname` accepts either an exact host (`"example.com"`) or a single
leading `*.` wildcard label (`"*.example.com"`, matching `a.example.com` but
neither the apex `example.com` nor `a.b.example.com`) — the same trie the
HTTP/HTTPS router uses (`crate::router::pattern_trie`). No other wildcard
shape is accepted (`*.*.example.com`, an embedded `*` outside the leading
label, and a bare `*` are all rejected at config-load). The pattern must be
plain ASCII: on-wire SNI is always an ASCII A-label (RFC 6066 §3 / IDNA), so
write the punycode A-label form for non-ASCII hostnames (e.g.
`"xn--mnchen-3ya.example"` for `"münchen.example"`) rather than a Unicode
U-label, which would load but never match.

##### A name no certificate covers

A client whose SNI matches no loaded certificate still completes the TLS
handshake, so that it can be answered rather than cut off: the listener serves
a self-signed certificate whose only name is `default.invalid`, a name reserved
by RFC 6761 §6.4 that no certificate authority issues. It is an ECDSA P-256
certificate, or an RSA 2048 one when the handshake cannot use ECDSA (below). A
client that checks certificates therefore refuses it, whatever name it asked
for; a client that does not (`curl -k`) goes on to send its request. Each such
handshake counts `tls.default_cert_used`. A client that sends no SNI at all
gets no certificate and its handshake fails.

Every worker generates these certificates and their private keys
itself, when it gets its first HTTPS listener, with the crypto provider the
binary was built with (aws-lc-rs, in FIPS mode for a `fips` build, *ring*, or
OpenSSL). The keys never leave the memory of that process: two workers, or two
starts, serve two different certificates. Its validity, from 1970-01-01 to
9999-12-31T23:59:59Z, and its serial number, derived from its public key, tell
a client nothing about when the process started.

Earlier versions served `crates/lib/assets/certificate.pem` (`CN=lolcatho.st`, a
certificate authority) instead, compiled into the binary together with its
private key, which is public in the repository. Anyone could present that
certificate, or sign another one for any name with its key, so a client that
pinned or trusted it gained nothing from it. A probe that recognised the
fallback by its fingerprint now sees a different certificate at every start;
recognise `default.invalid` instead, or load a certificate for the names your
clients ask for.

The ECDSA certificate is served whenever the handshake can use it. Under TLS
1.2 that takes an `ECDHE_ECDSA` suite that both the client and the listener's
`cipher_list` offer, and under TLS 1.3 a client that verifies ECDSA signatures.
Otherwise the RSA certificate is served: a listener whose `cipher_list` keeps
only `ECDHE_RSA` suites, or a client that verifies RSA signatures only, still
completes the handshake. A binary built with `crypto-ring` has no RSA
certificate, since *ring* cannot generate an RSA key: such a handshake fails
there.

###### While a worker generates these certificates

A worker generates them when it gets its first HTTPS listener, even if that
listener has a certificate of its own: after a start, after an upgrade of Sōzu or
of this worker, when it takes the place of a dead one, or when a command adds the
listener. It does so on a thread of its own, called `default-certs`, which ends
once they are ready. The event loop goes on serving meanwhile.

The ECDSA certificate comes first, and is ready at once. The RSA one takes longer:

| Crypto provider       | Median | 99th percentile | Longest |
|-----------------------|--------|-----------------|---------|
| aws-lc-rs (default)   | 120 ms | 693 ms          | 860 ms  |
| aws-lc-rs with `fips` | 141 ms | 810 ms          | 1244 ms |
| OpenSSL               | 80 ms  | 517 ms          | 1008 ms |
| *ring*                | none   | none            | none    |

Measured on 2026-12-30, 1000 keys for each provider in an optimised build, on an
Intel Core i7-12700H shared with other work (load average 19 to 48 for 20
threads). These are no bounds: the generation tries random numbers until it finds
two primes, so its duration varies widely from one key to the next, and it grows
on a slower or busier processor.

**Until the RSA certificate is ready, a handshake that cannot use the ECDSA one
fails**, if it asks for a name no certificate covers. The client succeeds when it
tries again later. A name that a certificate covers is served from the start.

One wait is left, tracked in [#2280](https://github.com/sozu-proxy/sozu/issues/2280).
The crypto library first seeds its random generator, once in the life of a process,
and every TLS handshake needs it: 30 to 57 ms with aws-lc-rs, 19 to 26 ms with
`fips`, 3 to 10 ms with OpenSSL, nothing with *ring*. A worker that gets TLS
connections from its very start, during an upgrade for instance, serves nothing until
then. An HTTP client waited 52 ms in the median and 67 ms at most, and 82 ms and
136 ms on a loaded machine (aws-lc-rs, 10 upgrades of a worker each, on 4 cores,
2026-12-31).

If the system refuses the thread, the worker logs `could not start generating the
default certificates` and goes on with the ECDSA certificate alone. It tries again
when it gets another HTTPS listener. If the generation itself fails, it logs `could
not generate the RSA 2048 default certificate` when a client first asks for a name
that no certificate covers.

##### ALPN matching

Within one `(address, hostname)` pair, route entries are tried in **client
preference order**: the client's first offered protocol that is claimed by
ANY entry's `alpn` list wins, regardless of route-table order. Only once no
offered protocol matched any explicit entry does the catch-all (the one
entry, if any, with an empty/absent `alpn`) win — including for a client that
offers no ALPN extension at all.

##### Reject policy on an SNI-enabled listener

Once at least one SNI-scoped frontend targets a listener, EVERY connection on
that listener is preread — including ones destined for a no-SNI-configured
host. A connection is rejected (TCP FIN, no bytes forwarded) when:

- the first bytes aren't a TLS ClientHello at all (plain-TCP client, health
  check payload, ...);
- the ClientHello is malformed, or fragments past `sni_preread_timeout`
  without becoming complete;
- the ClientHello fails to complete within the first `sni_preread_max_bytes`
  bytes (the preread never reads past the cap, so a hello genuinely larger
  than it is rejected; a hello that completes within the cap routes no
  matter how much data the client has already coalesced after it — the
  excess stays in the kernel socket buffer and reaches the backend intact);
- the ClientHello carries no usable SNI (absent, empty, or hidden behind
  Encrypted Client Hello with no outer name);
- the SNI matches no configured `hostname` on this listener, or matches one
  but no route entry's `alpn` accepts the client's offer.

Each of these eleven rejection reasons has its own metric — see
[TCP SNI preread](#tcp-sni-preread-passthrough-routing) below. A bare TCP
health check (connect + close, zero bytes) is **not** counted as a
rejection — see that section's note.

##### Validation matrix (TOML config-load)

| Configuration | Outcome |
|---|---|
| `hostname` is neither an exact host nor a single leading `*.` label | **Error** `InvalidSniPattern` |
| `hostname` contains a non-ASCII character | **Error** `NonAsciiSniPattern` — write the punycode A-label form |
| `alpn` is non-empty but `hostname` is absent | **Error** `AlpnWithoutSni` — a no-SNI frontend installs the raw catch-all path, which never consults `alpn`; the protocol list would silently never be enforced |
| Two frontends on the same `(address, hostname)` share an `alpn` protocol | **Error** `TcpFrontendAlpnOverlap` — routing must be deterministic, not iteration-order-dependent |
| More than one frontend on the same `(address, hostname)` omits `alpn` | **Error** `TcpFrontendMultipleAlpnCatchAll` — at most one catch-all per `(address, hostname)` |
| A listener has both a no-`hostname` frontend and at least one `hostname`-scoped frontend | **Error** `TcpListenerMixesSniAndNoSni` |
| `sni_preread_timeout` exceeds `front_timeout` on an SNI-enabled listener | **Error** `SniPrereadTimeoutExceedsFrontTimeout` — the preread phase cannot outlive the timeout that would already have closed the connection |
| `sni_preread_max_bytes` is below 5 bytes (a full TLS record header) on an SNI-enabled listener | **Error** `SniPrereadMaxBytesTooSmall` — `0` in particular makes the shell issue reads that can never make progress, spinning until the event-loop iteration guard trips |
| `sni_preread_max_bytes` exceeds the global `buffer_size` on an SNI-enabled listener | **Error** `SniPrereadMaxBytesExceedsBufferSize` — the preread buffer is carved out of the same per-session buffer used for relaying |

> **The routing-SHAPE validations — the mixing ban (`TcpListenerMixesSniAndNoSni`),
> ALPN-overlap / catch-all uniqueness (`TcpFrontendAlpnOverlap` /
> `TcpFrontendMultipleAlpnCatchAll`), ALPN-without-SNI (`AlpnWithoutSni`),
> and the pattern-SHAPE checks (`InvalidSniPattern` / `NonAsciiSniPattern` —
> is `hostname` an exact host or one leading `*.` label, every label
> non-empty, and pure ASCII) — are all enforced BOTH at TOML config-load
> (`crates/command/src/config.rs`) AND on the worker's hot path
> (`TcpListener::validate_new_tcp_front` in `crates/proto/src/tcp.rs`, which calls
> the identical shared pattern validator config-load uses), so an
> `AddTcpFrontend` sent directly over the command socket, a hot-added
> `sozu frontend tcp add --sni`, or a replay from a hand-edited/stale
> `LoadState` snapshot, is rejected exactly like a bad TOML file would be —
> a malformed pattern is never silently installed. Only the listener-level
> timeout/buffer checks (`SniPrereadTimeoutExceedsFrontTimeout` /
> `SniPrereadMaxBytesTooSmall` / `SniPrereadMaxBytesExceedsBufferSize`) still
> run at TOML config-load only: `sozu listener tcp add`/`update` accepts
> out-of-range preread knobs without error. An out-of-range
> `sni_preread_max_bytes` is at least degraded safely at the point of use —
> the worker clamps the effective cap to the session buffer's capacity and
> floors it at the 5-byte TLS record header, so a hot-added `0` cannot spin
> the preread loop — but a `sni_preread_timeout` above `front_timeout` is
> applied as-is during the preread phase. Prefer declaring TCP SNI routing
> in the TOML file and reloading, or double-check hot-added listener knobs
> carefully, until that remaining gap is closed.

##### Runtime CLI surface

```
sozu frontend tcp add \
  --id web-b \
  --address 0.0.0.0:8443 \
  --sni b.example.com \
  --alpn h2

sozu frontend tcp remove \
  --id web-b \
  --address 0.0.0.0:8443 \
  --sni b.example.com \
  --alpn h2

sozu listener tcp add \
  --address 0.0.0.0:8443 \
  --sni-preread-timeout 5 \
  --sni-preread-max-bytes 16384
```

`--sni`/`--alpn` are optional on both `add` and `remove` — omit both for a
legacy no-SNI catch-all frontend. On `remove`, they must match the exact
values the frontend was added with (same string, same wildcard shape, same
`alpn` set): a mismatch removes nothing, silently, rather than erroring.

`--sni-preread-timeout`/`--sni-preread-max-bytes` are **add-only**: the
`UpdateTcpListenerConfig` hot-reconfig message has no fields for them, so
`sozu listener tcp update` cannot patch either knob on a live listener —
remove the listener and add it again to change them. A reload does not change
them on a listener that exists.

`--drain-timeout-seconds` sets the listener's `drain_timeout_seconds` (see
"Draining TCP and WebSocket sessions on soft stop") on `add`, and patches it
on `update`:

```
sozu listener tcp update --address 0.0.0.0:8443 --drain-timeout-seconds 300
```

`--proxy-protocol-trusted-sources` sets the listener's
`proxy_protocol_trusted_sources` (see "Restricting who may send a PROXY
protocol header") on `add`, next to `--expect-proxy`, and replaces it on
`update`, where `--clear-proxy-protocol-trusted-sources` empties it:

```
sozu listener tcp add --address 0.0.0.0:8443 --expect-proxy --proxy-protocol-trusted-sources 192.0.2.7,10.0.0.0/8
sozu listener tcp update --address 0.0.0.0:8443 --proxy-protocol-trusted-sources 192.0.2.7
sozu listener tcp update --address 0.0.0.0:8443 --clear-proxy-protocol-trusted-sources
```

#### Options specific to UDP listeners

A `protocol = "udp"` listener load-balances datagram traffic (DNS, syslog, NTP,
generic UDP) to a cluster's backends. UDP is **plaintext only**. Every worker
listens on the address, and the limits below apply in each worker (see
[Limitations](#udp-limitations) below).

```toml
[[listeners]]
protocol       = "udp"
address        = "0.0.0.0:53"
# the address clients reach, announced to the backends of a cluster with
# `send_proxy_protocol` as the destination of the PROXY v2 header. Unset, the
# header carries the address the listener is bound to, here 0.0.0.0:53.
# public_address = "203.0.113.10:53"

# client / upstream flow idle timeout, in seconds. A flow is reaped once it has
# been idle for this long, which closes its upstream socket and frees its
# `max_flows` slot. A client datagram pushes the flow's deadline to now +
# `front_timeout`, a backend reply to now + `back_timeout`. These listener
# keys are the only UDP idle timeout: `[clusters.<id>.udp]` has none, so the
# cluster defaults never disable it. Defaults to 30.
front_timeout  = 30
back_timeout   = 30

# maximum received datagram size, in bytes. Defaults to 1500 (one Ethernet
# frame). Capped at the global `buffer_size` (>= 16393): a value larger than
# `buffer_size` is clamped to it at config-load with a warning. A datagram on
# the wire that exceeds the effective read size is truncated (MSG_TRUNC) and
# dropped (`udp.datagrams.dropped`, reason `truncated`) — never a panic. Raise
# it for large EDNS0 / DNS responses; keep responses within PMTU where possible.
max_rx_datagram_size = 1500

# maximum number of concurrent flows on this listener, in each worker: with
# `worker_count = 4` it holds up to four times as many. `0` (the default)
# auto-derives a cap from ~70% of the soft RLIMIT_NOFILE, because every flow
# owns one connected upstream socket (one fd), and no more than the global
# `max_connections`. An explicit value above the bound of RLIMIT_NOFILE is
# accepted but warns at config-load. At the cap, a new flow takes the
# slot of a flow that is not yet a conversation (`udp.flows.evicted.table_full`)
# and is dropped only when every flow is one (`udp.flows.shed`); see "A full
# UDP flow table" below. The worker never crashes on EMFILE/ENFILE.
max_flows      = 0
```

> **Note:** a UDP listener does **not** read a PROXY protocol header from its
> clients. `expect_proxy = true` on it is ignored, and Sōzu writes a warning when
> it loads the file. A header that a load balancer in front of Sōzu puts before a
> datagram therefore reaches the backend as part of the payload, and Sōzu takes
> the load balancer for the client: its affinity and its per-source limits apply
> to that one address. (Sōzu can still *send* a PROXY v2 header to UDP backends;
> see the cluster `send_proxy_protocol` knob below.) UDP listeners also have no
> `connect_timeout` (there is no connect handshake) and no `request_timeout`.

<a id="a-full-udp-flow-table"></a>

##### A full UDP flow table

Each client source address and port is one flow, admitted on its first
datagram, and a flow holds its `max_flows` slot until it has been idle for
`front_timeout` / `back_timeout`. UDP has no handshake: the source address of
that first datagram proves nothing, so `max_flows` datagrams, each from
another forged source, fill the table. Up to and including 2.3.8 a full table
dropped every new flow, and those datagrams, repeated once per idle timeout,
kept the listener closed to new clients for as long as they were sent.

A full table now tells two kinds of flow apart. A flow is a **conversation**
once its client has sent a datagram *after* a backend reply was returned to
it. At the cap:

- a new flow takes the slot of a flow that is **not yet a conversation**, the
  one nearest its idle deadline first, which is the order the idle timeout
  would have closed them in. The displaced flow is closed like an idle one
  (`udp.flows.evicted`, and `udp.flows.evicted.table_full` for the cause);
- when **every** flow is a conversation, the new flow is dropped as before
  (`udp.flows.shed`, and `udp.datagrams.dropped` with reason `shed`). A
  conversation is never displaced.

What a displaced flow loses depends on what it was:

| The flow so far                      | Example                                             | Effect of losing the slot                                           |
| ------------------------------------ | --------------------------------------------------- | ------------------------------------------------------------------- |
| client datagrams, no reply           | a forged source; syslog or statsd; a slow backend   | a reply still on its way is lost; the client's next datagram opens a new flow, on a backend selected again (the same one under `HRW` / `MAGLEV`) |
| one datagram and its reply           | a DNS lookup                                        | none: the exchange was over                                         |
| one client datagram, then replies    | a client that subscribed once and only listens      | the replies stop reaching it until it sends again                   |

Nothing changes below the cap: a table with a free slot displaces nobody, and
`max_flows` remains the number of flows, and of upstream sockets, a listener
can hold.

Full or not, the flow tables take nothing of `max_connections`: a worker that
holds as many flows as they allow still accepts HTTP, HTTPS and TCP connections.
What they share is the file descriptors. Each worker needs one for each flow and
two or more for each connection, so give its soft `RLIMIT_NOFILE` (`LimitNOFILE`
of the systemd unit) at least the sum of the `max_flows` of its UDP listeners,
plus `2 * max_connections`, plus a margin. An automatic `max_flows` counts for
the smaller of `max_connections` and 70 % of that limit, **for each listener**.
Below that, a flood that fills the tables leaves no descriptor for a new
connection. Lower `max_flows` or raise the limit.

The listener logs one `warn` line when its table first displaces or drops a
new flow, then at most one line every 60 seconds carrying the counts since
the previous one, so the volume of the log does not follow the volume of
datagrams:

```
WARN  WRK-00  [- - - -]  UDP  Listener(token=3, address=0.0.0.0:53)  >>> flow table full (4096 flows, max_flows 4096): since the last report, 812 new flow(s) took the slot of a flow that was not yet a conversation and 0 were dropped because every flow was one. Reported at most once every 60 seconds; udp.flows.evicted.table_full and udp.flows.shed count each one
```

The first line of an episode reports the one new flow that caused it; the
lines after it carry a minute each. A non-zero second count is the one to act
on: the table is full of flows that look like clients being served, so either
`max_flows` (or the file-descriptor limit it is derived from) is too small
for the listener's real load, or the listener is under the two-datagram flood
described below.

This is a heuristic, of the kind Linux conntrack applies when its own table
is full (an entry that is not *assured* is dropped to admit a new one), and
it has the same limits:

- a sender that forges its source can send a second datagram after a guessed
  delay; if the backend answered the first in between, that flow becomes a
  conversation. Holding a slot now takes two timed datagrams per source and
  an answering backend, where one datagram was enough;
- a backend that never answers makes no flow a conversation, so a one-way
  listener (syslog, statsd) at its cap simply turns over, oldest flow first.
  That costs a one-way flow nothing but its backend affinity under
  `ROUND_ROBIN`;
- a client that sent a single datagram and then only receives is displaced
  like any other flow that is not a conversation, after every flow idler
  than itself.

Three settings bound it further. `responses = 1` on a request/reply cluster
(DNS) closes each flow at its reply, so a legitimate exchange never waits in
the table at all. `max_connections_per_ip` / `max_connections_per_subnet` on
the cluster keep one source address or subnet from holding more than its
share, and are checked before the cap: a source at its limit is dropped and
displaces nobody. A shorter `front_timeout` / `back_timeout` returns idle
slots sooner. None of them is a substitute for filtering forged sources
upstream of Sōzu (BCP 38) where that is possible.

##### UDP frontend identity

**One UDP frontend per address, across every cluster.** A UDP frontend is
stored under its **cluster id, address and tags** together, but the *address*
alone is exclusive: `frontend udp add` refuses an address another frontend
already holds, whatever cluster that frontend belongs to.

UDP has no routing discriminator. A datagram carries no SNI, no `Host` header
and no path, so the listener address **is** the entire routing key and no
attribute of an incoming datagram could pick between two frontends bound to it.
A TCP listener legitimately hosts several frontends because `(address, sni,
alpn)` discriminates between them; UDP has no equivalent. The worker agrees by
construction — it keeps exactly one cluster and one tag set per listener
address — so a second frontend on one address was never a routed alternative,
it silently replaced the first.

```bash
sozu --config /etc/sozu/config.toml frontend udp add --id dns --address 0.0.0.0:53 --tags owner=team-a
sozu --config /etc/sozu/config.toml frontend udp remove --id dns --address 0.0.0.0:53 --tags owner=team-a
```

A second claim on `0.0.0.0:53` — from `dns` with different tags, or from any
other cluster — is refused with `UDP frontend address <addr> is already claimed
by another frontend`. Remove the frontend holding the address first, then add
the new one; `sozu frontend list` shows which frontend currently holds it. (The
message reports the contested address plus byte-length metadata rather than the
current owner's cluster id and tags: cluster identifiers and tags are redacted
from error text under the [sensitive-value logging
boundary](./observability.md#sensitive-value-logging-boundary).)

The tags stay part of the **removal** identity, so omitting `--tags` on the
remove does **not** clear a frontend that was added with them: the request
matches nothing and answers `NoChange`. It is a clean no-op — the main process
refuses a request it cannot apply *before* fanning it out, so no worker ever
sees it and no listener stops routing. Repeat the `--tags` the frontend was
added with.

> **Note:** UDP emits no access log today, and nothing in the UDP datapath reads
> a frontend's tags. On a UDP frontend `--tags` is identity and metadata only —
> it is carried by `sozu frontend list` and `sozu cluster tags`, and it names
> which frontend a `frontend udp remove` drops. The worker log has one line for
> each flow that ends, at level `info`, which names the client, the backend and
> why the flow ended: `idle` (it timed out), `responses reached`,
> `requests reached`, `displaced` (it gave its slot in a full table), `aborted`
> (its socket to the backend could not be opened) or `drain` (its listener was
> removed or deactivated, or the worker stops).

###### Upgrading from a configuration with two frontends on one UDP address

Earlier versions admitted two UDP frontends on one address and left the
datapath to collapse them. The effective cluster for such an address **can
change** when you reload or replay a state that contains such a pair:

- Before, the *last* entry applied won — each `AddUdpFrontend` overwrote the
  listener's cluster and tags. For two entries in **different clusters** the
  outcome was not even stable: the main process emits its saved entries by
  iterating a hash map whose order differs per process, so which cluster ended
  up serving the address could flip between restarts of the same saved state.
- Now the *first* entry applied wins and every later claim on that address is
  refused, so the address serves one defined cluster.

Nothing aborts. `LoadState` and a static-configuration reload both skip an
entry the state refuses, log
`skipping an entry the state refused` / `Skipping a config entry the state
refused` at `warn`, and count it — `LoadState` reports
`load_state: skipped N invalid entries`. Every other entry still applies.

**Delete the duplicate before you upgrade the main process.** A hot main-process
upgrade (`sozu upgrade`) does not re-validate the state: the new main
process inherits the serialized state verbatim, so an existing pair arrives
intact. What happens next depends on the build:

- A **release** build carries it until the next reload, state replay or live
  `frontend udp add` refuses it — the behaviour described above.
- A build with **debug assertions** aborts the main process instead. Saving the
  state, and forking a worker, both replay the generated requests into a fresh
  state and assert that every one of them applies; the pair's second entry no
  longer does, so the next `sozu state save` — or the next worker fork — fails
  with `every request from generate_requests must replay cleanly`. The
  assertion is right: a state holding such a pair cannot round-trip through
  `state save` / `state load`, and it says so.

So check for UDP addresses claimed more than once *before* upgrading — `sozu
frontend list` lists every UDP frontend with its address and cluster — and
delete the frontend you do not want to keep. The surviving cluster is then your
choice rather than an artefact of replay order, and no inherited pair reaches
the generated-request replay.

Sōzu deliberately does not resolve an inherited pair for you. An upgrade
re-attaches the running worker processes rather than restarting them, so the
new main process cannot know which of the two the workers are already serving;
picking one itself would silently resolve — and could invert — the very
ambiguity this rule exists to reject.

<a id="udp-limitations"></a>

##### UDP limitations

- **Limits and state are per worker.** Every worker binds the listener
  (`SO_REUSEPORT`), and the Linux kernel gives each client address and port to
  one of them. The flow table, `max_flows`, the per-source flow counters and the
  position of `ROUND_ROBIN` belong to one worker. With N workers, a listener
  holds up to N times `max_flows` flows, and one source address that uses many
  source ports holds up to N times its limit. `HRW` and `MAGLEV` give a client
  the same backend in every worker, as long as the workers agree on which
  backends are up. When a worker stops or starts, the kernel spreads the clients
  again, and a client that reaches another worker opens a new flow there.
- **Flows reset on hot-upgrade.** On a zero-downtime upgrade the **listener
  socket** is handed to the new worker over SCM_RIGHTS, but per-flow state (the
  flow table and the per-flow connected upstream sockets) lives in the old
  worker's heap and is **not migrated**. On soft-stop the old worker admits no
  new flow and closes its existing flows at once, without waiting out their
  idle timeout, while the new worker serves new flows. For
  short datagram flows (DNS = one request + reply) this is near-invisible; a
  flow caught in-flight loses at most a datagram and the client retries.
- **Listen on the address that the clients use.** On a wildcard address
  (`0.0.0.0` or `[::]`), the system chooses the source address of the answers. On
  a machine with several addresses, it may not be the one that the client wrote
  to, and most clients ignore such an answer. Declare one listener per address
  there.
- **Plaintext only.** No DTLS termination, no QUIC/HTTP3 CID-aware routing, no
  UDP-over-HTTP tunnelling.
- **Other non-goals:** Direct Server Return (DSR), io_uring / XDP / eBPF
  datapaths, choosing the worker of a datagram with an eBPF `SK_REUSEPORT`
  program, inbound UDP PROXY-protocol decode, and transparent
  (`IP_TRANSPARENT`) return are all out of scope.

### Clusters

You can declare the list of your _clusters_ under the `[clusters]` section. They
follow the format:

_Mandatory parameters:_

```toml
[clusters]

[clusters.NameOfYourCluster]
# possible values are http or tcp
# https proxies will use http here
protocol = "http"

# per cluster load balancing algorithm. The possible values are
# "ROUND_ROBIN", "RANDOM", "LEAST_LOADED", "POWER_OF_TWO", "HRW" and
# "MAGLEV". HRW and MAGLEV pin each client to one backend (see "Client
# affinity" below, and "UDP clusters"). Defaults to "ROUND_ROBIN"
# load_balancing = "ROUND_ROBIN"

# what LEAST_LOADED and POWER_OF_TWO measure: "CONNECTIONS" (the default),
# "REQUESTS" (HTTP clusters only), "CONNECTION_TIME" or "REQUEST_LATENCY" (HTTP
# clusters only), see "Load metric" below
# load_metric = "CONNECTIONS"

# with HRW or MAGLEV, key each client on a request header or cookie instead of
# its source IP (HTTP clusters only, at most one of the two)
# affinity_header = "X-Tenant"
# affinity_cookie = "tenant"

# force cluster to redirect http traffic to https
# https_redirect = true

# keep each client on the backend that answered it first, with a cookie named
# by the `sticky_name` of the listener (HTTP clusters only)
# sticky_session = true

# when health checks mark every backend down, refuse (HTTP 503, TCP close,
# no new UDP flow) instead of routing to them anyway. Defaults to true; see
# "Fail-open and fail-closed" under "Backend health checks"
# fail_open = false

# default cap on the connections each worker keeps open to one backend of
# this cluster, for every backend without its own `max_connections` (see
# "Per-backend connection caps" below). Unset or 0: unlimited
# max_connections_per_backend = 64

frontends = [
  { address = "0.0.0.0:8080", hostname = "lolcatho.st" },
  { address = "0.0.0.0:8443", hostname = "lolcatho.st", certificate = "../lib/assets/certificate.pem", key = "../lib/assets/key.pem", certificate_chain = "../lib/assets/certificate_chain.pem" }
]
# additional options for frontends:
# position: "TREE" (default), "PRE" or "POST", in upper case — see
# "Catch-all hostname" below for `hostname = "*"` with `position = "POST"`
# priority: which HTTP or HTTPS frontend answers when several match, the highest
# first (default 0) — see "Explicit priority" below

backends  = [
  { address = "127.0.0.1:1026" }
]
# additional options for backends: weight, sticky_id, backup, backend_id,
# unix_path, max_connections (per-worker connection cap: unset inherits
# max_connections_per_backend, 0 is unlimited)
```

Some keys belong to one protocol. A TCP cluster relays bytes, so the keys about
HTTP requests load and have no effect on it: `sticky_session`, `https_redirect`,
`http2`, `answers`, `authorized_hashes` and the like on the cluster, `method`,
`redirect`, `required_auth`, `headers` and the like on its frontends. The same
goes for `hostname` and `alpn` on a UDP frontend, for the `udp` table of a cluster
without a UDP frontend, and for `send_proxy` on an HTTP or a UDP cluster. Sōzu
warns of them when it loads the file, in one line per cluster or frontend:

```txt
warning: TCP frontend 0.0.0.0:9443: required_auth has no effect, a TCP cluster relays bytes and reads no request in them. The next major version of Sōzu will refuse such a file
```

A few of these keys are refused instead, such as `path`, `certificate` or
`priority` on a TCP frontend.

A backend `address` is either a socket address (`"127.0.0.1:1026"`,
`"[::1]:1026"`) or a `host:port` such as `"ingress.internal:1026"`
([#347](https://github.com/sozu-proxy/sozu/issues/347)). A name is resolved
**once, when the configuration file is loaded** — at startup, and when
`sozu reload` reads it again (see
[Reloading the file](#reloading-the-file)) — with the system resolver
(`/etc/hosts`, then DNS, as `getaddrinfo` does). Sōzu does not re-resolve it
while running: a DNS change reaches the proxy only through `sozu reload` or a
restart. Workers and the command channel only ever see socket addresses;
`sozu backend add` still takes one. The other `sozu` control commands (status,
shutdown, `backend remove`, …) read the file for their own settings only and
never resolve its backend names; `sozu config check` does. A host made only of
digits and dots must be a valid IP literal: `010.0.0.1:80` and `1.2.3:80` are
refused rather than read as `8.0.0.1` and `1.2.0.3`.

Each distinct address the name resolves to becomes its own backend, in sorted
address order, carrying the entry's `weight` and `backup`. Its id is derived
from the entry and the address, so the same answer always yields the same ids:
`<backend_id>-<address>` when the entry sets `backend_id`,
`<cluster_id>-<host:port>-<address>` otherwise (for example
`MyCluster-ingress.internal:1026-10.0.0.2:1026`). A configured `sticky_id` is
suffixed with `-<address>` as well, so each resolved backend keeps a sticky id
of its own that does not change when the answer grows or shrinks. A
socket-address literal is never resolved and keeps its configured
`backend_id`, or the positional default `<cluster_id>-<index>-<address>`, where
`<index>` is its position in the cluster's `backends` list as written in the
file, so a name's answer size never moves it.

When the entry sets `unix_path`, every resolved address carries it too (see
[UNIX domain socket backends](#unix-domain-socket-backends)). A name that
resolves to N addresses therefore makes N backends, each with its own identity
and its own load-balancing share, that all dial the same UNIX socket.
Uniqueness of a unix backend's address is checked after resolution: a resolved
address that collides with another backend of the cluster refuses the whole
file, and a `sozu reload` of it is rejected.

A name that does not resolve, or an address with no port, refuses the whole
file with an error naming the cluster and the entry, for example
`cluster MyCluster: cannot resolve backend address "ingress.internal:1026": …`.
A `sozu reload` of such a file is rejected and the running configuration stays
in place.

A cluster owns the frontends and backends declared under it. Removing the
cluster at runtime (`sozu cluster remove`, the `RemoveCluster` order) removes
them with it, for every protocol, in the main process state and in every
worker: a request to its hostnames gets the listener's 404 (unless another
cluster's wildcard or catch-all route also covers the hostname, which then
serves it), a new connection on its TCP listeners is closed, and a session
already established drains on the backend connection it holds. A frontend with no cluster (a deny or answer
route) is not removed. While the cluster [shares the requests of a
frontend](#sharing-the-requests-of-a-frontend-between-clusters) with others, the
removal is refused. See "Remove a cluster" in `doc/configure_cli.md`.

A backend belongs to its cluster, while a frontend does not: an `AddBackend`
order (`sozu backend add`) naming a cluster that was never added, or was
removed, is refused by the main process and by every worker, so no backend
outlives its cluster. The configuration file always adds a cluster before its
backends, and so does a saved state written by `SaveState`.

The load balancing policies differ in what they select and in how much of the
backend set they read on every request:

| value | selection | load reads per request |
|---|---|---|
| `ROUND_ROBIN` | next backend in declaration order, each picked in proportion to `weight` | none |
| `RANDOM` | one backend drawn at random, weighted by `weight` | none |
| `LEAST_LOADED` | the backend of the whole set with the least load per unit of `weight` | `n` |
| `POWER_OF_TWO` | two backends drawn at random, the one with less load per unit of `weight` wins | 2 |
| `HRW` | rendezvous hashing on the client key, scaled by `weight` (see "Client affinity") | none |
| `MAGLEV` | consistent hashing on the client key, slot share proportional to `weight` (see "Client affinity") | none |

**Every policy honours `weight`.** An unset `weight` defaults to 100.

- `ROUND_ROBIN` runs smooth weighted round robin (the scheme of nginx's
  upstream module): over every `Σw` selections a backend of weight `w` is
  picked exactly `w` times, and the picks interleave rather than bunch —
  weights `5`, `1`, `1` select `a a b a c a a`, not `a a a a a b c`. When every
  candidate carries the same weight, the usual case, it is the plain cursor
  over the declaration order, so an unweighted cluster selects exactly as it
  did before `ROUND_ROBIN` read the weight.
- `LEAST_LOADED` and `POWER_OF_TWO` compare each candidate's load divided by
  its weight: a backend of weight 200 that serves 10 connections is as loaded as
  one of weight 100 carrying 5. With equal weights the comparison is the one
  on raw loads, and ties break as before (the first in declaration order for
  `LEAST_LOADED`, a seeded coin flip for `POWER_OF_TWO`).
  What a weight gives to backends with nothing in flight, which is how a client
  that sends its requests one after the other finds them each time, depends on
  the `load_metric`:
  - Under `CONNECTIONS` and `REQUESTS` they tie whatever they weigh, and a tie
    between **different** weights is shared by weight. `LEAST_LOADED` runs the
    smooth weighted round robin of `ROUND_ROBIN` over the tied backends, as
    `least_conn` does in nginx: 400 such requests reach two backends of weight 70
    and 30 as 280 and 120. `POWER_OF_TWO` flips a coin that falls in the same
    proportion. Over two backends each gets its share on average. Over more, the
    two that it draws do not depend on the weights, so idle backends get close to
    their share and not exactly it: weights `80`, `10` and `10` give 59, 20 and 20
    of 100 requests.
  - Under `REQUEST_LATENCY` every request is shared that way, busy backends or
    not, and the share of a backend also depends on how fast it answers. See
    "Request latency as the load" below.
  - Under `CONNECTION_TIME` they do not tie, and the weights only hold while many
    connections are in use. Of two backends of weight 70 and 30 that connect as
    fast, the first gets nearly all the connections of a client that opens them
    one after the other, and half of them at one every ten seconds.
- `RANDOM` feeds it straight into its weighted draw.
- `HRW` multiplies each backend's rendezvous score by it, and `MAGLEV` gives
  each backend a share of lookup-table slots proportional to it. Asked for a
  backend with no client key, each falls back to `ROUND_ROBIN`, weighted as
  above. Every datapath supplies a key (below), so that fallback is reached
  only by a request with no source address.

A `weight` of `0` or below counts as `1` under `ROUND_ROBIN`, `LEAST_LOADED`,
`POWER_OF_TWO`, `HRW` and `MAGLEV`: the backend keeps the smallest share and
is never taken out of rotation. `RANDOM` alone reads the raw value: a backend
of weight `0` among positive weights is never drawn, and a negative weight, or
weights that are all `0`, make it draw uniformly. To stop sending traffic to a
backend, remove it or mark it `backup` rather than setting its weight to `0`.

**One address is one share.** A cluster may declare several backend ids at the
same address (their identity is the `(backend_id, address)` pair, so removing
or health-checking one leaves the other untouched). Every policy treats such
an address as **one** candidate, so it receives the share of one backend, not
one share per id: with `A` and `B` at one address, `C` at another and equal
weights, each address takes half the traffic under every policy. Among the ids
of an address that can take a connection, the heaviest represents it — the
first in declaration order when their weights are equal, the usual case — and
the address weighs what that id weighs. That id is the one selected.
`LEAST_LOADED` and `POWER_OF_TWO` compare an address's load as the sum of the
connection (or request) counts of all its ids, eligible or not, since they all
reach the same server; under `CONNECTION_TIME` and `REQUEST_LATENCY` they read
the representative's own average, a latency rather than a count, and under
`REQUEST_LATENCY` the requests of the whole address as well. An id that is down, backing off or excluded by a retry never
represents its address while a sibling there can take a connection: the
sibling serves instead. `MAGLEV` builds its table over the full configured set,
health aside, so an address claims the slots of one backend weighted by the
heaviest of all its ids, healthy or not. This is the rule `HRW` has always
applied, since it scores an address, not an id; the other policies follow it
since 2026-10-04 (`outranks_at_address` in `crates/proto/src/load_balancing.rs`), and
placement still keys on the address, so renaming an id without moving it
leaves `HRW`, `MAGLEV` and shard placement unchanged.

The ids sharing an address are linked when the backend list or a backend's
configuration changes, never per request. A cluster without a shared address
pays nothing for this rule. One with shared addresses pays, per selection, a
pass over the candidates plus, for each shared address of `g` ids, at most `g²`
steps over that address's own ids (about `g²/2` in practice) — never a cost
growing with the square of the cluster — and allocates nothing. Relinking on
a change costs the same: linear in the cluster plus `g²` per shared address.

#### UNIX domain socket backends

An HTTP, HTTPS or TCP backend can be reached over a UNIX domain stream socket
instead of TCP ([#152](https://github.com/sozu-proxy/sozu/issues/152)): set
`unix_path` to an absolute filesystem path, or to `@name` for a socket in the
Linux abstract namespace (no file on disk; refused on other platforms).

```toml
backends = [
  { address = "127.0.0.1:10001", unix_path = "/run/app/http.sock" },
  { address = "127.0.0.1:10002", unix_path = "@app-http" },
]
```

`address` stays mandatory: sozu keeps identifying a backend by it (removal,
retry exclusion, `HRW`/`MAGLEV`/shard placement, the "one address is one
share" rule above, events and the `Host` of an HTTP health probe without `sni`), but never
dials it when `unix_path` is set. Give each unix backend an address used by
no other backend of the cluster; the configuration loader refuses a shared one.
In a file, that identity may also be a `host:port` name: `unix_path` is then
carried by every address the name resolves to, as described with the DNS
resolution semantics above, and the uniqueness check runs on the resolved
addresses.
At runtime the same field is `AddBackend.unix_path`, carried by its own
request, `AddUnixBackend` (`Request` field 72), and
`sozu backend add --unix-path <path>` sets it. `RequestType::add_backend`
picks the verb: a backend with a `unix_path` is `AddUnixBackend`, any other
stays `AddBackend`, and the main process rewrites every request it fans out to
the workers to that verb, so an `AddBackend` that carries a `unix_path` never
reaches a worker. A process that predates UNIX backends cannot decode field
72: it reads the request as empty, so it never registers the backend and never
dials `address` over TCP. An old main process logs `empty request sent by
client` and sends the client no answer. An old worker logs `Could not execute
order on config state` and routes the request to no proxy, so it sends no
response either. This guarantee covers the request the CLI and
`RequestType::add_backend` build; a third-party client that puts `unix_path` on the historical
`AddBackend` is outside it, since an older decoder drops that field. Between
`sozu upgrade` and the replacement of the last old worker, a UNIX backend is
therefore served only by the upgraded workers.
Backends without `unix_path` keep `AddBackend` and work across versions as
before. **Rolling back** to a version that predates UNIX backends: such a
version stops reading a saved state file at the first `AddUnixBackend` record,
and every record after it is lost, so remove the UNIX backends (and their
configuration keys, which an older version refuses), then save the state
again. The main process and every worker refuse a `unix_path` that is not
absolute, does not fit a `sockaddr_un` (107 bytes) or holds a NUL byte. UDP is
not supported: datagrams are relayed over UDP sockets only. The configuration
file and the main process's state both refuse a `unix_path` backend on a UDP
cluster (a cluster with a UDP frontend or UDP settings), whichever order the
backend and the cluster's UDP frontend arrive in.

The socket is dialed nonblocking like a TCP backend, so a missing socket file
or a full accept queue counts as a failed connection (below), and health
checks probe it over the same socket. Every HTTP, HTTPS and TCP backend
connection goes through that one dial, so HTTP/2 backends, WebSocket upgrades
and `send_proxy` take the same path; the end-to-end tests cover HTTP/1.1 and
TCP passthrough. Logs render the backend's `address`, and a failed dial's
error names the socket path; `TCP_NODELAY` is not set and the RTT gauges stay
empty for these connections, since a UNIX socket has neither.

#### Backend connection failover

A backend connection that fails to establish is retried on another backend
of the cluster ([#1800](https://github.com/sozu-proxy/sozu/issues/1800)).
Four outcomes count as a failed connection:

- the connect fails at once: no route to the backend, no local port left to
  reach it, or a `unix_path` whose service is stopped or too busy to accept;
- the backend refuses it;
- it is still not established when the listener's `connect_timeout` expires —
  the backend accepts nothing, its SYN is dropped or its accept queue is full;
- the socket reports an error (`SO_ERROR`) when the dial completes.

Each failure is counted against the backend as the refused case always was:
`backend.connections.error` is incremented and the backend's retry policy
puts it in its back-off window, which is what keeps the load balancer off it
for the next requests (`backend.down` once it keeps failing). No byte of the
request has reached that backend, so the request goes back through backend
selection, on an HTTP/1.1 or an HTTP/2 frontend, and for a cluster with
`http2 = true` as well: a request is encoded for an HTTP/2 backend only once
that connection is established.

**Attempts.** A request may try `max_connection_attempts` backend
connections, the first included: `5` by default, set globally and overridable
per cluster:

```toml
max_connection_attempts = 5       # global, 1-255

[clusters.NameOfYourCluster]
max_connection_attempts = 3       # this cluster only, 1-255
```

When they are all spent on failed connections the request is answered `503`
(`backend.connect.retries_exhausted`), as it was with the former hard-coded
budget of three. A `504` is answered when the backend accepted the connection
and then sent no response within `back_timeout` (access-log message
`backend_timeout`): the request may have reached it, so it is not sent
elsewhere. A `504` is also answered when the frontend timeout expires while
the request still waits on a backend, failover included (access-log message
`client_timeout_during_response`, below).

**Status change for alerting.** A request whose every attempted backend is
unreachable — connect timeout or refused — is now answered `503`. Before
[#1800](https://github.com/sozu-proxy/sozu/issues/1800) a connect timeout
answered `504`. A request arriving while every backend is in its back-off
window also fails fast with `503`, without dialling. Alerts keyed on the `504`
rate to detect dead backends should watch `503`,
`backend.connections.error` and `backend.connect.retries_exhausted` instead.

**On an HTTP/1.1 frontend the whole failover is bounded by `front_timeout`.**
The listener's `front_timeout` is armed when the request is first linked to a
backend and is not pushed out when it is retried on another one. Each failed
attempt can take up to `connect_timeout`, so the worst case of an attempt
budget is `max_connection_attempts × connect_timeout`; when `front_timeout`
expires first, the request is answered `504`
(`client_timeout_during_response`). Keep `connect_timeout` well below
`front_timeout / max_connection_attempts` — the defaults, 3 s against 60 s /
5, leave room — so that every attempt can be spent before the client is
answered. On an HTTP/2 frontend the timer belongs to the connection, not to
the stream: the first link of every new stream (its `attempts` is 0) and
ordinary frame activity on the connection re-arm it, so on a busy HTTP/2
connection a failover is bounded only by `max_connection_attempts ×
connect_timeout` (15 s with the defaults), not by `front_timeout`. The stream idle
timeout bounds it too: a value set in `h2_stream_idle_timeout_seconds` includes the
connections, and the default one leaves them `front_timeout` at most (see
[The default stream idle timeout](#the-default-stream-idle-timeout)). The stream is then
reset with `CANCEL`.

A failing-over request is normally `Linked` to the backend being dialled when
the frontend timer fires, so it gets the `504` above. One still in `Link` state
— waiting to be linked, not yet dialled — gets `503` instead, with no
access-log message (the `Link` arm of the frontend timeout).

**Back-off and slow failures.** A failed backend's first back-off lasts one
second and grows with each consecutive failure: after the `n`-th, a random wait
of at least one second and below `2^(n-1)` seconds, with `n - 1` capped at 6. With a `connect_timeout` longer
than the current back-off, a blackholed backend is selectable again by the
next request, which pays one `connect_timeout` before failing over, until its
back-off has grown or a `health_check` removes it.

**Stale keep-alive replays.** The same budget bounds the replay of an
idempotent request written to a kept connection the backend had already closed
("Stale-upstream retry" below). The replay goes on a new connection, so a
backend that restarts behind many connections at rest costs a request one
attempt. Only a backend at its `max_connections`, where no new connection may
open, makes the replay take another one at rest.

**Each retry skips the backends that already failed for the request**,
whatever the `load_balancing` policy: they are left out of the candidates the
policy picks from. A failed backend is normally out of them already, held by
its back-off; the exclusion matters when the back-off ends while the request
is still retrying, which a `connect_timeout` as long as the back-off makes
routine. When every backend that can take a connection has already failed for
this request, the selection runs as if nothing had been tried, fail-open
regime included (see [health_checks.md](./health_checks.md)), so the request
retries one of them rather than being refused while attempts remain. A
sticky-session cookie naming a backend that failed for the request is not
followed.

**At runtime.** The cluster budget is part of the cluster's configuration:
set it with `sozu cluster add --max-connection-attempts <n>`, or on a running
cluster with `sozu cluster connection-attempts set --id <id> <n>` (and
`unset --id <id>` to inherit the global value again), which re-sends the
cluster with that field changed; it is saved with the state like the rest of
the cluster. `sozu connection-attempts set <n>` changes the global budget on
every running worker. Like `connection-limit set`, that change is not saved:
a worker started later reads `max_connection_attempts` from the configuration
file, so mirror the change there to make it durable.

TCP clusters apply the same budget, global or per cluster, to the refused
connections they retry, and to the connects that fail at once: no route to the
backend, no local port left, or no service listening on its `unix_path`. A TCP
backend whose connect times out still closes the client connection, but the
timeout is counted against that backend as a refused connection is, so a
blackholed TCP backend enters its back-off window.

A per-cluster `health_check` remains the way to take a dead backend out of
rotation before any request pays a connect timeout on it; see
[health_checks.md](./health_checks.md).

#### Passive failure detection

Every cluster watches its backends through the traffic it sends them, health
check or not. Three cluster keys tune that passive detection
([#1985](https://github.com/sozu-proxy/sozu/issues/1985)); a cluster without
them behaves exactly as before they existed — six failed connections take a
backend down, it gets trial traffic each time its back-off window ends, and
one successful connection brings it back:

| Key           | Values                              | Default     | Meaning |
| ------------- | ----------------------------------- | ----------- | ------- |
| `error_limit` | `1`-`1000`                          | `6`         | Consecutive counted failures that take a backend down. Outside the range is refused at load, by the CLI, by the main process and by every worker. |
| `on_error`    | `"backoff"`, `"mark_down"`          | `"backoff"` | At the limit: `backoff` reports the backend down and gives it trial traffic when each back-off window ends; `mark_down` takes it out of selection until its active health check passes `healthy_threshold` times in a row. `mark_down` requires a `health_check`. |
| `observe`     | `"connect"`, `"layer4"`, `"layer7"` | `"connect"` | Which failures count: failed connections only; also resets, socket errors and backend connections that die owing a response; also every 5xx the backend sends (never one Sōzu answers itself). Under `layer4` and `layer7` only a success at that level — a complete response, a response below 500 — resets the count, not a mere connection. `layer7` is refused on a `protocol = "tcp"` cluster. |

```toml
[clusters.NameOfYourCluster]
protocol = "http"
error_limit = 3          # 1-1000, default 6
on_error = "mark_down"   # or "backoff" (default); mark_down requires health_check
observe = "layer7"       # or "connect" (default) or "layer4"

[clusters.NameOfYourCluster.health_check]
uri = "/health"
healthy_threshold = 2    # passes needed after the mark to put the backend back
```

A failure observed on an established connection opens no back-off window of
its own: only the one that reaches `error_limit` does, so one bad response
never takes a backend out of rotation and a run of them does. A failed
connection still opens a window each time. The window is drawn as described in
"Backend connection failover", its exponent capped at 6 whatever the limit, so
it never passes 63 s. A backend marked down by `mark_down` is still a fail-open
candidate when no backend of its cluster can take a request (see
[health_checks.md](./health_checks.md)). An update of the cluster applies to
the backends it already has, keeping the failures they counted.

The CLI takes `sozu cluster add --error-limit <n> --on-error backoff
--observe connect|layer4|layer7`; it refuses `--on-error mark_down`, because
`sozu cluster add` sends no health check and an `AddCluster` without one
removes the cluster's. Set `mark_down` in the configuration file, beside the
`health_check`. `sozu cluster health-check remove` is refused on a
`mark_down` cluster: switch it back to `backoff` first.

**Before setting them.** The three keys are `Cluster` fields 26-28, additive
on the existing `AddCluster` message, so they are **not** fail-closed: an
older worker ignores them and keeps the defaults, and an older `sozu` CLI that
patches a cluster by read-modify-write (`sozu cluster h2 enable|disable`)
re-sends it without them, resetting them on every worker. Upgrade the main
process, every worker and the CLI first. Full semantics, what is and is not
counted, and the metrics: [health_checks.md](./health_checks.md#passive-failure-detection).

#### Client affinity

`HRW` and `MAGLEV` pin each client to one backend: each request or TCP session
with the same client key lands on the same backend,
on every worker and across restarts, for as long as that backend stays in the
cluster and healthy. When a backend is added or removed only the keys it wins
or held move. The key is:

| datapath | client key |
|---|---|
| UDP | the client source IP, or source IP and port, per `[clusters.<id>.udp] affinity_key` (see "UDP clusters") |
| TCP | the client source IP |
| HTTP, HTTPS | the value of `affinity_header` or `affinity_cookie` when set and present in the request, else the client source IP |

The client source IP is the source announced by the PROXY protocol when the
listener (HTTP/HTTPS `expect_proxy`) or the cluster (TCP) expects one, else the
socket peer. An IPv4 client reported by a dual-stack listener as
`::ffff:a.b.c.d` keys as `a.b.c.d`.

| key | default | description |
|---|---|---|
| `affinity_header` | unset | Key HTTP/HTTPS clients on the value of this request header, its name matched case-insensitively, first occurrence. A request without it, or with it empty, is keyed on its source IP. A trailer field of that name does not count. |
| `affinity_cookie` | unset | Same, on the value of this request cookie, its name matched exactly (RFC 6265). |

At most one of the two may be set, and the name must be an RFC 9110 token.
`Host` and `Cookie` are refused as `affinity_header`: Sōzu keeps neither as a
header (H1 folds `Host` into the request authority, H2 sends `:authority`, and
cookies are parsed into a jar — key on one with `affinity_cookie`). An
`affinity_cookie` named like the listener's sticky-session cookie is read from
the value Sōzu captured before removing that cookie from the request. Values
are hashed as sent, but for the spaces and tabs around a header value, which
Sōzu removes over HTTP/1.1 and HTTP/2 alike, so a value made only of them
counts as empty. A quoted cookie value and its unquoted spelling are two
different keys.

A cluster that names either key may not serve a TCP frontend: a TCP session
has no request to read one from and always keys on the source IP. The main
process refuses the combination in both orders — an `AddCluster` naming a key
for a cluster that already has a TCP frontend, and an `AddTcpFrontend` joining a
cluster that names one — and the configuration file refuses either key on a
`protocol = "tcp"` cluster. Both keys are hot-updatable: re-adding the cluster
(`AddCluster`) applies the new key source from the next request. Every other
policy ignores both and derives no key, so it selects exactly as before —
unless the cluster is shuffle-sharded (see "Shuffle sharding"), which derives
the key under every policy to draw the client's shard.

A client header the listener's forwarding or anti-spoofing policy removes
(`X-Forwarded-For` under a `forwarded_headers` mode that strips the client's
copy, `X-Real-IP` with `elide_x_real_ip`, a malformed `Forwarded` line) is gone
before the key is derived, so keying on it falls back to the source IP.

Three behaviours to know:

- **A sticky session wins.** On a cluster with `sticky_session`, a cookie
  naming a live backend is honoured; the key decides only where a client
  without a usable sticky cookie lands.
- **The key is that of the request, not of the connection.** Two requests on one
  client connection, kept HTTP/1.1 or HTTP/2, go where their own keys lead.
  Behind an upstream proxy or CDN that carries several tenants over the same
  connections, each tenant therefore reaches its own backend. The exception is a
  client that authenticated its backend connection with NTLM or Negotiate: its
  requests follow that connection (see "Shared backend connections").
- **A header or cookie key is chosen by the client.** It spreads clients over
  backends; it does not stop a client from picking its backend by picking its
  value, exactly as a sticky-session cookie does not.

**Check before upgrading to a release carrying [#524](https://github.com/sozu-proxy/sozu/issues/524).**
An HTTP, HTTPS or TCP cluster already configured with `HRW` or `MAGLEV` ran
round-robin before it — the policy received no key — and now pins each client by
its source IP. Review such clusters whose clients reach Sōzu from few addresses:
behind a NAT, or behind an L4 load balancer that does not send the PROXY
protocol, all clients share one or a few source IPs and so land on one or a few
backends. Switch those clusters to another policy, enable the PROXY protocol on
the balancer and the listener, or key them with `affinity_header` /
`affinity_cookie`.

#### Shuffle sharding

Shuffle sharding isolates clients from one another: each client is served by a
small **shard** of the cluster's backends instead of all of them, so a client
that overloads or poisons its backends takes down only the clients whose shard
lies entirely inside its own. Colm MacCárthaigh's
[*Workload isolation using shuffle sharding*](https://aws.amazon.com/builders-library/workload-isolation-using-shuffle-sharding/)
(Amazon Builders' Library, 2019) is the reference: with `N` backends in shards
of `k` there are `C(N, k)` distinct shards against `N / k` plain partitions —
eight backends in shards of two give `C(8, 2) = 28` shards instead of 4
partitions, so any two clients share their whole shard with probability 1/28
instead of 1/4. The gain grows quickly with `N` and is negligible on small
clusters, which is why sharding applies only from `shard_min_backends`.

Sōzu takes a client's shard as the top `k` of the
[rendezvous (HRW) ranking](https://doi.org/10.1109/90.663936) (David Thaler and
Chinya Ravishankar, *Using name-based mappings to increase hit rates*, IEEE/ACM
Transactions on Networking, 1998) of its client key — the same key and the same
weighted score `HRW` uses, see "Client affinity" — over the cluster's
**configured** primary addresses, healthy or not. Several ids at one address
count as one address (see "One address is one share" above): it is ranked
once, and a shard that holds it holds every primary id there, so a sibling
can serve when the address's representative is down. That makes a shard:

- **the same on every worker and across restarts**, since the key and the
  ranking are pure functions of the client and the backend addresses. On HTTP,
  HTTPS and TCP the key hash is Sōzu's own seeded FNV and does not change
  between builds; on UDP the affinity key (the source IP, or source IP and port
  per `affinity_key`) is hashed with the standard library's
  `DefaultHasher`, whose algorithm Rust does not promise to keep across
  toolchain versions, so a UDP client's shard may move after an upgrade built
  with another Rust version;
- **stable**: removing a backend outside a client's shard does not change the
  shard, and adding one can displace only its lowest-ranked member, so a
  change of `N` moves clients only at the tail of their ranking;
- **exhaustible**: a member that goes down does not pull another backend into
  the shard. Isolation that silently widened under failure would not isolate.

The ranking reads `weight` exactly as `HRW` does, whatever the cluster's policy:
a heavier backend ranks higher for more keys and so appears in more shards. Its
share of shards is not proportional to its weight once `k > 1`, though: the
weight raises its chance of ranking in a client's top `k`, a chance that
saturates as it approaches every shard.

| key | default | description |
|---|---|---|
| `shard_percent` | unset (off) | Share of the primary backends in a shard, `1..=100`: `k = max(2, ceil(shard_percent × N / 100))`, capped at `N`, where `N` counts distinct primary addresses. The floor of 2 keeps a retry possible inside the shard. |
| `shard_min_backends` | `8` | Shard only while the cluster has at least this many primary backends (distinct addresses); below it the cluster selects over all of them, exactly as without sharding. At least 2. |
| `shard_mode` | `"FALLBACK"` | When no backend of a client's shard can take a connection: `"FALLBACK"` selects over the rest of the cluster (backup tier and fail-open included) and counts `backend.shard.spillover`; `"STRICT"` selects nothing — HTTP answers 503, TCP closes the connection — and counts `backend.shard.exhausted`. |

`shard_min_backends` and `shard_mode` are refused without `shard_percent`, and
all three are hot-updatable (`AddCluster`), from the next selection. From the
CLI: `sozu cluster add … --shard-percent 25 [--shard-min-backends 8]
[--shard-strict]`.

```toml
[clusters.tenants]
protocol = "http"
load_balancing = "LEAST_LOADED"   # picks inside the shard
shard_percent = 25                # k = 2 on 8 backends, 3 on 12, 5 on 20
# shard_min_backends = 8
# shard_mode = "STRICT"
# affinity_header = "X-Tenant"    # shard tenants rather than source IPs
```

How it composes with the rest of selection:

- **The cluster's policy picks inside the shard.** Sharding narrows the
  candidates; `load_balancing` then chooses among them as usual —
  `LEAST_LOADED` or `POWER_OF_TWO` balance a client over its shard, `HRW` pins
  it to its shard's top member with the rest of the shard as failover. A
  sharded cluster derives a client key under every policy, not only `HRW` and
  `MAGLEV`.
- **Retries stay in the shard.** A failed connection puts the backend in its
  back-off window, and the next attempt selects again inside the same shard.
  Each request has `max_connection_attempts` connection attempts (5 by
  default, see "Backend connection failover"): with a shard of `k` members
  where `k` is below that budget, a request whose `k` shard members all refuse
  spills over (`FALLBACK`) or is answered 503 (`STRICT`) on attempt `k + 1`;
  with a shard at least as large as the budget, that request exhausts its
  attempts inside the shard and is answered 503, and the next request, finding
  the members in back-off, spills over or is refused at once.
- **A sticky session wins.** On a cluster with `sticky_session`, a cookie
  naming a live backend is honoured even outside the client's shard; a client
  without a usable cookie selects inside its shard.
- **The shard is that of the request**, as the client key it is drawn from: see
  "Client affinity".
- **Backups are outside every shard.** The shard is drawn from the primary
  backends. `FALLBACK` reaches the backup tier only after spilling over.
  `STRICT` never uses a backup, and backups do not take part in its decision:
  when no member of the shard can take a connection, `STRICT` refuses if any
  other **primary** backend could, and otherwise — every primary backend
  failing its health checks, the fail-open regime of the primary tier — fails
  open inside the shard, picking a member that is administratively up and out
  of its back-off window, whether or not a backup is healthy.
- **No key, no shard.** A request with no source address (and no configured
  header or cookie) selects over the whole cluster.
- **Every datapath.** Sharding lives in the cluster's backend list, so a UDP
  cluster that sets it shards its flows by their affinity key too (the source
  IP, or source IP and port per `affinity_key`).

**Before enabling it.** Sharding is off unless `shard_percent` is set, so
upgrading changes nothing by itself. Before setting it:

- **Upgrade the main process and every worker first.** An older worker ignores
  `Cluster` fields 20–22 (`shard_percent`, `shard_min_backends`, `shard_mode`)
  and serves the cluster unsharded, so a partially upgraded fleet shards only
  on its upgraded workers.
- **Retire older `sozu` CLIs.** An older CLI that patches a cluster by reading
  it back and re-sending it — `sozu cluster h2 enable|disable`, a
  `QueryClusterById` → `AddCluster` read-modify-write — does not know the new
  fields, drops them from the `AddCluster` it sends, and so silently turns
  sharding off.
- **Check the client key.** The shard follows it: behind a NAT, or an L4 load
  balancer that does not send the PROXY protocol, every client shares one
  source IP and so one shard — every request of the cluster then lands on `k`
  backends. Enable the PROXY protocol, or key on a header or cookie, before
  sharding such a cluster.

**The "load reads" column is not the per-request cost of the policy.** Every
selection, under every policy, first builds the candidate set: Sōzu walks the
cluster's backend list and records each healthy backend's position in a reused
buffer (`BackendList::next_available_backend_with_key`, `crates/proto/src/backends.rs`)
without allocating, before the policy runs. All six policies are thus `O(n)` per
request, and none of them removes that walk. What `POWER_OF_TWO` removes is
the load reads layered on top of it — two instead of `n`. That saving is
largest with `load_metric = "CONNECTION_TIME"` or `"REQUEST_LATENCY"`, where every
load read computes how far an average has faded; with `CONNECTIONS` or `REQUESTS`
a load read is a field read and the saving is small.

So do not switch a cluster to `POWER_OF_TWO` expecting a latency win from a
shorter scan: there is no shorter scan. Choose between the two load-aware
policies on balance instead. `LEAST_LOADED` gives the best balance a single
worker can compute. `POWER_OF_TWO` gives up a little of it — the
power-of-two-choices result is a maximum load of `O(log log n)` against
`O(log n)` for `RANDOM` — in exchange for never computing a global minimum,
which is what stops several independently seeded workers from all sending
their next request to the same "least loaded" backend.

`LEAST_LOADED` and `POWER_OF_TWO` both read the load through `load_metric`
(see "Load metric" below); the other four ignore it.

#### Load metric

`load_metric` sets what `LEAST_LOADED` and `POWER_OF_TWO` measure as the load
of a backend; `ROUND_ROBIN`, `RANDOM`, `HRW` and `MAGLEV` ignore it. Its values
are written in upper case, like those of `load_balancing`, and it defaults to
`CONNECTIONS`:

```toml
[clusters.MyCluster]
protocol = "http"
load_balancing = "LEAST_LOADED"
load_metric = "REQUESTS"
```

| value | load of a backend | counted on |
|---|---|---|
| `CONNECTIONS` (default) | the connections to it that serve a client | HTTP, HTTPS and TCP clusters |
| `REQUESTS` | the HTTP requests in flight on it, plus its open WebSocket connections | HTTP and HTTPS frontends only |
| `CONNECTION_TIME` | its peak-EWMA connect time, times one more than the connections that serve a client | HTTP, HTTPS and TCP clusters |
| `REQUEST_LATENCY` | the time it should take to answer, compared with the fastest backend, and more when it has more than its share of the requests in flight | HTTP and HTTPS frontends only |

- `CONNECTIONS` counts the connections to the backend that a client uses: a TCP
  session's, an HTTP/1.1 connection from its request to the end of the
  response, and an HTTP/2 connection while it carries a stream, however many it
  carries. One at rest is open and is no load (see "Shared backend
  connections").
- `REQUESTS` counts an HTTP request from the moment the worker puts it on one
  of the backend's connections until its exchange ends there, over HTTP/1.1
  and HTTP/2 alike, and a WebSocket connection for as long as it stays open. It suits an HTTP
  cluster whose backends multiplex HTTP/2 streams, where the connection count
  says little about the work in progress.
- `CONNECTION_TIME` reads the time the backend takes to accept a connection, as
  a peak-weighted moving average that rises at once on a slow connect and
  decays back over time, multiplied by one more than the connections to it that
  serve a client, so a slow or busy backend reads as loaded. HTTP, HTTPS and TCP all record it.
- `REQUEST_LATENCY` reads the time the backend takes to answer a request, and
  gives a larger share of them to the backends that answer fast. See "Request
  latency as the load" below.
- On a UDP cluster the load of a backend is the flows open on it, whatever the
  metric: a UDP flow opens no connection, carries no request Sōzu can count and
  has no connect time. The connections to the backend that serve a client of a
  TCP or HTTP frontend of the same cluster are added to its flows. A flow counts from
  its first datagram until it ends, by the listener's idle timeout or by
  `responses` or `requests` (see "UDP clusters"), so a short timeout makes the
  count follow the clients that are really there. With `requests = 1` a flow ends
  with the datagram that opens it, and no flow is ever open to count:
  `LEAST_LOADED` then gives every datagram to the first healthy backend when the
  weights are equal, and `POWER_OF_TWO` draws at random. Use `ROUND_ROBIN` there. A configuration file
  declares a UDP cluster with `protocol = "tcp"`, so it refuses
  `load_metric = "REQUESTS"` on it as on a TCP cluster: leave the key out.

Each worker counts on its own: a load is what that worker holds to the
backend, never a sum across workers. Under `CONNECTIONS`, `REQUESTS` and
`CONNECTION_TIME` it is divided by the backend's `weight` before it is compared
(see above).

**On a TCP cluster, use `CONNECTIONS` or `CONNECTION_TIME`.** What follows says
`REQUESTS`, and holds for `REQUEST_LATENCY` as well. A TCP session is
one connection and carries no request Sōzu can count, so the request count of
every backend stays at `0`. Read as it is, `REQUESTS` ties every backend:
`LEAST_LOADED` sends every connection to the first healthy backend (the first
of the client's shard when the cluster shards), whatever the weights, and
`POWER_OF_TWO` degrades to a uniform draw that is no longer load-aware
([#1983](https://github.com/sozu-proxy/sozu/issues/1983)). Therefore:

- **The configuration file refuses it.** `load_metric = "REQUESTS"` on a
  `protocol = "tcp"` cluster is refused at load, whatever the policy, as
  `affinity_header` and `affinity_cookie` are, with
  `cluster <id>: a TCP session counts no request: load_metric = "REQUESTS" applies to HTTP clusters only; …`.
  Sōzu does not start with such a file, `sozu reload` rejects it and keeps the
  running configuration, and the `sozu` commands that read the
  file, `sozu config check` and `sozu upgrade` included, report the same error
  until it is fixed.
- **The main process refuses it on the command socket.** A cluster order
  (`AddCluster`) that reads `REQUESTS` for a cluster serving a TCP frontend,
  and a TCP frontend order (`AddTcpFrontend`) for a cluster that reads
  `REQUESTS`, are refused with the same reason, and the state is left as it
  was.
- **A worker that receives it anyway compares connections.** A cluster saved
  with the pair by an earlier release, replayed by `sozu state load` or handed
  over by `sozu upgrade`, keeps serving: for a TCP session the worker reads
  `REQUESTS` as `CONNECTIONS`, one session being one request, and logs once per
  cluster and configuration, at `warn`,
  `cluster reads load_metric = "REQUESTS", which a TCP session never counts: …`.
  The cluster's HTTP and HTTPS frontends, if any, still count requests. Set
  `load_metric = "CONNECTIONS"` on the cluster and send it again, for instance
  with `sozu reload`, to clear the warning.

##### Request latency as the load

With `load_metric = "REQUEST_LATENCY"`, the requests are shared by how long the
backends take to answer. No backend takes them all: each one gets a share, in
proportion to

```
weight / load²        load = expected latency / fastest average × crowding
```

- **Backends that answer as fast share the requests by weight**, at any rate, and
  with one client as with a thousand. Weights `70` and `30` give 70 and 30 of 100
  requests, and a weight of `1` beside `100` gives 1 of 101.
- **A slow backend gets less than its weight gives it.** Of two backends of equal
  weight, the slow one gets, from a client that sends one request after the other:

  | The fast one answers in | the other takes 10 % more | twice as long | three times | ten times |
  |---|---|---|---|---|
  | 10 ms or less | 45 % | 20 % | 10 to 11 % | 1 to 2 % |
  | 100 ms | 46 % | 23 to 24 % | 14 to 16 % | 5 to 6 % |
  | 1 second | 47 % | 33 to 34 % | 28 to 29 % | 20 to 21 % |
  | 5 seconds | 48 % | 38 % | 36 % | 33 % |

  The first line is the rule. With slower answers, what is known of the slow backend
  fades before the next request comes, since an average fades within seconds (see
  below). So the metric tells less apart when every answer takes a second or more.
  Many requests in flight make up for it: with a hundred clients, the first line
  holds up to 500 ms, give or take two points.

`LEAST_LOADED` gives these shares out with the smooth weighted round robin of
`ROUND_ROBIN`, so each backend gets its exact share. `POWER_OF_TWO` draws two
backends, then one of the two with a coin that falls in proportion to their shares.
Over more than two backends the two that it draws do not depend on the weights, as
said above: use `LEAST_LOADED` where the exact share of a light backend matters.

**The latency of one request** is the time from the moment the worker gives it to a
connection to the backend that is open, to the moment it has read the head of
the final response. The time to connect is not in it, nor is the body of the
response. It is the time that the metric `backend_header_time` reports, except for
a request with a body: that one is timed from when the last of it was written to the
backend, because the time before that may be the client's. An upload that lasts for
a minute says nothing of the backend meanwhile. An answer that comes before the whole
request went is timed from the start. Each stream of an HTTP/2 connection is timed on
its own. An answer that comes in less than one millisecond counts for one: the worker
times it in turns of its event loop, and the difference between two that are faster
than that is mostly chance.

**The expected latency** of a backend is the largest of these:

- the average of its answers, where one counts for 63 % less after each second;
- what its failures make of it (see below);
- how long it has been silent: the time since it was first asked for a connection or an
  answer, when it gave no sign of any kind since. So a backend that hangs reads as slower
  every second, before any timeout. One request that waits alone is no silence, since it
  can be a long poll: it takes a second one. From then on one more goes there, as to any
  other backend, each time the silence is four times as long as when the last one went. As
  soon as the backend answers one of them, all that it had before prove nothing any more,
  however long they wait.

What is known of a backend fades at that same pace toward the **fastest average**,
which is the lowest one of the backends that are compared: all those that can take
the request under `LEAST_LOADED`, the two that are drawn under `POWER_OF_TWO`. A
backend that is failing does not count for it. While no backend has answered, it is
50 ms.

**The crowding** is how many times more requests the backend was given than its
weight gives it of all those that were given to them, and one more. It is 1 when it
has fewer. The requests given to a backend are those in flight, and those that wait
for a connection to it to open, each request for itself when several wait for one
HTTP/2 connection. So a backend whose requests pile up gets fewer of the next ones
before its average says so.

What follows from it:

- **A new backend**, or one that was idle for long, is supposed to be as fast as
  the fastest one. It gets its share at once, and no burst that would bring it
  level with the others.
- **A slow backend is tried again**, more and more often while what is known of it
  fades.
- **A failure never makes a backend look fast.** These count as failures: a
  response with a status of `500` or more, a connection that closes or a stream
  that is reset before the head of the response, a response that does not
  parse, and a request that times out once the client has sent all of it. A failure lowers no average, a time-out
  raises it toward the time that was waited, and each failure in a row doubles the
  expected latency, up to one minute.
- **A backend that only fails is tried less and less often**, also when requests
  are rare. What its failures add does not fade for as long as it had been failing
  when it failed last: one second at least, five minutes at most. One good answer
  brings it back, and so does a `health_check` that finds it up after it was down.
  This is not a failure detection, and takes no backend out: see `error_limit` and
  `health_check`.
- **A backend that fails some of its requests gets fewer of them.** A good answer
  takes one failure off the count, and the next failure counts on from there. They
  are forgotten when as many good answers came, or when as long went by since the
  last one as the backend had been failing.
- **A kept connection that the backend closes is no failure.** A backend may close
  an HTTP/1.1 connection that was idle just as a request leaves on it, and Sōzu
  sends the request again when it may. So a close without an answer is a failure
  on a new connection only. Nor is a `GOAWAY` without an error one.
- **A refused connection says nothing here.** The back-off of the backend takes
  it out, as under any metric. A connection that does not open at all counts for
  the time that was waited for it.
- **A client that leaves**, before the response, can only raise the average: the
  answer takes at least the time that it waited.
- **An interim response** (`1xx`) is not the answer. For a WebSocket, the `101`
  is, and the open WebSocket counts as one request in flight.

Of two backends of equal weight, one of which answers in 10 ms, the other one gets:

| The other backend | of 600 requests, one per second | of 30,000, a thousand per second |
|---|---|---|
| refuses each connection | 22 | 7 |
| lets each connection time out, after 3 seconds | 36 | 41 |
| lets each request time out, after 30 seconds | 13 | 17 |
| answers `500` in 1 ms | 8 | 8 |
| answers `503` to half of them, by chance | 105 | 322 |

When it fits, and when it does not:

- The requests of the cluster should be alike. A slow one, such as a report or a long
  poll, takes nothing from its backend while it waits. But its answer counts in the
  average when it comes, and the backend then looks slow to all the others, though it
  is not: after a poll of 30 seconds beside answers of 5 ms, for up to eight seconds or
  so. With one such poll in a hundred requests, at a thousand requests per second, one
  of three equal backends can get three quarters of its share, and nine tenths of it
  under `REQUESTS`. Use `REQUESTS` there.
- A backend that stops reading the body of a request, or that never sends the
  `100 Continue` that the client waits for, looks like a client that is slow to send,
  and is not silent for this metric. When that request times out, it is a failure only
  if the client had sent all of it.
- `LEAST_LOADED` reads the average of every backend at each request. With 1,000
  backends, the choice takes the worker about 41 µs, and 13 µs under `CONNECTIONS`. A
  small request over HTTP/1.1 takes 54 µs beside that, so 95 µs in all and not 67.
  `POWER_OF_TWO` reads two averages, whatever the number of backends, and costs about
  the same under each metric.
- A latency is that of one worker's requests. With few of them per second and
  per worker, the average is often that of one request, and when the times vary the
  shares wander with it. Of two backends whose times are spread as widely as their
  mean, weights `70` and `30` give the second one 27 to 35 % of the requests, and
  `100` and `1` give it 0.5 to 2 %.
- The averages fade within seconds, whatever the traffic. So the metric tells
  backends apart when each worker has several requests per second. With less, the
  slow ones are tried often. From one request every ten seconds or so, the
  requests are shared by weight alone, as if all the backends were as fast. Of two
  backends of equal weight, one that answers in 1 ms, and another one:

  | One request, per worker, every | the other takes 100 ms | the other fails each time |
  |---|---|---|
  | 100 ms | 2.5 % go to it | 1.5 % |
  | second | 15 % | 2.5 % |
  | 3 seconds | 31 % | 3 % |
  | 10 seconds | 50 % | 5 % |
  | minute | 50 % | 15 % |

  These are the shares of the first 200 requests. Below one request in five
  minutes or so, a backend that fails gets the share of its weight too.

**On a cluster with a TCP frontend**, `REQUEST_LATENCY` is refused as `REQUESTS`
is, for the same reason (see above). On a UDP cluster leave `load_metric` out.

**During an upgrade.** A worker that predates this value would read it as
`CONNECTIONS`, and say nothing. So such a cluster travels on a request of its own,
`AddClusterWithRequestLatency` (`Request` field 89), which an older process cannot
decode. `RequestType::add_cluster` picks it, and the main process rewrites every
request that it sends to the workers to it. An older worker sends no response to it,
so the order fails on that worker once `worker_timeout` is over, and the client is
told. What that worker does with the cluster until it is replaced:

- **A cluster that it has** stays as it was, with the metric that it had.
- **A new cluster**, on a worker of version 2.3.2 or later, has its frontends and not
  its backends, because such a worker refuses a backend whose cluster it does not
  have. It answers `503` to the requests of this cluster.
- **A new cluster**, on a worker of version 2.3.1 or before, has its frontends and its
  backends, and none of its settings. The worker serves it: it draws a backend by
  weight, as `RANDOM` does, over HTTP/1.1, without `https_redirect`, without
  `sticky_session` and without the limits of the cluster.

So set this metric, and above all add a cluster that has it, **once `sozu upgrade`
has replaced every worker**. **Rolling back** to a version that
predates it: set another metric and save the state first, because such a version
stops reading a saved state file at the first `AddClusterWithRequestLatency`
record. Read-modify-write commands of an older `sozu` command line, such as
`sozu cluster h2 enable`, send the cluster on the historical request: the main
process moves it to the new one.

#### Shared backend connections

Once a backend has answered, its connection stays open, **at rest**, and the
next request to that backend takes it, whichever client sends this request
([#124](https://github.com/sozu-proxy/sozu/issues/124)). It saves a TCP
handshake with the backend, for the clients that connect for one request
above all. Each worker shares the connections of its own clients, for HTTP and
HTTPS frontends, with backends in HTTP/1.1 and in HTTP/2. A TCP session still has
a connection for itself. There is no key to turn this on or off.

**The cluster chooses a backend for each request**: the sticky cookie first, then
the `load_balancing` policy. The request then takes a connection to that
backend, and the worker opens one when none is at rest. Two requests of a client
that keeps its connection can therefore reach two backends. On a frontend that
[several clusters share](#sharing-the-requests-of-a-frontend-between-clusters), the
cluster is drawn first, and the connection is one to a backend of this cluster. An application that
needs one backend per client needs `sticky_session`, `HRW` or `MAGLEV`.

**A connection serves one client at a time**, over HTTP/2 too: the streams of two
clients never share a connection at the same moment.

**Some connections serve one client only**, and close with it:

- One that authenticates its client, as NTLM and Negotiate do (Kerberos, SPNEGO,
  Nego2): the backend then takes all that comes on the connection for this
  client. Sōzu sees it in the `Authorization` or `Proxy-Authorization` of a
  request and in the `WWW-Authenticate` or `Proxy-Authenticate` of a response, and
  counts as such a field that it cannot read. The next requests of this client to
  this cluster go on this connection, whatever the policy or the cookie says.
- One that carried a `GET`, a `HEAD` or a `DELETE` with a body, which many servers
  do not read.

An HTTP/2 connection on which a request ended without any answer, such as one
that got a `504` or that its client cancelled, serves no other client until the
backend says something on it: this backend may be gone without a word. The next
requests of the same client still choose their backend as any other request, and
take this connection when they choose this one.

**Others close instead of coming to rest**, as they always did: a WebSocket
connection, an HTTP/1.1 connection on which either side said `Connection: close`,
one that answered before it had the whole request, and one that sent bytes that
nobody asked for. Sōzu forwards the `Connection: close` of a client to an
HTTP/1.1 backend, so a client that sends it, as load generators without
keep-alive do, leaves no connection to the next one.

**What bounds them:**

| bound | effect |
|---|---|
| `back_timeout` of the listener | A connection closes when no request came for it during this time, up to two seconds late: the worker looks for such connections once a second. |
| `max_connections` of the backend, `max_connections_per_backend` | Connections at rest count. The one that has been at rest for longest closes first. See "Per-backend connection caps". |
| `max_connections` of the worker | Everything the worker holds open, clients, listeners, UDP flows and backend connections, may be twice this value. Above that, connections at rest close, the oldest first. They never keep a client out, and a worker with a very small `max_connections` keeps none. |
| file descriptors | When the process has none left (`EMFILE`, `ENFILE`), the oldest one at rest closes, and the worker tries once more. |

Without a cap, a worker keeps as many connections to a backend as it had requests
there at the same moment in the last `back_timeout`. They hold no buffer.

Removing a backend or its cluster, changing its `unix_path`, and a `CloseSessions`
order close its connections at rest at once. After a change of `http2`, the next
request to the backend closes those of the other version. During a soft stop they
still serve the clients that are left, those that are idle and send their next request
in time included, and the last of them close with the last client: they never make a
stop longer. As every request of a stop, such a last one says `Connection: close` to an
HTTP/1.1 backend, so the connection that it takes serves no other one behind it.

**What to check on the backends:**

- **Their keep-alive timeout is longer than `back_timeout`.** A backend that
  closes first may do so as a request leaves. Over HTTP/1.1 Sōzu sends a
  request again when its method is idempotent (see "Stale-upstream retry"), and
  answers `502` to a `POST`. Over HTTP/2 it answers `502`, unless the backend said
  that it did not process the request. Apache httpd closes after 5 seconds by
  default, when `back_timeout` is 30.
- **They read the whole body of a `POST`, or close the connection.** What a
  backend leaves unread is in front of the next request, which it then
  misreads. That request could only be one of the same client. It can now be
  one of another client, so a backend that gets this wrong lets a client tamper
  with the requests of others (request smuggling, "CL.0"). Sōzu cannot tell which
  `POST` was read.
- **They tie nothing to a connection**, other than through the schemes above. A
  backend that recognises a client by its connection has to answer
  `Connection: close`.
- **They send nothing out of turn.** HTTP/1.1 tells responses apart by their order
  alone. Sōzu closes a connection where bytes come while it is at rest, and counts
  them in `backend.unsolicited_data`. Bytes that come as the next request leaves, or
  after it, look like its response, and this request may be that of another client.

`backend.pool.hit` and `backend.pool.miss` tell how many requests found a
connection, and `backend.pool.idle` how many are at rest: see "Backend pool".

#### Per-backend connection caps

A backend can be given the most connections each worker keeps open to it at
once, the `maxconn` of other proxies
([#1984](https://github.com/sozu-proxy/sozu/issues/1984)). A backend at its cap
takes no new connection until one of its connections closes. It still takes the
requests that need none: those that find one of its connections at rest, or an
HTTP/2 one of their own client with room for a stream. Anything else
goes to the cluster's other backends, and when every backend that could take it
is at its cap the worker refuses, as it refuses when no backend can be
selected at all — HTTP answers `503`, TCP closes the client connection — without
dialing any backend. Sōzu has no queue: a refused request is not held until a
slot frees.

| key | where | default | description |
|---|---|---|---|
| `max_connections_per_backend` | cluster | unset (unlimited) | Cap of every backend of the cluster that sets no `max_connections` of its own. `0` is unlimited too. |
| `max_connections` | backend entry | unset (inherit) | This backend's own cap. Unset inherits `max_connections_per_backend`; `0` makes this backend unlimited whatever the cluster default; any other value caps it. |

```toml
[clusters.api]
protocol = "http"
max_connections_per_backend = 64     # every backend below, unless it says otherwise
backends = [
  { address = "10.0.0.1:8080" },                         # 64
  { address = "10.0.0.2:8080", max_connections = 16 },   # a smaller server: 16
  { address = "10.0.0.3:8080", max_connections = 0 },    # unlimited
]
```

From the CLI: `sozu cluster add … --max-connections-per-backend 64` and
`sozu backend add … --max-connections 16`. Both are hot-updatable: an
`AddCluster` or `AddBackend` upsert changes the cap from the next selection.
Every `AddCluster` sets the cluster default, so an upsert without it puts the
cluster's backends back to unlimited, as it resets the load-balancing policy and
the sharding. Lowering a cap below a backend's open connections closes those at
rest, as many as it takes, and none that serves: each of these closes when it
has served, as long as the backend is over its cap. A `host:port`
backend entry caps each address it resolves to on its own.

**The cap is per worker.** Each worker keeps its own count of the connections
it holds to a backend, so the bound the backend sees across the proxy is
`worker_count × max_connections`. With `worker_count = 4` and
`max_connections = 16`, a backend can receive up to 64 connections. Divide the
backend's real capacity by `worker_count` to set the value, and recompute it
when `worker_count` changes. Within one worker the cap is exact: selection
reserves the connection on the backend it chooses before anything else runs,
so the cap is never exceeded.

**It caps connections, not requests.** What counts is every connection the
worker holds open to the backend: a TCP session's; an HTTP connection from the
moment it is dialed, while it serves and while it is at rest; an HTTP/2 backend
connection once, however many streams it carries. Connections at rest keep no
request out: a request takes one of them, and when it needs a new connection
all the same, the one that has been at rest for longest closes to make room. A
TCP session always opens its own connection, so on a cluster that also serves
HTTP it is refused while connections at rest fill the cap. Connections are
counted when they are reserved and released when they close, so a closed
connection frees its slot for the next selection.

**It is not a health event.** A backend at its cap is busy, not down: it stays
available, its retry policy is untouched, no `backend.down` is counted and no
`NoAvailableBackends` event is sent, even when every backend of the cluster is
full. In particular, a full cluster never enters the **fail-open** regime: that
regime (routing to backends failing their health checks when none passes) is
decided by health alone, and sending the overflow of busy backends to the ones
health checks took out would be the opposite of what both features are for.
Inside the fail-open regime, backends at their cap are skipped too.

How it composes with the rest of selection:

- **Every policy.** The cap narrows the candidates before the policy picks, so
  `ROUND_ROBIN`, `RANDOM`, `LEAST_LOADED` and `POWER_OF_TWO` choose among the
  backends with room. `HRW` gives a full backend's client to the next backend
  in its ranking and `MAGLEV` to the next entry of its lookup table, exactly as
  when the backend is down; every client whose backend has room stays where it
  was, and returns to its backend once a slot frees.
- **Backups take the overflow.** When every primary backend that can take a
  connection is at its cap, selection moves to the backup tier, as it does when
  they are down. Cap the backups too if they must not take that load.
- **Sticky sessions.** A cookie naming a backend at its cap is not followed: the
  request is selected as if it had no cookie, and the answer carries the cookie
  of the backend it reached.
- **Shuffle sharding.** A shard member at its cap cannot take a connection:
  `FALLBACK` spills over to the rest of the cluster when every member is full,
  and `STRICT` refuses (counting both `backend.shard.exhausted` and
  `backend.max_connections.exhausted`), never failing open inside the shard.
- **Retries.** A request retrying after a failed connection skips the backends
  it already tried and those at their cap; when only a tried backend has room,
  it retries that one.
- **UDP.** The cap does not apply to UDP clusters: a UDP flow opens no backend
  connection and is not counted against it. Use `max_connections_per_ip` and the
  listener's `max_flows` to bound UDP load.

Two counters, labelled with the cluster, report the cap at work:
`backend.max_connections.skipped` counts the selections that left out at least
one full backend and selected another, and `backend.max_connections.exhausted`
counts the refusals because every usable backend was full. The first refusal of
an episode logs one `warn!`, and the first selection that finds a backend again
logs one `info!`; refusals in between are counted, not logged, by the cap
itself. A backend's `connections_per_backend` gauge, which each
worker reports for itself, counts the connections at rest: it can stay at the
cap while the backend has nothing to do. The two counters say whether the cap is
too low.

**Before enabling it.** The fields are new in `AddBackend` (8) and `Cluster`
(25). An older worker ignores them and does not cap, so upgrade the main
process and every worker first; and retire older `sozu` CLIs, which drop the
fields from a cluster or backend they read back and re-send.

#### HTTP/2 backend connections (h2c)

By default, Sōzu speaks HTTP/1.1 to backend servers. You can enable cleartext
HTTP/2 (h2c) for backend connections on a per-cluster basis using the `http2`
option:

```toml
[clusters.MyH2Cluster]
protocol = "http"
http2 = true

frontends = [
  { address = "0.0.0.0:8443", hostname = "app.example.com", certificate = "cert.pem", key = "key.pem", certificate_chain = "chain.pem" }
]
backends = [
  { address = "127.0.0.1:8080" }
]
```

When `http2 = true`, Sōzu opens cleartext HTTP/2 connections to the backend
servers. This is useful when your backends natively support HTTP/2 (e.g., gRPC
servers).

> **Important:** `http2` is a **backend-capability hint** — it tells Sōzu
> whether the backend speaks H2, nothing more. It does **not** gate H2
> acceptance at the frontend. Frontend H2 is negotiated via TLS ALPN (the
> `alpn_protocols` listener option) on HTTPS listeners, and by prior knowledge
> on an HTTP listener with `h2c_prior_knowledge = true` (see "HTTP/2 over
> cleartext (h2c) by prior knowledge"); either way it is independent of
> per-cluster configuration. A cluster with `http2 = false` (or omitted) can still receive
> H2 requests from clients; Sōzu will translate them to H1 before forwarding to
> the backend. See `FileClusterConfig::http2` (`crates/command/src/config.rs`) for
> the field definition.

You can also toggle HTTP/2 at runtime on an existing cluster via the CLI:

```bash
sozu cluster h2 enable --id MyH2Cluster
sozu cluster h2 disable --id MyH2Cluster
```

The frontend and backend protocols are independent. All four combinations work:

| Client → Sōzu | Sōzu → Backend | Configuration                                  |
| ------------- | -------------- | ---------------------------------------------- |
| HTTP/1.1      | HTTP/1.1       | Default (no `http2` flag)                      |
| HTTP/2        | HTTP/1.1       | Client negotiates H2 via ALPN, default backend |
| HTTP/1.1      | HTTP/2         | `http2 = true` on cluster                      |
| HTTP/2        | HTTP/2         | Client negotiates H2 via ALPN + `http2 = true` |

> **Note:** The `http2` option controls the backend protocol only. The frontend
> protocol is determined by TLS ALPN negotiation between the client and Sōzu.

#### UDP clusters

A cluster fronting a UDP listener selects its load-balancing algorithm with the
shared cluster-level `load_balancing` key, and carries its datagram-specific
knobs (flow affinity, teardown counters, PROXY-protocol, health checks) under an
optional `[clusters.<id>.udp]` block.

Two source-hash algorithms are added for flow-affine UDP selection (both are
also valid for HTTP, HTTPS and TCP clusters, see "Client affinity"):

| `load_balancing` | Affinity | Notes                                                                                                                                  |
| ---------------- | -------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| `ROUND_ROBIN`    | none     | Rotate through backends, each in proportion to `weight`. The default; no source affinity.                                     |
| `HRW`            | yes      | Highest-Random-Weight / rendezvous hashing. Recommended for UDP, but not the default: set it explicitly. `O(N)` per selection, no precomputed table, so no rebuild stall on hot-reconfig and provably-minimal flow remapping when backends change. |
| `MAGLEV`         | yes      | Maglev consistent hashing — `O(1)` per-packet table lookup, near-perfect balance, for large backend sets / high pps. The lookup table is rebuilt in the control-plane reconcile step on a backend-set change (not per-packet) and remaps ~2× more keys than HRW on churn. |
| `LEAST_LOADED`, `POWER_OF_TWO` | none | Give each new flow to the backend with the fewest open flows per unit of `weight`: of the whole set, or of two backends drawn at random. See "Load metric". |

> **Note:** the `load_balancing` enum is parsed in `SCREAMING_SNAKE_CASE`
> (`"ROUND_ROBIN"`, `"HRW"`, `"MAGLEV"`, …) — the same casing as every other
> proto-backed enum in this file (e.g. `tls_versions`).

The `[clusters.<id>.udp]` block:

| Key                             | Default      | Description                                                                                                                                   |
| ------------------------------- | ------------ | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `affinity_key`                  | `SOURCE_IP`  | Backend affinity key for hash LBs. `SOURCE_IP` pins every port from one client to one backend; `SOURCE_IP_PORT` keys on the full source 2-tuple. It only selects the backend: a flow is always one client source IP and port, with its own upstream socket, and replies return to that source. |
| `responses`                     | `0`          | Expected replies per flow. A DNS flow sets `responses = 1` so the flow closes immediately after its single reply; `0` = unlimited (syslog-style fire-and-forget). |
| `requests`                      | `0`          | Maximum client datagrams per flow before teardown. `0` = unlimited.                                                                           |
| `send_proxy_protocol`           | `false`      | Prepend a PROXY protocol **v2** header to the backend, carrying the real client `SocketAddr` as source and the listener address the client contacted as destination: the listener's `public_address` when it is set, otherwise the address it is bound to (on `0.0.0.0` or `::`, that wildcard address with the listener port: the datagram's real destination IP is not read). A `public_address` of the other IP family than the client is not announced, because one header cannot carry both families. By default it is sent on the **first** datagram of the flow only. Backend PPv2-over-UDP parse support is not guaranteed by the spec — verify per backend. |
| `proxy_protocol_every_datagram` | `false`      | When `true`, prepend the PPv2 header to **every** datagram instead of the first only. Useful when a flow may be re-created after idle eviction and the backend needs the client context on each datagram. |

Per-source flow limits (opt-in): each client source IP and port is its own
flow, with its own upstream socket and `max_flows` slot. A cluster's own
`max_connections_per_ip` and `max_connections_per_subnet` (with the global
`subnet_ipv4_prefix` / `subnet_ipv6_prefix`) cap the concurrent flows one
source address, or one source subnet, holds on the cluster. The global
`max_connections_per_ip` / `max_connections_per_subnet` defaults do **not**
apply to UDP: a cluster without its own value has no per-source limit. A datagram that would open a flow over either limit is dropped
(`udp.flows.shed`, `udp.flows.shed.source_limit`); datagrams of existing
flows are not affected, and a closed flow frees its slot. The source is the
datagram's source address. The counters are kept per UDP listener and per
worker (see [UDP limitations](#udp-limitations)), and are separate from the
TCP/HTTP connection counters.

```toml
[clusters.dns]
max_connections_per_ip = 64       # concurrent flows per source address
```

For a UDP service with a companion HTTP health endpoint, configure
`[clusters.<id>.health_check]` with `mode = "HTTP"`. Sōzu sends a GET (a HEAD
with `method = "HEAD"`) over TCP to each backend IP. Set `port` if the
companion endpoint uses a different port number from the UDP service. Omit
`[clusters.<id>.udp.health]` or set its `mode` to `"HEALTH_OFF"` so that the
HTTP probe alone determines backend health. Both probers write to the same health state when enabled together.

```toml
[clusters.dns.health_check]
mode = "HTTP"
uri = "/livez"
port = 8080
healthy_threshold = 2
unhealthy_threshold = 3
```

The HTTP status controls eligibility for new flows. Once a backend reaches the
failure threshold, new flows skip it until it reaches the recovery threshold.
Existing flows keep their selected backend until the flow ends, including across
changes to the HTTP probe configuration. If all backends in the cluster are
marked unhealthy, selection for new flows fails open, unless the cluster sets
`fail_open = false`: new flows are then not admitted (see "Fail-open and
fail-closed" under "Backend health checks"). See
[Health Checks](./health_checks.md) for probe options and thresholds.

The `[clusters.<id>.udp.health]` sub-block configures active backend health
checks, bound to the endpoint:

| Key                      | Default     | Description                                                                                                               |
| ------------------------ | ----------- | ------------------------------------------------------------------------------------------------------------------------ |
| `mode`                   | by payload  | `HEALTH_OFF` disables health checking; `TCP_PROBE` opens a non-blocking TCP connection to a companion port (the industry-standard liveness hint — a hint, not proof of UDP reachability); `UDP_PROBE` sends `udp_probe_payload` to the data port and expects any reply. A cycle sends one probe or the other, never both. Unset, it is `UDP_PROBE` when `udp_probe_payload` is set, and `TCP_PROBE` otherwise. |
| `tcp_port`               | data port   | Port of the `TCP_PROBE`, `1` to `65535`. Unset = the backend's data port.                                                 |
| `rise`                   | `2`         | Consecutive successes before a backend is marked up (hysteresis), at least `1`.                                           |
| `fall`                   | `3`         | Consecutive failures before a backend is marked down (hysteresis), at least `1`. A flapping probe never re-hashes live flows; flows on a now-unhealthy backend stay pinned via the flow table until idle-timeout. |
| `fail_open`              | `true`      | Kept for compatibility; prefer the cluster-level `fail_open` key, which wins when both are set. Read only while the cluster key is unset: `true` keeps routing new flows over the `Normal` backends when **all** backends read unhealthy (fail-open), `false` admits no new flow and counts `backends.fail_closed`. Earlier releases parsed this key and ignored it, always failing open. |
| `udp_probe_payload`      | —           | Literal payload sent for a `UDP_PROBE` (e.g. a DNS query). Unset, a `UDP_PROBE` has nothing to send and opens a TCP connection, as `TCP_PROBE` does. A `TCP_PROBE` does not send it. |
| `probe_interval_seconds` | `5`         | Delay between probes, in seconds, at least `1`.                                                                           |
| `probe_timeout_seconds`  | `2`         | Per-probe response timeout, in seconds, at least `1`.                                                                     |

Sōzu looks for a reply once more before it fails a probe that is out of time, so one
that came while the worker itself was held up counts.

A backend marked up or down is an event, `HEALTH_CHECK_HEALTHY` or
`HEALTH_CHECK_UNHEALTHY`, as for the other health checks: see
[Events](./health_checks.md#events).

A value out of these bounds does not keep the configuration from loading. A
`tcp_port` that is no port is ignored, and the other keys take a `0` for a `1`.
When the cluster is added, each worker logs a warning about `tcp_port` and the two
delays.

Each probe result applies to the backend it was launched for, identified by
its backend id and address, never to another backend at the same address. A
probe still in flight when its backend is removed is discarded on completion,
even if a backend with the same id and address was added in the meantime: the
re-added backend starts with a fresh health state.

Adding a cluster that already exists, as a configuration reload that changes it
does, keeps an enabled `udp.health` prober running and preserves backend health.
A backend it marked down stays down until `rise` successful probes mark it up
when it is the only active prober. When a configuration reload leaves neither
`health_check` nor an enabled `udp.health` block, backend health resets.

A complete DNS cluster, with HRW affinity, single-reply flows, PROXY v2 to the
backend, and a TCP-probe health check:

```toml
[[listeners]]
protocol = "udp"
address  = "0.0.0.0:53"

[clusters.dns]
protocol       = "tcp"            # cluster transport family; UDP knobs live under [clusters.dns.udp]
load_balancing = "HRW"            # ROUND_ROBIN | HRW (source-hash, recommended for UDP) | MAGLEV
fail_open      = true             # all-unhealthy ⇒ LB over the full configured set; false drops new flows
frontends = [
  { address = "0.0.0.0:53" }
]
backends = [
  { address = "10.0.0.10:53" },
  { address = "10.0.0.11:53" }
]

[clusters.dns.udp]
affinity_key        = "SOURCE_IP" # SOURCE_IP | SOURCE_IP_PORT
responses           = 1           # DNS = one reply per query; closes the flow when reached
requests            = 0           # 0 = unlimited client datagrams per flow
send_proxy_protocol = true        # PROXY v2 to the backend, first datagram only

[clusters.dns.udp.health]
mode      = "TCP_PROBE"           # HEALTH_OFF | TCP_PROBE | UDP_PROBE
tcp_port  = 53                    # companion probe port; default = the data port
rise      = 2
fall      = 3
```

#### Buffer size for HTTP/2

HTTP/2 uses a default maximum frame size of 16384 bytes (16 KiB) per RFC 9113
§6.5.2. Sōzu needs at least 9 additional bytes for the frame header (§4.1). Set
`buffer_size` in the global section to at least **16393**:

```toml
buffer_size = 16393
```

This is also the default — no action is needed unless an operator explicitly
lowers `buffer_size`. **As of
[PR #1209](https://github.com/sozu-proxy/sozu/pull/1209) Sōzu rejects start-up
if `buffer_size < 16393` and any HTTPS listener advertises `h2` in its ALPN
list**, or any HTTP listener sets `h2c_prior_knowledge = true` (#1911), with a
`BufferSizeTooSmallForH2` error pointing at the conflicting listeners. Like the
ALPN list, a `listener update` that turns `h2c_prior_knowledge` on at runtime
is not checked against `buffer_size`. The previous behaviour (silently accept the typo, then deadlock H2
mux on full-size frames) is gone.

A larger buffer lets larger request and response heads in. Over HTTP/2, Sōzu
still writes at most 64 KiB of encoded header fields for a message, the ones it
adds included, whatever `h2_max_header_list_size` says. Beyond that, a request
is answered 502 and a response is ended with `RST_STREAM(INTERNAL_ERROR)`; both
count in `h2.headers.rejected.budget_overrun`.

To run with a smaller buffer, remove `h2` from the listeners' `alpn_protocols`:

```toml
[[listeners]]
address = "0.0.0.0:443"
protocol = "https"
alpn_protocols = ["http/1.1"]   # h2 removed; buffer_size < 16393 is now valid
```

#### H2 flood detection thresholds

Sozu includes built-in flood detection for HTTP/2 connections. When a client
sends an excessive number of certain frame types within a rolling window, Sozu
terminates the connection with a `GOAWAY(ENHANCE_YOUR_CALM)` frame. This
protects against several known HTTP/2 denial-of-service vectors.

Seven thresholds are configurable per-listener: the six per-window counters
below, half-decayed once per `FLOOD_WINDOW_DURATION` (1 second), plus
`h2_max_continuation_frames`, which counts per header block and is reset when
the block completes. When omitted, compile-time defaults are used (see also
[RST_STREAM lifetime caps](#h2-rst_stream-lifetime-caps) for connection-lifetime
counters).

Every one of them must be `>= 1`. A `0` does not disable the check — flood
detection compares `count > threshold`, so it makes the first event that
counter sees a violation, and the connection is torn down with
`GOAWAY(ENHANCE_YOUR_CALM)` as soon as one client sends the frame that counter
counts. (`h2_max_header_list_size` and `h2_max_header_fields`, in the
[listener field table](#http-and-https-listeners), are worse still: they are
also the HPACK decode budget, so `0` refuses *every* request with
`ENHANCE_YOUR_CALM` — per stream for a header block that fits one HEADERS
frame, and as a connection `GOAWAY` for one that spans CONTINUATION frames.)

A `0` is refused when the configuration is loaded, refused by the command line on a
listener update, and refused on a raw `AddHttpListener` / `AddHttpsListener`
sent straight to the command socket, so the value is never silently rewritten.
Replaying a state file saved before those checks existed is the one exception:
the listener is kept and its threshold clamped to the floor, because dropping
it would unbind it and take its frontends offline. `sozu` logs that at `warn!`
with the key to fix, and counts `config.load_h2_knob_clamped`. A replayed
`h2_stream_read_grace_seconds` above its maximum is lowered to it in the same way.

The seven thresholds:

| Parameter                                 | Default | Protects against                                                                                                                                                                                                                             | CVE            |
| ----------------------------------------- | ------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------- |
| `h2_max_rst_stream_per_window`            | 2000    | RST_STREAM storm: client resets streams in a tight loop. A browser tab closing cancels up to `h2_max_concurrent_streams` streams at once; the Rapid Reset signature itself (resets before the response) is capped by `h2_max_rst_stream_abusive_lifetime` | CVE-2023-44487 |
| `h2_max_ping_per_window`                  | 2000    | Ping flood: client sends PING frames faster than the server can respond                                                                                                                                                                      | CVE-2019-9512  |
| `h2_max_settings_per_window`              | 1000    | Settings flood: client sends SETTINGS frames requiring ACKs, exhausting server resources                                                                                                                                                     | CVE-2019-9515  |
| `h2_max_empty_data_per_window`            | 2000    | Empty DATA flood: client sends zero-length DATA frames to consume processing time                                                                                                                                                            | CVE-2019-9518  |
| `h2_max_window_update_stream0_per_window` | 2000    | Connection-level (stream 0) WINDOW_UPDATE flood: client sends a torrent of non-zero stream-0 WINDOW_UPDATE frames to burn server CPU parsing each one (zero-increment frames short-circuit into `GOAWAY(PROTOCOL_ERROR)` per RFC 9113 §6.9). Only **unsolicited** updates count: each DATA frame Sōzu sends entitles the peer to two stream-0 WINDOW_UPDATEs that are not counted, so a client returning credit as it downloads — one update per DATA frame, per half window, … — never reaches it. |                |
| `h2_max_continuation_frames`              | 20      | CONTINUATION flood: client sends many small CONTINUATION frames to exhaust header memory                                                                                                                                                     | CVE-2024-27316 |
| `h2_max_glitch_count`                     | 2000    | Cumulative protocol violations: minor protocol errors (see [below](#tuning-h2_max_glitch_count-in-production)) before disconnection                                                                                                          |                |

_Configuration example:_

```toml
[[listeners]]
address = "0.0.0.0:443"
protocol = "https"

# H2 flood detection thresholds (optional, defaults shown)
h2_max_rst_stream_per_window = 2000   # RST_STREAM storm (CVE-2023-44487)
h2_max_ping_per_window = 2000         # Ping flood (CVE-2019-9512)
h2_max_settings_per_window = 1000     # Settings flood (CVE-2019-9515)
h2_max_empty_data_per_window = 2000   # Empty DATA flood (CVE-2019-9518)
h2_max_window_update_stream0_per_window = 2000  # Unsolicited connection-level WINDOW_UPDATE flood (stream 0)
h2_max_continuation_frames = 20       # CONTINUATION flood (CVE-2024-27316) — a memory bound
h2_max_glitch_count = 2000            # Cumulative protocol violations
```

The rate defaults are deliberately generous: they stop floods, which run at
thousands of frames per second, without tripping on ordinary browsers,
large downloads or a Sōzu in front of another Sōzu. `h2_max_continuation_frames`,
`h2_max_header_list_size`, `h2_max_header_fields` and `h2_max_header_table_size`
bound memory rather than a rate, and keep their tighter defaults.

> **Note:** When any threshold is exceeded, the connection is terminated with a
> `GOAWAY` frame using the `ENHANCE_YOUR_CALM` error code (HTTP/2 error code
> 0xb). The event is logged at `warn` level with the specific flood type that
> triggered disconnection.

##### Tuning `h2_max_glitch_count` in production

`h2_max_glitch_count` is a catch-all counter for _low-severity_ protocol drift
that no other flood counter covers. It is incremented on stream-close races
(`RST_STREAM` / `WINDOW_UPDATE` / `DATA` on a closed stream, one per frame —
a cancelled upload with a full 64 KiB stream window in flight is about four of them),
`WINDOW_UPDATE` with zero increment on a closed stream, unknown SETTINGS
identifiers, every stream Sōzu refuses once the client has acknowledged its
SETTINGS (over its concurrency limit, including the lower limit back-pressure
sets, while the connection drains, or under flood pressure — buffer-pool
refusals excepted), every
reset the client provokes (see `h2_max_rst_stream_emitted_lifetime`), and each
received `GOAWAY` (a graceful close sends at most two, RFC 9113 §6.8). The
counter uses a 1-second sliding window with
_half-decay_ (it halves at each window roll rather than resetting), so a
threshold of `N` tolerates a one-shot burst of `N` glitches or a sustained rate
of roughly `N/2` glitches per second.

The default of `2000` absorbs the races of busy browser, mobile and gRPC
traffic; nghttp2 budgets the same class at a burst of 10 000 and 330 per
second. If `h2.flood.violation.glitch_window` fires on traffic you know is
benign, raise the threshold per-listener:

| Traffic profile                   | Suggested `h2_max_glitch_count` |
| --------------------------------- | ------------------------------- |
| Default / mixed public traffic    | 2000                            |
| gRPC / mobile / high cancellation | 4000                            |
| Load-test absorption only         | 10000                           |

Before raising blindly, drop the relevant module to `debug` level and check
which branch dominates — a single misbehaving backend or client emitting
`WINDOW_UPDATE` on closed streams can be fixed upstream instead of hiding behind
a larger budget. Never set the threshold to `u32::MAX`; the catch-all is the
last line of defence against peers that stay just under every specific per-frame
cap.

#### H2 connection tuning

Additional H2 parameters control connection-level behavior. All are optional
per-listener with safe compile-time defaults:

| Parameter                               | Default                 | Description                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| --------------------------------------- | ----------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `h2_initial_connection_window`          | 16777216 (16 MiB)       | Connection-level receive window size in bytes (RFC 9113 §6.9.2). Clamped to [65535, 2^31-1]. **Advertised to the peer, not enforced**: it sizes the one-shot `WINDOW_UPDATE(0, …)` grant and the grant-back cadence (one stream-0 `WINDOW_UPDATE` per half window received; a small window makes that hundreds per second at LAN speed, which peers' flood detection may refuse), and raising it raises no bound on inbound DATA. User-space memory is bounded by the buffer pool instead, which refuses one stream with `RST_STREAM(REFUSED_STREAM)` rather than failing the connection. The kernel is not: when Sōzu stops reading a connection, the peer may still send up to min(this window, `h2_max_concurrent_streams` × 65535) octets, about 6.25 MiB at the default 100 streams, which wait in that socket's receive buffer (Sōzu sets no `SO_RCVBUF`; autotuning caps it at `net.ipv4.tcp_rmem[2]`). See `doc/h2_mux_internals.md`, "The advertised connection-level receive window is not enforced" (sozu-proxy/sozu#1488).                  |
| `h2_max_concurrent_streams`             | 100                     | Maximum concurrent H2 streams the proxy accepts (`SETTINGS_MAX_CONCURRENT_STREAMS`). Minimum: 1. A connection that has 1000 streams refused within 60 seconds, by this limit or for want of buffers, is held to half of this limit until it closes, once, with a `warn!`; the client is not told and sees `REFUSED_STREAM` earlier.                                                                                                                                                                                                                        |
| `h2_stream_shrink_ratio`                | 2                       | Shrink threshold ratio for recycled stream slots, each of which holds two pool buffers. The internal stream Vec is shrunk when `total_slots > active_streams * ratio`, checked when a stream is created and at the end of every pass over the connection; a connection with no stream open keeps `ratio` slots. Minimum: 2. |
| `h2_max_header_list_size`               | 65536                   | Maximum accumulated HPACK-decoded header list size per request. Sōzu announces it to the peer (`SETTINGS_MAX_HEADER_LIST_SIZE`, RFC 9113 §6.5.2) and refuses a header block that passes it. Accounted as name + value + 32 octets per field, per §6.5.2; the per-field overhead also bounds the field count. The head of a request must also fit in `buffer_size`, which a client is not told: with the default 16393, a request is refused well before 65536.                                                                                                                                                                                                              |
| `h2_stream_idle_timeout_seconds`        | `max(30, back_timeout)` | Per-stream idle timeout in seconds. An open H2 stream on which no application data moves in either direction (non-empty DATA, or HEADERS) for this duration is cancelled (`RST_STREAM` / `CANCEL`, or `NO_ERROR` behind a complete response) to defend against slow-multiplex Slowloris. When unset the listener inherits `back_timeout` (floored at 30 s), and a stream on which nothing moves has the time of the backend connections of its request on top: 46.5 s with the defaults, see "The default stream idle timeout" below. Set it explicitly to cap the per-stream deadline, below `back_timeout` when under a slow-multiplex attack: a value that is set is the deadline of every stream, connection time included. Active uploads that trickle DATA frames reset the timer on each frame. The same timeout, without the time of the backend connections, also governs a second, independent guard: a stream whose buffered response cannot drain because the peer keeps its receive window exhausted (HTTP/2 window-stall / `WINDOW_UPDATE`-drip) is reaped too. That flow-control-stall guard is NOT refreshed by inbound activity, so neither an inbound DATA drip nor a `WINDOW_UPDATE(+1)` drip can keep a window-stalled stream alive: the deadline clears only on a genuinely open send window or once cumulative outbound progress reaches one max DATA frame (16 KiB), so a trickle below that floor ages out and is reaped, while legitimate slow-but-steady transfers (sustaining more than ~0.5 KiB/s at the 30 s default) are unaffected. The guard is bidirectional — it also reaps a stalled request **upload** to a slow H2 backend (returning the client a 502), so raise this timeout if you proxy large uploads to slow H2 backends. A continuously window-blocked peer sustaining less than ~0.5 KiB/s for a full timeout is the one disclosed residual (raise the timeout to tolerate it). |
| `h2_stream_read_grace_seconds` | 1 | How long an HTTP/2 stream may stay past its deadline until what its peers already sent is read, see "Streams past their deadline" below. `0` judges it at once. At most `h2_stream_idle_timeout_seconds` (1 when that is 0), or 30 when it is unset: a longer value is refused. |
| `h2_max_header_table_size`              | 65536                   | Maximum HPACK dynamic table size (`SETTINGS_HEADER_TABLE_SIZE`) accepted from the peer. Caps the peer-advertised value to prevent unbounded HPACK encoder memory growth.                                                                                                                                                                                                                                                                                                                                                                                   |
| `h2_max_header_fields`                  | 128                     | Maximum number of materialized header fields, enforced per HEADERS block and (independently) per trailers block — HPACK fields plus expanded cookie crumbs (RFC 9113 §8.2.3). Bounds the HPACK indexed-reference "header bomb", where 1-byte indexed references amplify into per-entry bookkeeping; cookie crumbs are counted individually (cf. Apache CVE-2026-49975). The same value bounds the trailer section of an HTTP/1.1 chunked request, where one field more is answered 400 (#1701). Minimum: 1. |
| `h2_graceful_shutdown_deadline_seconds` | 5                       | Maximum wall-clock seconds to wait for in-flight H2 streams after `GOAWAY(NO_ERROR)` has been sent during soft-stop. This includes a request whose header block is still arriving when the soft-stop lands. Once the deadline elapses the connection is forcibly closed, after a final `GOAWAY(NO_ERROR)` whose `last_stream_id` excludes a stream whose header block never completed. It also bounds the HTTP/2 sessions drained by `sozu cluster close-sessions`. Set to `0` to disable the forced close entirely — shutdown (or that drain) then waits for every stream to drain naturally (use with caution: a long-running request can delay the whole soft-stop indefinitely).                                                                                                                                                                         |

_Configuration example:_

```toml
[[listeners]]
address = "0.0.0.0:443"
protocol = "https"

# H2 connection tuning (optional, defaults shown)
h2_initial_connection_window = 16777216           # 16 MiB, min 65535, max 2147483647
h2_max_concurrent_streams = 100                   # min 1
h2_stream_shrink_ratio = 2                        # min 2
h2_max_header_list_size = 65536                   # HPACK decoded header budget
# per-stream idle timeout; unset, max(30, back_timeout) and the time to connect to the
# backends. Any value set here, 30 included, leaves that time out:
# h2_stream_idle_timeout_seconds = 30
h2_stream_read_grace_seconds = 1                  # read before a late stream is reset (0 = at once)
h2_max_header_table_size = 65536                  # HPACK dynamic table size cap
h2_max_header_fields = 128                         # max header fields/request (incl. cookie crumbs)
h2_graceful_shutdown_deadline_seconds = 5         # soft-stop forced-close deadline (0 = wait forever)
```

##### Streams past their deadline

A worker that had no CPU for a while finds streams past
`h2_stream_idle_timeout_seconds` whose client or backend was in time: the bytes wait
in the socket. The worker reads both sides before it judges. DATA puts the deadline of
its stream off, and a window that opens lets the response go. A stream for which
nobody sent anything is reset in the same pass, once the sockets are empty.

`h2_stream_read_grace_seconds` bounds that read. A late stream lasts so much longer,
one second by default, when that read cannot end:

- its client never stops sending, so that the socket is never empty;
- the reads of its client are paused, because Sōzu has no room for more.

With `0` a late stream is reset before anything is read, as in 2.3.8. A saved state
without the option gets the default. One that has a longer value than
`h2_stream_idle_timeout_seconds` allows is loaded with a warning, and the workers
apply the longest that is allowed.

##### The default stream idle timeout

`back_timeout` runs once the connection to the backend is established, and the
idle timeout of a stream runs from the last byte that the client sent or
received. When `h2_stream_idle_timeout_seconds` is unset, a stream on which
nothing moves is therefore cancelled after

```text
back_timeout + min(max_connection_attempts × (connect_timeout + 0.1 s), front_timeout) + 1 s
```

and never before `max(30, back_timeout)`. A backend that is slow to connect to
then has all of `back_timeout` to answer, and the client of one that never
answers gets the `504` of `back_timeout`. `max_connection_attempts` is that of
the cluster of the request, or the global one.

With the defaults (30 s, 5 attempts of 3 s, 60 s) this is 46.5 s. It was 30 s up
to 2.3.8: a request whose connection took a few seconds could be cancelled
(`RST_STREAM(CANCEL)`) before its `504`. The trade-off: a silent client, one that
only sends PING frames for instance, can hold a stream, its two buffers and its
place in `h2_max_concurrent_streams` for 16.5 s longer by default. Set
`h2_stream_idle_timeout_seconds` to the larger of 30 and `back_timeout` to restore
the former deadline.

A value given to a running listener is for its next connections, and cannot be
unset there: `sozu reload` leaves the key of a running listener as it is, even
when the file no longer has it. A restart, or a listener that is removed and
added again, brings the default back.

Connections that take longer than `front_timeout` together are not covered, nor is
a retry behind a backend that has used part of `back_timeout`: such a request can
still be cancelled. A response that waits because the client keeps its window
shut gets none of that time: it is cancelled `max(30, back_timeout)` after the
window began to hold it back. That comes first by default, so a stream that is
silent for this reason is an `H2::WindowStall` in the access log, and no longer
an `H2::IdleTimeout`.

##### End of an idle HTTP/2 connection

A client that asks for nothing during `front_timeout`, or during `request_timeout`
before its first request, is told so before its connection ends: Sōzu sends
`GOAWAY(NO_ERROR)` with the last stream that it may have acted on, over TLS with the
`close_notify` behind it. The client may send a request with a higher stream id again
on another connection (RFC 9113 §6.8), one that crossed the `GOAWAY` for example. A
client that never finished its preface and its SETTINGS gets no `GOAWAY`.

The client then has 1 second at most (never more than `request_timeout`) to close its
side. What it sends meanwhile is dropped, up to 256 KiB. Without that second, a late
request could reset the connection and take the `GOAWAY` away. An idle connection
therefore holds its place in `max_connections` for up to 1 second more. One whose
client leaves too little room for the `GOAWAY` and the `close_notify`, but takes a part
of them, holds it for one more `front_timeout`, and for another one each time that it
takes some more: the two are fewer than 100 octets. The first `front_timeout` in which
it takes nothing is the last.

Each such end adds one to `h2.goaway.sent.no_error` and to `h2.frames.tx.goaway`.

#### H2 RST_STREAM lifetime caps

In addition to the per-window `h2_max_rst_stream_per_window` threshold, three
connection-lifetime counters limit the RST_STREAM frames associated with a
single connection — two on the **received** side (Rapid Reset, CVE-2023-44487)
and one on the **emitted** side (MadeYouReset, CVE-2025-8671). Together they
catch patient-attacker patterns that stay just below the per-window threshold.

Each configured value is a **floor**, not a fixed ceiling: a cap trips only once
its count exceeds the floor and the ratio below is crossed. The ratio is taken
over the **backend-routed** streams of the connection: those a backend
answered, those Sōzu answered 502, 503 or 504 after selecting a backend that
then refused the connection, failed or timed out, and those it answered 503
because every backend of the cluster was failing its health check or backing
off after connection failures. A stream answered before any backend was
selected for another reason does not count, whatever its status: no route,
redirect, 401, 421, 429, a refusal, a 503 for a cluster with no backend, or a
session or buffer limit hit before selection. The two pre-response caps share
one count — resets the client sent before a response plus resets it provoked —
and trip once more than half of the backend-routed streams were reset before
their response. A connection whose client cancels a minority of its requests
therefore never accumulates toward a cap, however long it lives, while a client
that resets (or makes Sōzu reset) every stream it opens trips just past the
floor. This is the shape of Envoy's premature-reset guard, which closes a
connection once at least half of its streams, and at least 250 of them, were
reset before a response; Sōzu's floors are higher.

`h2_max_rst_stream_lifetime` leaves pre-response resets to the caps above: past
its floor, it trips once the resets received after a response started or on a
stream already closed outnumber the streams a backend answered. A stream reset
after its response started counts as answered before the check, so a client
that cancels its streams after their responses never trips it.

| Parameter                            | Default | Description                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| ------------------------------------ | ------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `h2_max_rst_stream_lifetime`         | 200000  | Floor of the cap on RST_STREAM frames **received** on this connection; trips once the resets received after a response started or on an already-closed stream also outnumber the streams a backend answered. |
| `h2_max_rst_stream_abusive_lifetime` | 1000    | Floor of the cap on "abusive" **received** RST_STREAM frames — resets the client sends on a frontend connection before the response starts, the Rapid Reset signature (CVE-2023-44487); trips once these resets plus the resets the client provoked are more than half of the backend-routed streams. Resets a backend sends on a backend connection never count as abusive: Sōzu opened those streams. |
| `h2_max_rst_stream_emitted_lifetime` | 10000   | Floor of the cap on RST_STREAM frames **emitted by the server** that the peer provoked (CVE-2025-8671 "MadeYouReset"): Content-Length mismatch, header parse error, oversized header block, PRIORITY self-dependency, zero-increment or overflowing `WINDOW_UPDATE` on an open stream. Trips once these resets plus the pre-response resets the client sent are more than half of the backend-routed streams. Each one also counts as a glitch. Resets Sōzu decides on its own are **not** counted: the idle-stream reaper's `CANCEL`, `REFUSED_STREAM` from its concurrency limit, back-pressure, buffer pool or `h2_stream_refusal_percent`, `STREAM_CLOSED` for DATA on a closed stream, and the error a failing backend response produces. `NoError` resets are not counted either. Crossing the cap emits `GOAWAY(EnhanceYourCalm)`. |

_Configuration example:_

```toml
[[listeners]]
address = "0.0.0.0:443"
protocol = "https"

h2_max_rst_stream_lifetime = 200000
h2_max_rst_stream_abusive_lifetime = 1000
h2_max_rst_stream_emitted_lifetime = 10000
```

#### Refusing new streams before the pre-response cap

The pre-response cap (`h2_max_rst_stream_abusive_lifetime`) ends the connection
with `GOAWAY(ENHANCE_YOUR_CALM)`, and every stream in flight on it with the
connection. Before that, Sōzu refuses new streams on the connection: each new
stream gets `RST_STREAM(REFUSED_STREAM)` and the streams already open keep being
served. A refused stream did no work, so the client may retry it (RFC 9113
§8.7). The refusal holds while all three hold:

- the client's pre-response resets are past `h2_stream_refusal_percent` of the
  cap's floor;
- they already outnumber the backend-routed streams — the cap's own ratio, so a
  client that would never trip the cap is never refused;
- the client reset a stream before its response within the last second. The
  pre-response count never decays, so a client that stops cancelling is served
  again one second after its last pre-response reset.

The cap and the other flood limits are unchanged. Like a refusal at
`SETTINGS_MAX_CONCURRENT_STREAMS` or during a graceful shutdown, each refusal
counts one glitch toward `h2_max_glitch_count` once the client acknowledged
Sōzu's SETTINGS: that budget is what ends the connection of a client that keeps
opening streams it is refused. A refusal is not counted as a provoked reset
and does not trigger the `SETTINGS_MAX_CONCURRENT_STREAMS` back-pressure.

A client that resets a stream Sōzu refused does not honour the refusal: that
reset counts as a pre-response reset, since the stream never had a response,
and Sōzu stops refusing streams on that connection, which then meets the cap
exactly as it would without the soft state. The refused stream is no longer
tracked, so its reset also counts one glitch, like any RST_STREAM on a closed
stream. Only the latest run of refused streams is remembered — the streams
refused since the last one Sōzu accepted; a reset of a stream refused before
that counts as a reset after a response, as without the soft state. A client
that does honour refusals can still meet this once: if it cancels a stream at
the moment Sōzu refuses it, its RST_STREAM crosses the `REFUSED_STREAM` and
counts as a reset of a refused stream, and the refusals end for the rest of that
connection, which then behaves as it would without the soft state.

Frames a client sent on a refused stream before it read that stream's
`REFUSED_STREAM` — DATA, request trailers — are ignored, as on any stream Sōzu
reset (RFC 9113 §5.1): the refused stream costs the client that stream only,
and the connection and its other streams carry on. This holds for every
refusal, not only this soft state: over `SETTINGS_MAX_CONCURRENT_STREAMS`,
during a graceful shutdown, whose drain still ends with `NO_ERROR`, and on
buffer-pool exhaustion. Sōzu remembers refused ids in the same bounded list as
the streams it reset (the last 256), and holds them to the same allowance: two
header blocks per stream and DATA within the stream's initial window, still
credited to the connection window. Each frame beyond that counts one glitch
(`h2_max_glitch_count`). The flood-pressure, graceful-shutdown and
`SETTINGS_MAX_CONCURRENT_STREAMS` refusals themselves count one glitch each once
the client acknowledged Sōzu's SETTINGS (a client that never acknowledges them
is disconnected after 5 s); a buffer-pool refusal counts none
([#1815](https://github.com/sozu-proxy/sozu/issues/1815)).

HEADERS on a client stream id that was never opened opens no stream. An id
above the last stream Sōzu accepted and at or below the highest id the client
used, skipped by the client (or refused longer ago than the list of reset
streams remembers), ends the connection with `GOAWAY(PROTOCOL_ERROR)` (RFC 9113
§5.1.1). Such an id below the last accepted stream takes the closed-stream path
and ends it with `GOAWAY(STREAM_CLOSED)`, as before.

Clients that retry fast meet the refusals too. A gRPC client whose calls hit
their deadlines cancels each one before its response — a pre-response reset —
and a client that retries a refused stream at once opens it again within the
second, so during such a storm its retries are refused, each costing a glitch,
until it stops cancelling for a second or its retries exhaust the glitch
budget and the connection ends with `GOAWAY(ENHANCE_YOUR_CALM)`. The per-window RST_STREAM rate
(`h2_max_rst_stream_per_window`) has no soft threshold: it counts every reset,
answered streams included, and with its half-decay a client at half the rate
never reaches the limit, so refusing there would refuse clients the limit never
cuts off. PING, SETTINGS, empty DATA, CONTINUATION and stream-0
`WINDOW_UPDATE` floods open no stream and have no soft threshold either. Each
refusal is counted in `h2.flood.stream_refused`.

| Parameter                   | Default | Description                                                                                                                                              |
| --------------------------- | ------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `h2_stream_refusal_percent` | 50      | Share, in percent, of the `h2_max_rst_stream_abusive_lifetime` floor at which new streams are refused. `0` disables the refusal; `100` or more never refuses before the cap itself trips. |

_Configuration example:_

```toml
[[listeners]]
address = "0.0.0.0:443"
protocol = "https"

h2_stream_refusal_percent = 50
```

#### Security and protocol settings

| Parameter            | Default | Description                                                                                                                                                                                                            |
| -------------------- | ------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `strict_sni_binding` | true    | Every HTTP request must have its `:authority` / `Host` covered by a SAN dNSName entry of the certificate served on this TLS session, with RFC 6125 §6.4.3 wildcard handling (CWE-346 / CWE-444). Per RFC 6125 §6.4.4, when the SAN dNSName list is present the Common Name is ignored; CN is only consulted as a fallback identity when the cert omits the SAN extension. Applies to HTTPS listeners only; plaintext listeners never have an SNI to compare against. When no certificate covers the SNI, the client got the generated certificate (see "A name no certificate covers"), and the host must then be the SNI itself. Misses are answered with 421 Misdirected Request (RFC 9110 §15.5.20). This matches Firefox / Chrome HTTP/2 connection-coalescing semantics (RFC 7540 §9.1.1 / RFC 9113 §9.1.1) — browsers reuse one H2 connection for any origin covered by the served cert. |
| `disable_http11`     | false   | Only accept HTTP/2 connections; clients that do not negotiate `h2` via TLS ALPN (including those that omit ALPN entirely) are dropped at handshake instead of silently downgrading to HTTP/1.1.                        |

_Configuration example:_

```toml
[[listeners]]
address = "0.0.0.0:443"
protocol = "https"

strict_sni_binding = true   # require :authority covered by served cert SANs (RFC 6125 wildcards, default)
disable_http11 = false      # allow HTTP/1.1 fallback (default)
sozu_id_header = "Sozu-Id"  # rename the per-request correlation header (default "Sozu-Id")
```

The `sozu_id_header` knob renames the correlation header Sozu injects on every
request AND response. Each request gets a unique ULID whose value is written to
both sides — operators can grep the same identifier across client logs, proxy
access logs, and backend logs. "Each request" includes every request of an
HTTP/1.1 keep-alive connection and every stream of an HTTP/2 connection: two
requests never share an id, even on one connection. Default is `Sozu-Id`; a common rebrand is
`X-Request-Trace` or `X-Edge-Id`. The value must be a valid HTTP header name
(token chars per RFC 9110 §5.1). Applies to both HTTP and HTTPS listeners.

#### `X-Real-IP` injection and anti-spoof elision

Two listener-scoped flags control how Sōzu handles the `X-Real-IP` header. They
default off (current behaviour: client-supplied value passes through, no proxy
injection) and are independently combinable:

| Parameter         | Default | Description                                                                                                                                                                                                                   |
| ----------------- | ------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `elide_x_real_ip` | false   | Strip any client-supplied `X-Real-IP` header from forwarded requests before they reach the backend. Anti-spoofing — without this, a client can claim any value and downstream apps that key on `X-Real-IP` trust it verbatim. |
| `send_x_real_ip`  | false   | Append a proxy-generated `X-Real-IP` header carrying `session_address.ip()` — the connection peer IP after PROXY-v2 unwrap, i.e. the original client IP.                                                                      |

The four valid combinations cover the typical use cases:

| `elide_x_real_ip` | `send_x_real_ip` | Behaviour                                                                                                                                                                                                                                                             |
| ----------------- | ---------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `false`           | `false`          | Default. Client header passes through, no proxy injection.                                                                                                                                                                                                            |
| `false`           | `true`           | Send-only. Both client and proxy headers reach the backend. **Operator caveat:** backends that read the _first_ `X-Real-IP` header (rather than the last) trust the client value over the proxy value. Use `elide_x_real_ip = true` alongside for full anti-spoofing. |
| `true`            | `false`          | Anti-spoof only. Client header stripped, no proxy injection.                                                                                                                                                                                                          |
| `true`            | `true`           | Anti-spoof + send. Client header stripped, proxy header carries the connection peer IP.                                                                                                                                                                               |

The injected value is the IP of the connection peer **after** PROXY-v2 unwrap.
When the listener has `expect_proxy = true` and the upstream sends a PROXY-v2
frame, `session_address` is rewritten to the original client IP before this
header is generated, so the carried address is the real client even with one (or
more) PROXY-v2 hops in front of Sōzu. A frame carrying the `LOCAL` command
(ver/cmd `0x20`) is the exception: it describes a connection the upstream proxy
originated itself, its address block is discarded per the HAProxy PROXY protocol
specification §2.2, and no address pair survives for the session to adopt. An
HTTP or HTTPS listener does **not** fall back to the connection peer: the
expect upgrade needs both endpoints (`HttpSession::upgrade_expect` in
`crates/proto/src/http.rs`, `HttpsSession::upgrade_expect` in `crates/proto/src/https.rs`), gets
neither, and the session is closed (`HttpSession::upgrade`,
`crates/proto/src/http.rs`). No `X-Real-IP` is injected because no request is ever read.
Only raw TCP listeners fall back to `peer_addr`, and they inject no HTTP
header. HAProxy pairs `LOCAL` with `AF_UNSPEC`, which already closed such a
session, so the only behaviour that changes is a forged `LOCAL` carrying a
populated address block: it used to be injected verbatim as `X-Real-IP`, and now
closes the session.

Both flags apply uniformly to HTTP/1 and HTTP/2 because the elision and
injection live on the shared `HttpContext::on_request_headers` callback. That
callback only sees the header block, so both frontends also drop client
attribution from a request's trailer section, unconditionally and whatever these
flags say (RFC 9110 §6.5.1): `X-Real-IP`, `X-Forwarded-For`, `Forwarded`,
`X-Request-Id`, `X-Forwarded-Proto`, `X-Forwarded-Port` and `X-Forwarded-Host`,
the single list `TRAILER_SPOOF_VECTOR_HEADERS`
(`crates/proto/src/protocol/kawa_h1/editor.rs`). H2 trailer HEADERS frames are filtered by
`pkawa::handle_trailer` (`crates/proto/src/protocol/mux/pkawa.rs`) and H1 chunked trailer
sections by `HttpContext::filter_request_trailers` (`editor.rs`), so a client
cannot spoof its address as a trailer to bypass the anti-spoof (#1689).

Both frontends also elide every field RFC 9110 §6.5.1 keeps out of a trailer
section because its evaluation is needed before the content: framing
(`Content-Length`, `Transfer-Encoding`), routing (`Host`), request modifiers
(`Cache-Control`, `Expect`, `Max-Forwards`, `Pragma`, `Range`, `TE`, and the
`If-*` conditionals), authentication (`Authorization`, `Proxy-Authorization`,
`Cookie`), content processing (`Content-Encoding`, `Content-Type`,
`Content-Range`, `Trailer`) and the connection-specific `Connection`,
`Keep-Alive`, `Proxy-Connection` and `Upgrade` (RFC 9110 §7.6.1), the list
`TRAILER_FORBIDDEN_FIELDS` (`crates/kawa/src/protocol/field.rs`). RFC 7230
§4.1.2 has a recipient ignore such a field "since processing them as if they
were present in the header section might bypass external security filters",
and RFC 9112 §7.1.2 lets it discard any trailer field, so the request is still
forwarded without them rather than refused (#1701 for H1). An H2 trailer block
is filtered against the same list by `pkawa::handle_trailer`
(`crates/proto/src/protocol/mux/pkawa.rs`) before a backend is chosen, so the set of
trailer fields left for an H1 or an H2 backend is the same (#1714); this says
nothing about how each backend protocol frames them. The connection-specific names of
the list never reach that filter on H2, because RFC 9113 §8.2.2 makes a field
block carrying them malformed and the stream is reset. An H1 trailer section is
also bounded by the listener's `h2_max_header_fields`, the bound the H2 frontend
applies to a trailer block: one field more, elided fields included, answers the
request 400, or cuts the response when the backend already started it. The
advisory `Trailer` request header is forwarded as sent, since RFC 9110 §6.6.2
makes it a hint the sender need not follow through.

One more trailer field stays out of a request, whatever its name: one whose line
also reads as a request line, such as `X-Note: /page HTTP/1.1`, where white space
comes just before `HTTP/`, in any case. Some servers do not read the trailer
section of a request, and take such a line for the next request of the
connection, which Sōzu has neither routed nor checked. The field is counted with
the forbidden ones above. Every other trailer field, such as `grpc-status`, is
forwarded. An HTTP/1.1 backend connection is closed behind the response to a
request that had one, rather than used again: such a server answers the trailers
too, and that answer would be taken for the one of the next request.

Both knobs are runtime-patchable via `UpdateHttpListenerConfig` /
`UpdateHttpsListenerConfig`. Each HTTP/2 stream reads them when it opens, so an
open HTTP/2 connection uses the new values from its next request on. An
HTTP/1.1 connection reads them once, when it starts: one that is already open
keeps the old values for all its requests until it closes. Before you rely on
`elide_x_real_ip` against forged addresses, make sure that the keep-alive
connections opened before the patch are gone.

The main process records both patched values in its `ConfigState`
(`ConfigState::update_http_listener` / `ConfigState::update_https_listener`,
`crates/command/src/state.rs`), so `sozu listener list`, `SaveState` and the state
replayed to a new worker on upgrade or restart carry the hot value rather than
the one the listener was created with.

```toml
[[listeners]]
address = "0.0.0.0:443"
protocol = "https"

elide_x_real_ip = true   # strip client-supplied X-Real-IP before forwarding
send_x_real_ip  = true   # inject a proxy-generated X-Real-IP carrying the peer IP
```

#### Forwarding headers: `X-Forwarded-*` and RFC 7239 `Forwarded`

The listener-scoped `forwarded_headers` key chooses which forwarding header
family Sōzu adds to every request it forwards. It applies to HTTP and HTTPS
listeners alike, and to HTTP/1 and HTTP/2 frontends alike, since both go through
`HttpContext::on_request_headers` (`crates/proto/src/protocol/kawa_h1/editor.rs`).

| Value         | Sōzu adds                                                                                                     | A client-supplied header                                                                                                                               |
| ------------- | ------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `both`        | Default, the historical behaviour: `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Port` and `Forwarded` | `X-Forwarded-For` and `Forwarded` chains are extended with this hop; an existing `X-Forwarded-Proto` / `X-Forwarded-Port` is kept as sent              |
| `x_forwarded` | `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Port`                                                    | Same as `both` for the `X-Forwarded-*` family; `Forwarded` passes through untouched unless the client's `Connection` names it                          |
| `rfc7239`     | `Forwarded` only (`proto=…;for="…";by=…`, RFC 7239 §4–§6)                                                     | `Forwarded` is extended with this hop (RFC 7239 §4); `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Port` and `X-Forwarded-Host` are **removed** |
| `none`        | nothing                                                                                                       | Every forwarding header passes through untouched, except one the client's `Connection` names, which is removed                                         |

In every mode, a forwarding header that the client's `Connection` names is
removed before the mode applies (see *Fields a peer names in `Connection`*
below): "passes through" holds for a header the client did not name.

`rfc7239` removes the four `X-Forwarded-*` headers Sōzu itself manages rather
than passing them through or converting them. RFC 7239 §8.1 states that a
forwarding header "cannot be relied upon to be correct, as it may be modified
[…] by every node on the way to the server, including the client". In this mode
Sōzu no longer appends its hop to `X-Forwarded-For`, so a client value passed
through would reach the backend with nothing Sōzu wrote after it, which is weaker
than `both`. Converting it into `Forwarded` elements, which RFC 7239 §7.4
encourages only "if it can be done in a sensible way", is not attempted either.
§7.4 warns that the order of pre-existing mixed headers cannot be known, and the
converted elements would be exactly as untrusted. RFC 7239 §4 allows a proxy to
remove forwarding fields, so the backend is left with one family whose last
element is Sōzu's. Other `X-Forwarded-*` names (for example
`X-Forwarded-Prefix`) are not forwarding attestations Sōzu manages and pass
through in every mode. A trailer cannot smuggle a forwarding header past the
mode: `pkawa::handle_trailer` (`crates/proto/src/protocol/mux/pkawa.rs`) for an H2
trailer block, and `HttpContext::filter_request_trailers`
(`crates/proto/src/protocol/kawa_h1/editor.rs`) for an H1 chunked trailer section, drop
`Forwarded`, `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Port` and
`X-Forwarded-Host` from trailers in every mode.

In the two modes that extend a client `Forwarded` chain, `both` and `rfc7239`,
a client `Forwarded` line that is not a well-formed RFC 7239 §4 list is
removed instead of extended. An unclosed quoted-string such as
`Forwarded: for="6.6.6.6` would otherwise swallow the element Sōzu appends
(`for="6.6.6.6, proto=http;for=…`), so a backend would read neither. Sōzu's
element then goes to an earlier well-formed `Forwarded` line, or into a
`Forwarded` header of its own, and is always parseable and last. A well-formed
chain is extended exactly as before. `x_forwarded` and `none` do not touch
`Forwarded`, so there a malformed line passes through as sent. Each removed
line increments the proxy counter `http.forwarded_malformed_elided` once, so a
non-conforming upstream proxy whose chain is being dropped — for example one
that writes an unquoted port (`for=1.2.3.4:80`) or an unquoted IPv6 address
(`for=2001:db8::1`) — shows up on the dashboard, not only in a `debug` log.

A listener whose `forwarded_headers` wire value names no mode is refused when
it is added or updated, by the main process and by the worker alike.

A frontend `rewrite_host` sends the pre-rewrite authority as
`X-Forwarded-Host` in `both` and `x_forwarded`, replacing a client one. In
`rfc7239` and `none` no `X-Forwarded-Host` is injected and the original
authority is not conveyed; under `none` a client `X-Forwarded-Host` passes
through as sent. Sōzu's `Forwarded` element carries `proto`, `for` and `by` in
every mode that emits it, never `host`.

**Fields a peer names in `Connection`.** RFC 9110 §7.6.1 makes every field a
`Connection` option names hop-by-hop, and asks an intermediary to remove those
fields and to remove or replace `Connection`. On an HTTP/1.x frontend Sōzu
removes every field the client's `Connection` names before routing, so neither a
frontend's header predicates, nor Basic auth, nor the backend sees it, and
forwards `Connection` with only the options it acts on itself: `close`,
`keep-alive` and `upgrade`. The fields those kept options name, `Keep-Alive`
and `Upgrade`, are forwarded with them, so the next hop still decides on them:
they and `Host`, `Content-Length` and `Transfer-Encoding` (below) are the
nominated fields Sōzu does not remove. Unknown options and the fields they name are no
longer forwarded. Forwarded as sent, a client's
`Connection: keep-alive, X-Forwarded-For, Forwarded, X-Real-IP` read as Sōzu's
own to a compliant next hop (for example Go's `httputil.ReverseProxy` or Apache
`mod_proxy_http`), which deleted the forwarding headers Sōzu appends after the
client's fields (those its `forwarded_headers` mode selects, and `X-Real-IP`
with `send_x_real_ip`) and the operator's request edits, appended later at
routing, and rebuilt `X-Forwarded-For` from Sōzu's address alone, so the
application lost the client address. A client forwarding header named that way
is removed, and where the mode adds that header Sōzu adds its own from the real
peer, as for a request without one; the access log's `xff_chain` is then empty.
A nominated `User-Agent` is not recorded in the access log either, and a
nominated `X-Request-Id` gives way to one Sōzu generates, which the access log
records, as for a request without one. `Host`,
`Content-Length` and `Transfer-Encoding` are never removed on a client's say-so:
only the option naming them goes. A named `Cookie` takes every cookie with it,
the sticky-session one included, and a named `Authorization` is gone before
Basic auth reads it. A named `TE`, which RFC 9110 §10.1.4 asks every client
sending `TE` to write, removes `TE: trailers` too, also towards an HTTP/2
backend. The response is treated the same way: a backend's `Connection` cannot
name away `Sozu-Id`, the response header edits or HSTS, towards an HTTP/1.x or
an HTTP/2 client. A message whose `Connection` lists only `close`,
`keep-alive` or `upgrade`, or that has none, takes no extra pass over its
headers, and the removal's work grows with the number of options and fields,
never with their product. An HTTP/2 client cannot
send `Connection` at all (RFC 9113 §8.2.2). RFC 9110 §7.6.1 also has the trailers
that `Connection` names removed: Sōzu forwards them, in both directions, since the
head that named them is gone when they come. The trailers it never takes from a
client (client attribution, framing, authentication and the like) are dropped
whether they are named or not. A `Connection` field in a backend's
trailer section is forwarded unfiltered to an HTTP/1.x client (the HTTP/2
converter drops it): that it cannot remove the headers Sōzu adds is an argument
from RFC 9110 §6.5.1, which forbids a recipient to merge a trailer field into
the header section unless the field's definition permits it, not a measurement.

Deployment order: Sōzu now removes what its peer's `Connection` names. Behind an
upstream proxy that forwards `Connection` as it received it, a client can
therefore name that proxy's `X-Forwarded-For` or `Forwarded` and have Sōzu
remove it, so the backend takes the proxy for the client. Upgrade the outermost
hop first, or make it remove `Connection` as RFC 9110 §7.6.1 requires.

> **Trust caveat.** With `none`, and with `x_forwarded` for `Forwarded`,
> Sōzu passes client-supplied forwarding headers through without adding its
> own hop, so the backend cannot tell a value the client forged from one an
> upstream proxy wrote. Use those modes only when every client reaches Sōzu
> through a trusted proxy that sets the headers itself, or when the backend
> ignores them.

`forwarded_headers` is independent of `elide_x_real_ip` and `send_x_real_ip`:
`X-Real-IP` belongs to neither family, and `send_x_real_ip = true` still injects
it under `none`. The access log's `xff_chain` records a client `X-Forwarded-For`
in every mode, including when `rfc7239` removes it from the forwarded request.
The `http.trusting.x_proto` and `http.trusting.x_port` counters (and their
`.diff` variants) count only in `both` and `x_forwarded`, the modes in which a
client `X-Forwarded-Proto` / `X-Forwarded-Port` is kept in place of Sōzu's own.

The key is runtime-patchable with `UpdateHttpListenerConfig` /
`UpdateHttpsListenerConfig` (`sozu listener {http,https} update
--forwarded-headers <mode>`) and takes effect at the same boundary as
`send_x_real_ip`: the next HTTP/2 stream, and the next HTTP/1.1 connection
(`doc/configure_admin_ops.md`, "When a patch takes effect on traffic already in
flight").

```toml
[[listeners]]
address = "0.0.0.0:443"
protocol = "https"

forwarded_headers = "rfc7239"   # both (default) | x_forwarded | rfc7239 | none
```

#### Headers a client sends to pose as a proxy: `elide_client_forwarding_headers`

By default Sōzu trusts the forwarding headers a request arrives with, which is
right behind a load balancer that writes them: in `both` and `x_forwarded` a
client `X-Forwarded-Proto` or `X-Forwarded-Port` is kept in place of Sōzu's own
(the `http.trusting.*` counters above), `X-Forwarded-Host` passes through
unless a `rewrite_host` replaces it, `X-Real-IP` passes through unless
`elide_x_real_ip` is set, and a client correlation header (`Sozu-Id`, or the
`sozu_id_header` name) reaches the backend ahead of Sōzu's own. On a listener
that clients reach directly, any client therefore chooses the scheme, port,
host, address and request id the backend reads, for example
`X-Forwarded-Proto: https` on a plain HTTP request to an application that
trusts it for its secure-cookie or redirect decisions.

The listener-scoped `elide_client_forwarding_headers` key, off by default,
removes them instead. With it, a client header named

- `X-Forwarded-Proto`, `X-Forwarded-Port`, `X-Forwarded-Host`, `X-Real-IP`, or
  the listener's correlation header, in any case and with `_` in place of any
  `-` (`X_Forwarded_Proto`, `x-forwarded_port`, `Sozu_Id`), or
- `X-Forwarded-For` written with a `_` (`X_Forwarded_For`)

is removed before routing, on HTTP/1 and HTTP/2 frontends alike. The `_`
spellings are removed because CGI and WSGI servers fold a header name into
one `HTTP_*` variable (RFC 3875 §4.1.18), so `X_Forwarded_Proto` reaches such
an application as the `X-Forwarded-Proto` Sōzu writes. Sōzu then adds its own
values as usual: the `X-Forwarded-*` family under `both` and `x_forwarded`,
`X-Real-IP` with `send_x_real_ip`, and its correlation header always. Under
`rfc7239` and `none` no `X-Forwarded-Proto` or `-Port` is added, so the
backend receives none.

The `X-Forwarded-For` and `Forwarded` chains are still extended, never
replaced: their last element is Sōzu's, and a backend reads the client
address from that last element, not the first. `X-Request-Id`, which Sōzu
keeps on purpose for end-to-end tracing, and other names such as
`X-Forwarded-Prefix` pass through. A trailer section already loses
`X-Forwarded-*`, `Forwarded`, `X-Real-IP` and `X-Request-Id` in every mode;
a correlation header in a trailer is not removed.

Each removed field increments the proxy counter
`http.client_forwarding_header_elided` once. Behind a load balancer that does
set these headers, that counter climbs on every request and the backend stops
receiving the load balancer's values: leave the key off there.

The key is runtime-patchable through the `elide_client_forwarding_headers`
field of `UpdateHttpListenerConfig` / `UpdateHttpsListenerConfig`, which
`sozu listener {http,https} update --elide-client-forwarding-headers` (or
`--no-elide-client-forwarding-headers`) sends, and takes effect at the same
boundary as `forwarded_headers`: the next HTTP/2 stream, and the next HTTP/1.1
connection. `sozu listener {http,https} add` takes the same two flags; without
either, the listener gets the default.
`sozu listener list` shows it once it is written in the configuration or
patched; an absent key is not shown and reads as `false`.

```toml
[[listeners]]
address = "0.0.0.0:80"
protocol = "http"

elide_client_forwarding_headers = true   # clients reach this listener directly
```

#### TLS handshake log severity cheat-sheet

Sōzu tiers the log severity of every rustls handshake error by root cause so
scanner noise does not crowd out real configuration errors (commit `156cc217`).
Operators monitoring logs should expect the following classification:

| Error variant                                                                                                                              | Level   | Typical cause                                                                                                                            |
| ------------------------------------------------------------------------------------------------------------------------------------------ | ------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `NoApplicationProtocol`, `NoKxGroupsInCommon`, `NoCipherSuitesInCommon`, `NoCertificatesPresented`                                         | `warn`  | Remote scanner / ssllabs probe with restricted cipher or ALPN set. **Benign** — no action required unless the client is legitimate.      |
| `InappropriateMessage`, `InappropriateHandshakeMessage`, `InvalidMessage`, `PeerMisbehaved`, `PeerIncompatible`, `PeerSentOversizedRecord` | `warn`  | Peer protocol violation — typically a broken or outdated TLS client, occasionally a port-scan. Review if persistent from a known client. |
| `InvalidCertificate`, `DecryptError`                                                                                                       | `warn`  | Client certificate rejected (e.g. expired, unknown CA) or bad shared key material. Relevant only when mTLS is configured.                |
| `AlertReceived(_)`                                                                                                                         | `debug` | Client sent a TLS alert (e.g. `user_canceled`, `close_notify_required`) — conversation-level noise.                                      |
| Everything else (server-side faults, unexpected internal errors)                                                                           | `error` | Real bug or misconfiguration on the proxy. **Actionable** — triage immediately.                                                          |

In particular, the recurring
`Could not look up a certificate for server name "<name>"` line (issue #774) is
emitted at `warn` when the `rustls::server::ClientHello` SNI does not match any
configured frontend — the usual culprit is a generic scanner (Shodan, ssllabs,
Censys) probing `default.example` or an IP-only hello. No action required unless
the name matches a frontend you expect to serve.

## Frontend matching: pairing, precedence, and patterns

This section covers operator-facing rules that surfaced as
[#1220](https://github.com/sozu-proxy/sozu/issues/1220),
[#1221](https://github.com/sozu-proxy/sozu/issues/1221), and
[#1222](https://github.com/sozu-proxy/sozu/issues/1222).

### HTTPS listener pairing — frontends and cluster protocol

A `protocol = "https"` listener terminates TLS at the listener boundary. After
termination, the request is plaintext HTTP/1.1 or HTTP/2 (the listener decides
via ALPN), and the routed cluster sees it as `protocol = "http"`. Frontends
bound to an HTTPS listener address therefore declare `protocol = "http"` on the
cluster — there is no separate `protocol = "https"` cluster mode.

Working configuration (one HTTP listener, one HTTPS listener, both routing to
the same backend pool):

```toml
[[listeners]]
protocol = "http"
address = "[::]:80"

[[listeners]]
protocol = "https"
address = "[::]:443"

[clusters.example]
protocol = "http"  # plaintext after TLS termination at the listener
backends = [
  { address = "[::1]:8080" },
]

[[clusters.example.frontends]]
address = "[::]:80"
hostname = "subdomain.domain.tld"

[[clusters.example.frontends]]
address = "[::]:443"
hostname = "subdomain.domain.tld"
certificate = "/etc/sozu/certificates/subdomain.domain.tld/certificate.pem"
certificate_chain = "/etc/sozu/certificates/subdomain.domain.tld/certificate_chain.pem"
key = "/etc/sozu/certificates/subdomain.domain.tld/key.pem"
```

A frontend of the file on an HTTPS listener needs a certificate: its own
`certificate` and `key`, or those of the listener. Sōzu refuses a file that
gives neither, and names the frontend. With a `certificate` and no `key`, the
file loads and the workers do not serve the frontend: Sōzu warns of it. A `key`
or a `certificate_chain` without a `certificate` has no effect, and Sōzu warns
of that too. An HTTPS listener without any frontend does start: it answers 404
to every request until frontends are added through the command socket.

The listener-end-to-end design is intentional: TLS settings (cipher list, ALPN,
SNI binding, X-Real-IP elision) live on the listener; per-cluster TLS-to-backend
remains a separate v2.1.0 feature
([#1218](https://github.com/sozu-proxy/sozu/issues/1218)).

### Path matching precedence within a frontend

Path filtering in Sōzu is **frontend-level**, not backend-level. Backends inside
a cluster cannot be restricted to a path; if you need different backend pools
for `/` and `/some-path` on the same hostname, declare two clusters that share
the hostname and differ on the frontend `path` rule. For example, sending
`example.com` to one backend pool and `example.com/instance` to another:

```toml
[clusters.example-main]
protocol = "http"
frontends = [
  { address = "0.0.0.0:443", hostname = "example.com" },
]
backends = [
  { address = "127.0.0.1:8001" },
  { address = "127.0.0.1:8002" },
]

[clusters.example-instance]
protocol = "http"
frontends = [
  { address = "0.0.0.0:443", hostname = "example.com", path = "/instance" },
]
backends = [
  { address = "127.0.0.1:8011" },
  { address = "127.0.0.1:8012" },
]
```

A request to `https://example.com/instance/foo` matches the longer prefix
`/instance` and lands on `example-instance`; everything else falls back to the
empty-prefix frontend on `example-main`. Per-frontend `certificate` / `key` /
`certificate_chain` fields are omitted here for brevity but are valid on each
frontend entry.

When multiple frontends share the same `(address, hostname)` tuple, the one with
the highest `priority` that matches the request answers (see "Explicit priority"
below). When they have the same priority, which is the case without the key, and
differ only on `path` / `path_type`, the lookup resolves them in one pass over the
rules in declaration order. Exactly one thing ends that pass early, and whether
a rule does so depends on its `method` as much as its `path_type`:

1. An `EQUALS` or `REGEX` rule that **also carries a `method` matching the
   request** answers immediately. It beats any `PREFIX`, however long, and any
   rule declared without a `method`, in either declaration order. This is the
   only short-circuit in the scan. Between two such rules the **first declared**
   answers: neither exact-match nor pattern outranks the other, and longer
   literal substrings within a regex are not weighted.
2. Everything else is accumulated rather than returned, and a later match
   replaces an earlier one. Among `PREFIX` rules that resolves to longest-wins;
   for `EQUALS` and `REGEX` rules declared **without** a `method` it resolves to
   last-declared-wins — the opposite of the case above.

A `path_type = "REGEX"` pattern is **anchored at both ends**. The configured
value is wrapped as `\A(?:…)\z` when the frontend is registered, so it must
match the **whole** request path: the pattern `bc` does **not** match `/abcd`,
and `/ab` does not match `/abcd` either. That is the same both-ends anchoring
regex *hostname* segments have carried since v2.0.0 — see "Regex hostname
segments" below, which also carries the alternation rule that follows. Every
branch of an alternation is anchored, not just the first and last: `/a|/b`
matches `/a` and `/b` and neither `/axx` nor `/xx/b`.

**This is a behaviour change, and it narrows existing rules** (sozu#1350). Up to
and including 2.2.1 the value was compiled verbatim and matched with `is_match`,
which is a substring search, so every `REGEX` path rule also matched in the
middle of a path. If you were relying on that, make the wildcards explicit —
and put them on the side the pattern is **open** on:

| the rule you have       | used to match     | after anchoring         | write instead                       |
|-------------------------|-------------------|-------------------------|-------------------------------------|
| `bc` (substring)        | `/abcd`           | only the path `bc`      | `.*bc.*`                            |
| `/api` (prefix-shaped)  | `/api/v1`         | only `/api`             | `/api.*`, or `path_type = "PREFIX"` |
| `\.js$` (suffix-shaped) | `/static/app.js`  | nothing a client sends  | `.*\.js$`                           |

**The third row is the one that breaks silently, and a trailing `.*` does not
fix it.** Extension routing — `\.js$`, `\.(js|css)$`, a trailing `/v1$` — is
open at the *start*, so it needs a **leading** `.*`. Measured on this release:
`\.js$` no longer matches `/static/app.js`, `\.(js|css)$` no longer matches
`/a/b/style.css`, and `/v1$` no longer matches `/api/v1`. The remediation from
the other two rows makes it no better — `\.js.*` still does not match
`/static/app.js`, and `/v1.*` still does not match `/api/v1` — while
`.*\.js$`, `.*\.(js|css)$` and `.*/v1$` all match again.

An end-anchored pattern with nothing before it can now only match a path that
*is* its own suffix. For `\.js$` that is the literal path `.js`, which no
origin-form request-target ever is, since those begin with `/`: the rule stops
matching anything a client can send. `/v1$` is less dramatic and no less
broken — it still matches `/v1`, and no longer matches `/api/v1`.

An empty `REGEX` value used as a catch-all matched every path and now matches
only the empty path.

The narrowing applies to **deny rules**, and that is where it bites hardest. A
frontend with no `cluster_id`, and one carrying `redirect = "unauthorized"`,
both answer 401 for the paths their rule matches, through the very same
`path`/`path_type` matching. A loosely written `REGEX` deny that used to cover a
whole family of paths now covers exactly one: a `REGEX` deny of `/admin` still
denies `/admin`, but no longer denies `/admin/secret` or `/administrator` —
those requests fall through to whatever else matches, which may be a frontend
that serves them. **Audit every deny-shaped `REGEX` frontend before upgrading**
and widen the ones meant as a subtree (`/admin.*`).

Anchors written by hand keep working and are never stripped: in the `regex`
crate's default mode `^` and `$` are exactly `\A` and `\z`, so an already
anchored `^/abc$` is unchanged by the wrapping. A **half**-written one gains the
anchor it was missing, and that cuts both ways. `^/abc` gains the end and stops
matching `/abcd` — a narrowing. `\.js$` gains the **start** and stops matching
every path that merely ends in `.js`; measured, `/static/app.js` no longer
matches. That second direction is the destructive one, and it is the suffix row
of the table above.

A pattern that does not compile is still rejected at frontend registration, and
anchoring never turns an invalid pattern into a valid one: the configured value
is compiled on its own first, precisely so that the wrapper's own parentheses
cannot balance an unbalanced pattern. The reverse is possible, though rare — a
pattern that compiles bare can be **rejected** once wrapped, because the
appended `)\z` has to survive whatever the pattern left open. Two measured
cases: `(?x)/api/v1 # v1 only` compiles bare and fails wrapped with
`error: unclosed group`, the appended `)` having landed inside the `#` comment
that `(?x)` mode enables; and a 249-deep nested group compiles bare and fails
wrapped with `error: exceed the maximum number of nested parentheses/brackets
(250)`. Both surface like any other bad pattern — `RouterError::InvalidPathRule`
at frontend registration, refused by the main process before any worker sees it,
so the outcome is a loudly rejected frontend and never a silently mis-routing
one.

Throughout this section, **request path** means the request-target as it arrives
on the wire, *including any query string*: a `GET /abc?x=1` is matched against
`/abc?x=1`, not `/abc`. That bites `EQUALS` first — a `path_type = "EQUALS"`
rule for `/abc` does **not** match a request carrying a query string, which is
what `EQUALS_PATH` (below) is for — and now
it bites `REGEX` the same way, because the pattern is anchored: a `REGEX` of
`/abc` does not match `GET /abc?x=1` either. Append `.*` when the rule has to
survive a query string — on the side the pattern is open on, per the table
above. After a `$` it does nothing: measured, `^/abc$.*` does not match
`/abc?x=1`. A suffix rule that must tolerate a query string has to spell it
out, `.*\.js([?].*)?`, which matches `/static/app.js` and `/static/app.js?v=2`
and not `/static/app.json`. That last point is not new — `\.js$` did not match
`/static/app.js?v=2` before this release either. It also changes which rule
wins in the whole-path case below.

A request path never carries a fragment: RFC 9112 §3.2 leaves it out of every
form of request-target, and Sōzu refuses a target holding a `#` before any rule
is matched. An HTTP/1.1 request such as `GET /panel#`, `GET /panel?x=1#y` or
`GET http://example.com/panel#` is answered `400 Bad Request` and counted in
`http.frontend.request_target_fragment`; an HTTP/2 stream whose `:path` holds a
`#` is reset and counted in `h2.headers.rejected.invalid_path`. No rule has to
account for a `#` therefore, and none can be sidestepped by appending one. A
percent-encoded `%23` is not a fragment: it is matched and forwarded as sent.

#### Matching the path alone: `REGEX_PATH`

`path_type = "REGEX_PATH"` is a `REGEX` matched against the path **without** its
query string: the request-target up to its first `?` (sozu-proxy/sozu#1909).
This is the Gateway API HTTPRoute `RegularExpression` path match, Traefik's
`PathRegexp` and Envoy's `safe_regex`. Everything else is `REGEX`'s: the pattern
is anchored at both ends the same way, compiled and validated the same way, and
takes the same place in the precedence above, so a `REGEX_PATH` and a `REGEX`
rule rank exactly as two `REGEX` rules would. `REGEX` itself is unchanged and
keeps matching the path together with its query — use it when the rule has to
read the query. A request-target holding a `#` reaches neither, being refused
before any rule is matched (see above).

| pattern     | request path    | `REGEX` | `REGEX_PATH` |
|-------------|-----------------|---------|--------------|
| `/api/.+`   | `/api/?x=1`     | match   | no match — the path `/api/` has nothing after the slash |
| `/api/.+`   | `/api/x?y`      | match   | match        |
| `^/api/v2$` | `/api/v2?x=1`   | no match | match       |
| `/a[?]x=1`  | `/a?x=1`        | match   | no match — a path-only pattern never sees the query |

With `rewrite_path`, every `$PATH[n]` of a `REGEX_PATH` frontend comes from that
path-only match — `$PATH[0]` is the path without its query — and the request's
original query string, `?` included, is **appended** to the rewritten path,
unless the rewritten path already carries a `?` of its own: then its query is
kept as written and the original one is dropped. A request without a `?` gets
nothing appended; a request ending in a bare `?` keeps it. The redirect
`Location` of a frontend that redirects (`"permanent"`, `"found"`, `"see_other"`,
`"temporary_redirect"` or `"permanent_redirect"`) is built from the same rewritten path, so it carries the query over
too:

```toml
[[clusters.api.frontends]]
address      = "0.0.0.0:80"
hostname     = "example.com"
path         = "/api/(v[0-9]+)/(.*)"
path_type    = "REGEX_PATH"
rewrite_path = "/$PATH[1]/$PATH[2]"
# GET /api/v2/users?id=7 reaches the backend as GET /v2/users?id=7
```

A `REGEX` frontend gets no such append: its captures already span the query
string, and the rewritten path holds whatever the template took from them.

The CLI spelling is `--path-regex-path <pattern>`. `--path-prefix`,
`--path-regex` and `--path-equals` take precedence over it when several are
given.

#### Matching the path alone: `EQUALS_PATH`

`path_type = "EQUALS_PATH"` is an `EQUALS` compared with the path **without**
its query string: the request-target up to its first `?`. Everything else is
`EQUALS`'s: the comparison is byte for byte, on the whole path, and the rule
takes the same place in the precedence above, so an `EQUALS_PATH` and an
`EQUALS` rule rank exactly as two `EQUALS` rules would. `EQUALS` itself is
unchanged and keeps comparing the path together with its query.

| value     | request path  | `EQUALS` | `EQUALS_PATH` |
|-----------|---------------|----------|---------------|
| `/admin`  | `/admin`      | match    | match         |
| `/admin`  | `/admin?x=1`  | no match | match         |
| `/admin`  | `/admin?`     | no match | match         |
| `/admin`  | `/admin/`     | no match | no match: another path |
| `/admin`  | `/admins?x=1` | no match | no match      |
| `/a?x=1`  | `/a?x=1`      | match    | refused when the frontend is added |

**Use it, not `EQUALS`, on a frontend that guards one exact path.** Every HTTP
server reads `GET /admin?x=1` as a request for the path `/admin`. Beside a
broader frontend such as `path = "/"`, an `EQUALS` frontend for `/admin` that
denies, answers or asks for credentials (`required_auth`, `redirect =
"unauthorized"`, `"silent_close"` or `"answer"`, or no `cluster_id` and no
redirect) is therefore
stepped around by adding `?x` to the request: the `EQUALS` rule does not match,
the broader frontend takes the request, and the backend serves `/admin`:

```toml
[[clusters.app.frontends]]
address  = "0.0.0.0:80"
hostname = "example.com"
path     = "/"

# Every request this frontend matches is answered 401.
[[clusters.app.frontends]]
address   = "0.0.0.0:80"
hostname  = "example.com"
path      = "/metrics"
path_type = "EQUALS_PATH"
redirect  = "unauthorized"
# GET /metrics and GET /metrics?x=1 are both refused. With "EQUALS",
# GET /metrics?x=1 would reach the backends of `app`.
```

Sōzu logs a `warn` line when such an `EQUALS` frontend is added, in the main
process and in each worker: ``Frontend[path_kind=equals, path_bytes=…]: this
frontend refuses the requests it matches or asks them for credentials, and an
EQUALS rule compares the path together with its query string […] Use path_type
EQUALS_PATH to match the path alone``. The frontend is installed all the same,
and behaves as it always did. An `EQUALS` value that holds a `?` was written
with its query in mind and is not reported; neither is an `EQUALS` frontend
that forwards or redirects without restricting anything, where a miss changes
which backend answers and not whether one may.

An `EQUALS_PATH` value is a path: one that holds a `?` could never match and
is refused when the frontend is added, like a `REGEX` that does not compile. In
a configuration file it is an error, and Sōzu does not start: at boot a
frontend the main process refuses is otherwise skipped with a `warn` line, and
a guard that is skipped leaves its path open.
What the path-only kind does **not** change is which path it compares: `/admin/`,
`/admin;x`, `/admin%20` and `/Admin` are other paths, matched by neither kind,
although some backends serve some of them as `/admin` (see "Non-canonical
request paths" below for what Sōzu refuses and what it cannot know). A
`PREFIX` frontend covers the path and everything under it, and remains the
right choice to guard a whole subtree.

With `rewrite_path`, an `EQUALS_PATH` frontend follows `REGEX_PATH`: `$PATH[0]`
is the path without its query, and the request's original query string is
appended to the rewritten path unless that path carries a `?` of its own.

The CLI spelling is `--path-equals-path <value>`; the four older path options
take precedence over it when several are given.

`method` is optional on a frontend, so tier 2 is the default shape unless you
set one; declaration order is load-bearing in more cases than it looks. See
"When declaration order decides" below, or set a `priority` to depend on neither.

Operators wanting to route `/.well-known/acme-challenge` separately from `/` on
the same hostname should declare:

```toml
[[clusters.acme-helper.frontends]]
address = "[::]:80"
hostname = "mail.example.tld"
path = "/.well-known/acme-challenge"
path_type = "PREFIX"

[[clusters.mail-server.frontends]]
address = "[::]:80"
hostname = "mail.example.tld"
path = "/"
path_type = "PREFIX"
```

Both PREFIX rules match a request, but the longer prefix
(`/.well-known/acme-challenge`) wins per the longest-match rule above — and note
*why* that example is safe to declare in any order: it is built from `PREFIX`
rules only, of one `priority`. That is a property of `PREFIX`, not a general
guarantee.

### Non-canonical request paths

Path rules match the request path **as it arrived**, byte for byte, and most
backends do not: they decode `%61` into `a`, merge `//` and resolve `/./` and
`/../` before they look the path up. Up to and including 2.3.8 that let a
client reach a protected path through another frontend. With an open `path =
"/"` frontend beside an `/admin` frontend carrying `required_auth = true`,
`GET /%61dmin/secret.txt`, `//admin/secret.txt`, `/./admin/secret.txt` or
`/x/../admin/secret.txt` was routed to `/`, and a normalizing backend served
`/admin/secret.txt` without asking for credentials. A deny frontend (no
`cluster_id`, or `redirect = "unauthorized"`) was skipped the same way. Envoy
CVE-2019-9901 is the same class.

Sōzu still routes on the bytes it received, and still forwards them unchanged.
When a request path selects a frontend and some reading would change it, the
router looks the request up again under each **reading** of the path, the ways
a backend may decode and normalize it (below), and **answers 400 when one of
them selects another frontend** than the path as received, or none. Otherwise
the request is served exactly as before. A path that selects no frontend is
not checked: it is answered 404 and never forwarded, whatever its readings
select, so no reading of it reaches a backend. Every request therefore gets
the frontend it got before this check existed, or a 400; the check never moves
a request to another frontend. The one request
routed differently is a bare query, now looked up under `/` (below). Each refusal
increments `http.path_divergence` and logs a `warn` line ``rejecting request:
the path does not start with `/`, or a reading of it selects another
frontend``, with the lengths of the authority and the path and never the path
itself.

A path that selects no frontend, on a host the listener does not serve or
outside every frontend of its host, costs its lookup alone, however long and
irregular it is: an HTTP/2 client can resend a long `:path` for a few bytes
through its HPACK table, and without this each such request would cost up to
the 34 lookups below for a 404. A path that selects a frontend pays the
check whoever sends it. The cost, measured in `crates/lib/benches/router_lookup.rs`,
whose lookup and allocation counts the unit test
`a_lookup_allocates_what_the_raw_lookup_did` holds: on a listener where no `PREFIX` or `EQUALS` value is rewritten by a
reading (see below), a path every reading leaves unchanged — the common case, a
canonical path holding no `\` and no escape but `%00`, `%25`, `%3F` or `%23` —
costs one scan of its bytes, and its lookup makes the same 2 allocations it
made before this check. Any other path costs one more lookup per form that
reads it, or a rewritten value, differently from the forms already looked up,
and the allocation of those forms, **34 lookups at most** (`MAX_CHECK_LOOKUPS`):
five readings after each of four decodings, and fourteen more forms at the URL
stage (below) when it runs, where each of the two decodings that write no
separator leaves two readings instead of five. A decoding that decodes nothing
in the path that the one before it keeps, and reads no installed value
differently, is skipped before its forms are computed, and the URL stage runs
only for a path holding a raw `\` or a dot segment beside an escaped `/` or
`\`, so a path holding none of those and no escape of a reserved or non-ASCII
byte takes no more lookups and allocations than the canonical form alone, but
for one allocation: a path holding no run of `/` and no dot segment written
`.`, one of whose `%2e` escapes spells a dot segment, is decoded once to see
whether its readings agree before they are computed one by one, one allocation
more than before (`/static/%2e/js/app.min.js?v=3`: 16 allocations, 15 before).
On the bench's route table (1,000 other hostnames, five prefixes on the host
under test):

| path                                       | lookups of the check | allocations | time per lookup |
|--------------------------------------------|----------------------|-------------|-----------------|
| `/static/js/app.min.js?v=3`                | 0                    | 2           | 135 ns          |
| the same, beside a rewritten value         | 1                    | 2           | 440 ns          |
| `/café/menu` (raw bytes above 0x7F)        | 0                    | 2           | 140 ns          |
| `/files/my%20file.txt`, `/caf%C3%A9/menu`  | 1                    | 3           | 470–520 ns      |
| `/files/a\b.txt`                           | 1                    | 4           | 630–670 ns      |
| `/static/./js//app.min.js?v=3`             | 4                    | 15          | 1.3–1.4 µs      |
| twenty distinct readings as sent           | 20                   | 67          | 7.6 µs          |
| 34 distinct forms, the most there can be   | 34                   | 67          | 10.6 µs         |
| the same, followed by almost 16 KiB more   | 34                   | 67          | 1.1 ms          |

The lookups and allocations are exact; the times are criterion medians on one
shared machine and say no more than their order of magnitude. The last row
follows the path of the row before it with `/a%2Fb%5Cc\d/./e//..` repeated, to
almost 16 KiB: the lookups are bounded, but each form is computed over the
whole path, so the time of the check grows with the path's length, and that
path took 5 lookups, 10 allocations and 121 µs before. A path holding
`%20` or `%C3%A9` is looked up once more because a backend that decodes it
serves `/files/my file.txt` or `/café/menu`, which another `PREFIX` value may
claim: its readings read alike and are looked up once, and that lookup, the
decoded copy and the setup of the check (the second row: one lookup, no form)
make it about three and a half times the canonical path's time.

A `REGEX` or `REGEX_PATH` rule is evaluated again in each of those lookups, and
records a `regex_matching_time` sample each time.

The path is checked up to its first `?` or `#`; the query and fragment are
carried unchanged, so `EQUALS` and `REGEX` rules that read the query keep their
meaning. No request reaches the check with a `#`, though: HTTP/2 refuses one
in `:path`, and over HTTP/1.1 a request target holding one is answered 400
before routing (see "Path matching precedence within a frontend" above) and
counted in `http.frontend.request_target_fragment`, not in
`http.path_divergence`. So `/x#/../admin/secret.txt`, which Go cleans to
`/admin/secret.txt`, is refused rather than routed on `/x` and served by an
open `path = "/"` frontend. The router receives the path of an
absolute-form target, everything after its authority, so
`GET http://example.com//admin/x HTTP/1.1` is checked exactly like
`GET //admin/x`.

A path that does not start with `/` is **refused the same way**, before any
lookup, except an empty path, a bare query and the `*` of `OPTIONS *`, the
method in any case, as the HTTP/1.1 parser reads it (`options *`). A bare query
is what the HTTP/1.1 parser hands the router for the empty path of an
absolute-form target, the `?k=v` of `GET http://example.com?k=v HTTP/1.1`
(HTTP/2 refuses a `:path` that does not start with `/`). RFC 3986 §6.2.3 reads
that empty path as `/`, and so does a backend that parses the target it
receives, forwarded as sent. It is now looked up as `/?k=v`: every frontend
that matches that path — a `path = "/"` prefix, a `REGEX` or `REGEX_PATH` value
matching it — can now take it, where only a frontend whose `path` is omitted
(or a `REGEX` matching `?k=v`) matched it before, so such a path-less frontend
no longer takes it from a protected `path = "/"`. A `REGEX` value written to
match the bare query itself, such as `\?k=v`, no longer matches it, since a
`REGEX` value is matched against the whole path and query, which now read
`/?k=v` (`.*\?k=v` still matches). On a frontend whose `path` is omitted,
`$PATH[0]` and `$PATH[1]` of a `rewrite_path` read `/?k=v` instead of `?k=v`;
without a rewrite, the bytes forwarded are unchanged. Any other such path is
what is left when the HTTP/1.1 parser, with the `tolerant-http1-parser`
feature, ends an absolute-form authority at a byte above 0x9F. The parser also
ends one at a `#`, which would hand the router `#/../admin/secret.txt` for
`GET http://example.com#/../admin/secret.txt`, but that target holds a `#` and
is refused before routing, so this refusal is only a second line behind it
there. No reading applies to such a path, a frontend whose `path` is omitted
matches it, and the target would be forwarded as sent. A `CONNECT` request has
no path to look up: Sōzu refuses it before routing.

The canonical form follows RFC 3986 §6.2.2 and §5.2.4:

1. a percent-escape of an unreserved character (`A`–`Z`, `a`–`z`, `0`–`9`, `-`,
   `.`, `_`, `~`) is decoded, in either hex case, and every other escape is kept
   with its hex digits upper-cased (`%2f` becomes `%2F`). Escapes are decoded
   once: `%2561` stays `%2561`. A `%` not followed by two hex digits is kept as
   it is;
2. dot segments are removed (`%2e` is a `.`), a `..` above the root stays at
   `/`, and runs of `/` are merged.

Backends disagree on the order of the two halves of step 2 when a path holds an
empty segment before a `..`: nginx, Go's `path.Clean` and Python's
`posixpath.normpath` merge slashes first and read `/a//../admin` as `/admin`,
while a WHATWG URL parser reads it as `/a/admin`. Both orders are readings.
Some backends apply part of the canonical form only, and three more readings
stand for them: escapes decoded and nothing else (a backend that decodes and
dispatches on the decoded bytes reads `/%61dmin/../x` as `/admin/../x`, where
both canonical forms read `/x`); escapes decoded and slashes merged (`//admin/../x`
is `/admin/../x`); escapes decoded and dot segments removed with runs of `/`
kept. Five readings in all.

A backend may also decode more escapes than step 1 before it reads the
segments, and the five readings follow each of four **decodings**, each one
decoding what the one before it does and more, the check looking the path up
under each distinct form:

1. escapes of unreserved characters only: step 1 of the canonical form;
2. every escape but `%2F` and `%5C`, as Go's `ServeMux` does segment by segment
   and Apache does with `AllowEncodedSlashes NoDecode`, both by their
   documentation: `/%40admin/x` reads `/@admin/x`, and `/%C3%A1rea/x` reads
   `/área/x`;
3. `%2F` read as `/` too, as Python's `unquote` and Go's `URL.Path` do (run on
   Python 3.12 and Go 1.27), and nginx by its documentation:
   `/x%2F..%2Fadmin/secret.txt` reads `/admin/secret.txt`;
4. `%5C` and a raw `\` read as `/` too, as IIS does by its documentation:
   `/x\..\admin/secret.txt` reads `/admin/secret.txt`.

| request path             | canonical forms               | partial readings that differ        |
|--------------------------|-------------------------------|-------------------------------------|
| `/%61dmin/secret.txt`    | `/admin/secret.txt`           |                                     |
| `/%2e/admin/secret.txt`  | `/admin/secret.txt`           | `/./admin/secret.txt`               |
| `/x/../admin/secret.txt` | `/admin/secret.txt`           | `/x/../admin/secret.txt`            |
| `/a//../admin`           | `/admin` and `/a/admin`       | `/a//../admin`, `/a/../admin`       |
| `/%61dmin/../x`          | `/x`                          | `/admin/../x`                       |
| `/a%2fb`                 | `/a%2Fb`                      |                                     |
| `/%2561dmin/secret.txt`  | unchanged (decoded once)      |                                     |
| `/a/..?x=/../y`          | `/?x=/../y` (query untouched) | `/a/..?x=/../y`                     |

| request path                 | every escape but `%2F`, `%5C` | `%2F` too           | `%5C` and `\` too    |
|------------------------------|-------------------------------|---------------------|----------------------|
| `/%2Fadmin/secret.txt`       | unchanged                     | `/admin/secret.txt` | `/admin/secret.txt`  |
| `/x%2f..%2fadmin/secret.txt` | `/x%2F..%2Fadmin/secret.txt`  | `/admin/secret.txt` | `/admin/secret.txt`  |
| `/x%5C..%5Cadmin/secret.txt` | unchanged                     | unchanged           | `/admin/secret.txt`  |
| `/x\..\admin/secret.txt`     | unchanged                     | unchanged           | `/admin/secret.txt`  |
| `/%40admin/x`                | `/@admin/x`                   | `/@admin/x`         | `/@admin/x`          |
| `/files/a%2Fb.txt`           | unchanged                     | `/files/a/b.txt`    | `/files/a/b.txt`     |
| `/%252Fadmin/secret.txt`     | unchanged (decoded once)      | unchanged           | unchanged            |

Four escapes stay encoded under **every** decoding: `%00`, which a backend
refuses or reads as the end of a C string (truncation is not a reading); `%25`,
so a path is decoded exactly once (`%252F` stays `%252F`), and a backend that
decodes twice is not covered; `%3F` and `%23`, because the `?` or `#` they
encode would end the checked path where a backend reads a byte of a segment. A
few things are **opaque** to every reading: a `;` segment parameter (so `/..;/`
is not a dot segment), the case of the path, and a raw byte above 0x7F. A `#`
ends the checked path, like `?`.

A WHATWG URL parser — Node's `URL`, run on Node 26 — reads a raw `\` as `/` and
removes dot segments (`.`, `..` and `%2e` in either case) **before** anything
decodes an escape, and keeps every escape, `%2F` and `%5C` included, for
`decodeURIComponent` to decode afterwards (`%5C` then decodes to a `\` that is
not a separator). A `..` therefore takes with it, whole, a segment that
every decoding above splits in two: `/a%2Fa/..\admin/secret.txt` is
`/admin/secret.txt` to Node, while the decodings read `/a/admin/secret.txt` or
keep `..\admin` as one segment. Every reading after every decoding therefore
also runs on what such a parser leaves of the path parsed alone, a **URL
stage**, when the path holds a raw `\` or a dot segment beside an escaped `/` or
`\` (a backend that parses, decodes, then normalizes again reads
`/a%2Fa/../x%2F..%2Fadmin/secret.txt` as `/admin/secret.txt`). For any other
path the parser removes the dot segments the readings remove, and decoding an
escape that writes no separator does not change which, so the stage does not
run. A `PREFIX` or `EQUALS` value that the parser reads differently from the
readings (`path = '/a\b'`, `path = "/a/../b"`) makes the stage run for every
request its listener checks.

A backend that reads a path in another way — Tomcat's `;` path parameters, a
`%00` truncation, a second decoding, an overlong UTF-8 sequence decoded as `/`
or `.`, a case-insensitive file system, or one of the five below — can still
be reached through a frontend other than the one that protects the path it
serves.
No reading parses the path as a URL reference with an authority. A backend that
parses the target as a URL reference — Node's `new URL(target, base)`, Go's
`url.Parse`, Python's `urlsplit` — reads a path that starts with `//` as an
authority followed by a path, and Node also one that starts with `/\` or `///`.
Run on Node 26, Go 1.27 and Python 3.12, `//a/admin/secret.txt` and
`//cdn/admin/logo.png` are `/admin/secret.txt` and `/admin/logo.png` to all
three; `/\a/admin/secret.txt` and `///a/admin/secret.txt` are
`/admin/secret.txt` to Node; `//a/a//../admin/secret.txt` is
`/admin/secret.txt` to Go's `path.Clean` and Python's `posixpath.normpath`
after the parse; and `//a\a/admin/secret.txt` is `/admin/secret.txt` to
Python. Beside `/` and `/admin`, each of these is forwarded to `/`, as it was
before. A path whose segment after the two separators is
itself `..` or the protected prefix is refused anyway, because merging its
slashes enters the protected frontend: `//../admin/secret.txt`, which all three
read as `/admin/secret.txt`, is a 400, and so is `//admin/secret.txt`, which
they read as `/secret.txt` on the host `admin`. A backend that decodes the
target before it parses it reads an encoded separator as the start of an
authority: `/%2Fa/admin/secret.txt` is `/admin/secret.txt` to Node's
`new URL(decodeURIComponent(target), base)`, Go's `url.Parse` after
`url.PathUnescape` and Python's `urlsplit` after `unquote`, and
`/%5Ca/admin/secret.txt` is `/admin/secret.txt` to Node's; both are forwarded
to `/`. A decoding between two parses is the same class: `/a//..%2Fadmin/%2F..`,
parsed, normalized, decoded and parsed again, is `/admin/` (Node's `new URL`,
`path.posix.normalize`, `decodeURIComponent` and `new URL` again, run), and it
is forwarded to `/`. No decoding reads a raw `\` as a separator while it
keeps `%2F` and `%5C` encoded, and the URL stage removes dot segments before it
merges slashes. A backend that decodes every escape but `%2F` and `%5C`, reads a
raw `\` as `/`, and merges slashes before it removes dot segments reads
`/a%2Fa//..\admin` as `/admin`, and so `/a%2Fa/\../admin`, `/a%5Ca//..\admin`
and `/a%2Fa\\../admin`: each holds a raw `\`, an escaped `/` or `\`, and an
empty segment. That backend is a model, `posixpath.normpath` after that
decoding (run on Python 3.12); no server known to read it so was run. Each of
these is forwarded to `/`, as it was before, while `/a%2Fa//../admin` and
`/a%2Fa/..\admin` are refused. No decoding reads `%5C` as a separator while it
keeps `%2F` encoded: a backend that does, modelled by `posixpath.normpath` after
that decoding (run on Python 3.12; no server known to read a path so was run),
reads `/a%2Fa%5C../admin` as `/admin`, and it is forwarded to `/`. Last, every
reading of a raw `\` as `/` comes before dot segments are removed: a backend
that removes them first, modelled by `posixpath.normpath` before it reads `\` as
`/` (run on Python 3.12; no server known to read a path so was run), reads
`/a\a/../\admin` as `//admin`, `/admin` once slashes are merged, and it is
forwarded to `/`. **Keep path-scoped access control in the
backend as well**, or configure the backend to refuse those spellings, when it
may read a path differently from these rules.

`REGEX` and `REGEX_PATH` rules take part in the check as written: their pattern
is matched against each reading of the path. A `PREFIX`, `EQUALS` or
`EQUALS_PATH` value is read the way the path is, and keeps matching the bytes
received and its value in the state and on removal. An `EQUALS` or
`EQUALS_PATH` value is a whole path. A `PREFIX` value is
a byte prefix whose last segment may be cut short, so only its complete
segments, up to and including the last `/` of the value once decoded, are read
as segments, and its last segment is only decoded: `path = "/."` (every
dotfile) and `path = "/a/.."` keep their meaning, while `path = "/a/./"` reads
`/a/`, and `path = "/a%2F..%2F"` reads `/` once `%2F` is decoded. Beside an
open `path = "/"`:

| `PREFIX` value | request          | answer                                                          |
|----------------|------------------|-----------------------------------------------------------------|
| `/a/.`         | `/a/.x`, `/a/..x` | served by `/a/.`: canonical, so not checked                    |
| `/a/.`         | `/a/./x`         | 400: selects `/a/.` as received, `/` read as `/a/x`             |
| `/a/.`         | `/a/../admin/x`  | 400: selects `/a/.` as received, `/` read as `/admin/x`         |
| `/a/..`        | `/a/.x`          | served by `/`: canonical, so not checked                        |
| `/a/..`        | `/a/..x`         | served by `/a/..`: canonical, so not checked                    |
| `/a/..`        | `/a/./x`         | served by `/`: every reading selects `/` too                    |
| `/a/..`        | `/a/../admin/x`  | 400: selects `/a/..` as received, `/` read as `/admin/x`        |

A value that a reading rewrites, such as `path = "/%61dmin"`, `path = "/a//b"`,
`path = "/.%67it"`, `path = "/%40admin"`, `path = "/a%2Fb"` or `path = '/a\b'`
(a TOML literal string), is compared by its readings in the check, and while
one listener holds such a value every request on that listener runs the check,
a canonical path included, so `GET /admin/x` is refused rather than served by
the `/` frontend that `/%61dmin` was meant to shadow. In the same way
`GET /@admin/x` is refused beside `path = "/%40admin"`, and `GET /a/b/x`,
`GET /a%5Cb/x` and `GET /a%2fb/x` beside `path = "/a%2Fb"`, while
`GET /a%2Fb/x` keeps its frontend: such a value is neither bypassed through
another spelling nor failing open on the spelling a decoding backend serves.
Adding such a value logs a `warn` line saying so, with the kind and length of
the value and never the value. Write path values in canonical form, without
`\` and with no escape but `%00`, `%25`, `%3F` and `%23`, to keep that
listener on the fast path.

What a client can see change:

- On a host whose only frontend is a catch-all `path = "/"`, nothing changes:
  every reading selects the same frontend, and `//a/./b`, `/%61/x`,
  `/files/a%2Fb.txt` or `/a\b` is forwarded byte for byte, over HTTP/1.1 and
  HTTP/2 alike.
- A request whose spelling crosses from one frontend to another under any
  reading is answered 400 where it used to be served by the frontend its raw
  bytes selected, in both directions: `/%61dmin/x` and `/%61dmin/../x` beside
  an `/admin` frontend, and `/admin/../public/x`, which the `/admin` frontend
  used to serve.
- On a host without a catch-all frontend, a spelling that a frontend serves
  and one of whose readings leaves it is answered 400: with only an `/api`
  frontend, `/api/../x`, which the `/api` prefix used to serve, is a 400. A
  spelling that reaches no frontend is still a 404, even when a reading of it
  would reach one: `//api/x` is a 404, since it is never forwarded.
- An encoded or backslash separator, or the escape of a reserved or non-ASCII
  byte, whose decoded reading enters or leaves a frontend is a 400:
  `/%2Fadmin/secret.txt`, `/x%2F..%2Fadmin/secret.txt`,
  `/x%2f..%2fadmin/secret.txt`, `/%5Cadmin/secret.txt`,
  `/x%5C..%5Cadmin/secret.txt` and `/x\..\admin/secret.txt` beside `/admin`,
  `/%40admin/x` beside `/@admin`, `/%C3%A1rea/x` beside `/área`, and
  `/admin%2F..%2Fx`, which the `/admin` frontend used to serve. HTTP/2 accepts
  a raw `\` in `:path`, and checks it the same way. One that stays inside its
  frontend is forwarded byte for byte: `/api/items/a%2Fb` under an `/api`
  prefix beside `/`. `/%252Fadmin/secret.txt` is double-encoded and served by
  `/`.
- A path whose URL stage enters or leaves a frontend is a 400:
  `/a%2Fa/..\admin/secret.txt`, `/a%5Ca\..\admin/secret.txt` and
  `/a%2Fa/../x%2F..%2Fadmin/secret.txt` beside `/admin`. `/files/a\b.txt` and
  `/a%2Fb/../c` beside `/` and `/admin` are served as before.
- A path that does not start with `/`, other than an empty path, a bare query
  and `OPTIONS *`, is a 400. `GET http://example.com#/../admin/secret.txt` was
  served by a frontend whose `path` is omitted, and a 404 elsewhere; it is a 400
  too, refused before routing because its target holds a `#`, and counted in
  `http.frontend.request_target_fragment` rather than `http.path_divergence`. A
  bare query, `GET http://example.com?x`, is routed as `/?x`, so the
  `path = "/"` frontend takes it from a frontend whose `path` is omitted, and
  `options *` is routed like `OPTIONS *`.

### When declaration order decides

This section is about frontends that have the same `priority`, which is the case
of all those that set none. Between two priorities, the highest answers and
nothing below applies: see "Explicit priority".

Everything below describes the ordinary hostname-routed frontends this document
covers — those matched through the routing trie, which is the default. The two
other rule positions sit outside it entirely: a `Pre` frontend is consulted
*before* the trie and answers first whatever the rules here say, and a `Post`
frontend is consulted *after* it, answering only requests the trie matched
nothing for. How rules are ordered inside those two lists is covered in
"Rule order within `PRE` and `POST`" below.

The `path` rules of one hostname are not resolved by trie structure. They are a
flat list held at the trie leaf, in the order they were added within one
priority, and scanned once.
Whether a rule **ends** that scan decides everything, and that depends on its
`method`, which has three cases and not two: it may match the request, be
absent, or be set to something the request does not match. The third case
removes the rule from the contest altogether, whatever its `path_type`. Note
that matching is case-**sensitive**, for every method and not just the unknown
ones. RFC 9110 §9.1 makes the method token case-sensitive and the backend
receives the bytes the client sent, so Sōzu compares them verbatim: `method =
"patch"` does not match a `PATCH` request, and `method = "get"` no longer
matches a `GET` one — each lands silently in that third case. Write every
method in the exact case the client sends. So:

- **`EQUALS` / `REGEX` carrying a `method` that matches the request** — ends the
  scan on the spot, so the **first declared wins**. Nothing compares two
  patterns for specificity and `EQUALS` holds no priority over `REGEX`. The same
  early exit is why such a rule beats a `PREFIX` of any length, and any
  method-less rule, declared before or after it.
- **`EQUALS` / `REGEX` declared without a `method`** — does **not** end the
  scan. The match is only recorded, and a later match overwrites it, so here the
  **last declared wins** — the reverse of the case above. A `PREFIX` declared
  afterwards overwrites it too, but only if its prefix covers the **whole**
  request path — query string included, per the definition above. A shorter
  prefix leaves it standing, and so does the *same* prefix once the request
  carries a query string: `/abc` covers all of `GET /abc`, but not of
  `GET /abc?x=1`, so adding `?x=1` to the request can flip the winner back to
  the regex with no configuration change at all. **Since path regexes are
  anchored, that flip now needs the regex to span the query string too** — it
  is a property of the regex, not of the query string. Measured with both rules
  declared method-less: with the regex `/a.*`, `GET /abc` goes to the prefix and
  `GET /abc?x=1` flips to the regex, as it always did. With the regex `/abc`,
  which after anchoring does not match `/abc?x=1` at all, **both** requests go
  to the prefix — the prefix still matches as a prefix, it has merely lost its
  rival, so adding `?x=1` changes nothing. The regex does not simply lose here,
  it stops being a candidate: declared alone, `/abc` answers `GET /abc` and
  leaves `GET /abc?x=1` unrouted.
- **`PREFIX`** — among the rules whose `method` matches the request, the
  **longest match wins**, whatever the declaration order. The qualifier is
  load-bearing: a rule whose `method` is set but does **not** match the request
  is skipped entirely, so a longer prefix can lose to a shorter one. `/a` for
  `GET` declared alongside `/ab` for `POST` sends `GET /abc` to `/a` — the
  longer rule never competes. (Two `PREFIX` rules tie on length only by carrying
  the same prefix string and differing on `method`. If both methods match the
  request the tie goes to the **last** declared; if one of them does not match
  it is skipped, so `/ab` for `GET` then `/ab` for `POST` sends `GET /abc` to
  the **first**.)
- **regex hostname segments** — one level up in the routing trie. Two
  overlapping segments are settled by declaration order, so the **first
  declared wins** — but only among the segments that actually serve the
  request: a segment whose rules all reject this path or method hands the
  request to the next candidate instead of ending the lookup (see "Hostname
  precedence" below).

The method dependence is easiest to see side by side. On `www.example.com`, for
`GET /abc`, with a regex `/a.*` and the whole-path prefix `/abc`:

| the two rules carry | declared first | wins     |
|---------------------|----------------|----------|
| `method = "GET"`    | regex          | regex    |
| `method = "GET"`    | prefix         | regex    |
| no `method`         | regex          | **prefix** |
| no `method`         | prefix         | regex    |

So a method-less `REGEX` or `EQUALS` does **not** reliably outrank a `PREFIX`:
it loses to one declared after it that covers the whole path. Since `method` is
optional on a frontend, that is the default shape unless you set one.

The table's third row is the fragile one. It holds for `GET /abc` and inverts
for `GET /abc?x=1`, where the prefix no longer spans the request path and the
regex wins instead — the table's `/a.*` spans the query string, which is what
lets it win; a regex that does not is the case covered in the bullet above.
Read "whole path" as "the entire request-target the client sent", not as the
path you wrote in the configuration file.

Keep overlapping `REGEX`/`EQUALS` path rules mutually exclusive, or give them a
`priority`, or order them deliberately. "Most specific first" is the right
instinct only for rules that carry a matching `method`; without one, a later rule wins, so the order to
write is most specific *last*. Only `PREFIX`-against-`PREFIX` sorts itself out.
"Declared" means received by the worker: that is the order of the configuration
file within one cluster, but rules spread over several clusters arrive in the
order of their cluster ids. "Rule order within `PRE` and `POST`" below lists
what decides that order, for the trie as for those two lists.

None of that carries over to hostnames, which have a precedence order of their
own, that no `priority` changes — see the next section.

### Hostname precedence

Hostnames are resolved **most specific first**, whatever order the frontends
were declared in:

1. the **exact** name (`test4.example.com`),
2. a **regex segment** that matches it (`/test[0-9]/.example.com`), the first
   declared among those that overlap,
3. the **`*` wildcard** (`*.example.com`), which stands for exactly one
   leftmost label.

That order is a search, not a filter. A candidate whose path and method rules
serve nothing for this request hands it to the next candidate, so splitting one
host's paths across an exact frontend and a regex family routes every path:
`test4.example.com/only-for-test4` reaches the exact frontend, and
`test4.example.com/anything-else` reaches the regex family that also claims the
host. The same fall-through applies between two overlapping regex segments, so
a first-declared segment carrying only `method = "POST"` no longer 404s a `GET`
that a later segment would serve.

Declaration order therefore changes nothing outside step 2, and reordering two
overlapping regex segments is the only reordering of hostnames that changes an
answer. A `priority` changes nothing in this search: it ranks the rules of one
hostname.
Keeping hostname patterns mutually exclusive is still the clearest
configuration, but overlap is now resolved by a stated rule rather than by the
shape of the trie. (Before the fix, an exact name added *after* a regex segment
that matched it attached its rule to that segment instead of getting its own
node, and the whole regex family served it — sozu#1351.)

A host whose leftmost label is empty — `.secret.example.com`, `..example.com`,
or `.` alone — reaches no trie frontend at all: not an exact name, not a regex
segment, not a `*`. The lookup goes on to the `POST` rules, so such a request
gets a 404 unless a `PRE` or `POST` rule answers it. `PRE` and `POST` rules
never let `*` stand for an empty label either, but a regex segment there is
part of one whole-host pattern and takes whatever its expression accepts: on
`PRE` or `POST`, `/[a-z]*/.example.com` still matches `.example.com`. (Before
the fix, the trie dropped the leading dot and took `secret` for the leftmost
label, but only in its regex segments and its `*`, never in its exact names:
`*.example.com`, or a regex segment such as `/[a-z]+/.example.com`, answered
`.secret.example.com` with `secret` as its label, and as `$HOST[1]` in a
`rewrite_host`, even where an exact frontend `secret.example.com` carried
`required_auth`; and a `TREE` frontend on `*` answered a host made of a dot and
at most one label, `.` or `.localhost`.) Only the leftmost label is concerned.
An empty label further right is still no label for `*`, so `a..example.com`
misses `*.example.com`, but a `TREE` regex segment that accepts the empty
string still takes it: `a./[a-z]*/.example.com` matches `a..example.com`. One
trailing dot of a fully qualified name is not an empty label: it names the same host as the name without it (see "Hostname case"). The TCP SNI routes of [SNI matching](#sni-matching) use the same
lookup, so a ClientHello whose SNI has an empty leftmost label, such as
`.x.example.com`, now counts as `tcp.sni_preread.rejected.sni_unmatched`; a
bare `.` is stripped as a trailing dot, leaves an empty name and counts as
`tcp.sni_preread.rejected.no_sni`, as before. On an HTTPS listener with the
default `strict_sni_binding = true` such a request was already refused with a
421: a `*.` certificate name never covers an empty label, and rustls does not
accept a server name that starts with a dot.

### Catch-all hostname

A frontend can answer every request that no other frontend claimed, whatever
its `Host:` — an IP literal such as `127.0.0.1` or `10.0.0.7`, a single-label
name such as `localhost`, or any fully qualified name. Declare `hostname = "*"`
with `position = "POST"`:

```toml
[clusters.fallback]
protocol = "http"
frontends = [
  # every request the other frontends did not match
  { address = "0.0.0.0:8080", hostname = "*", position = "POST" },
]
backends = [
  { address = "127.0.0.1:1026" }
]
```

`position` chooses where the rule is evaluated. `TREE`, the default, places the
frontend in the routing trie with every other hostname. `PRE` rules are tried
one by one before the trie, and `POST` rules are tried one by one after it, so a
`POST` rule only answers requests that no `PRE` rule and no trie frontend
matched. The value is an enum spelled in upper case: `"PRE"`, `"POST"` or
`"TREE"`. Any other spelling, `"Post"` included, fails the configuration load
with ``unknown variant `Post`, expected one of `PRE`, `POST`, `TREE` ``.

A frontend that sets no `position` is a `TREE` rule: in the configuration file
and in the upgrade payload an absent `position` reads as `TREE`, and a
saved-state record without it is refused.
`a_frontend_without_position_is_a_tree_rule_and_an_explicit_one_is_kept`,
`a_missing_position_reads_as_tree_or_is_refused_and_an_explicit_pre_is_kept`
and `test_a_frontend_without_position_keeps_path_scoped_auth_and_deny` pin it.
Up to and including 2.3.8 the configuration file made it a `PRE` rule instead
(`CHANGELOG.md` has the consequences). A running Sōzu keeps such a rule through
a reload (which does not move a frontend to another position, see below), `sozu upgrade`,
and `sozu state save` and `sozu state load`, which write and restore the
position. Until then each reload says that it skips this frontend, and applies none
of its other changes. Stop Sōzu and start it again to apply the default: the configuration
file is loaded before `saved_state`, whose copy of the same frontend is then
skipped. A configuration that relied on the implicit `PRE` must now say
`position = "PRE"`, or `"POST"` for a bare `*` catch-all (below); a hostname
the routing trie refuses, such as `.example.com`, is now skipped at load with
`Skipping invalid config entry` at `warn`.

A bare `*` means something different in each place. On `PRE` or `POST` it is the
catch-all: it matches every host. On the trie it is the single-label wildcard of
"Hostname precedence" above, so a `TREE` frontend on `*` answers `localhost`
but neither `127.0.0.1` nor `www.example.com`. Declare the catch-all on `POST`
rather than `PRE`, which would answer every request before the trie is
consulted. `a_bare_star_hostname_is_a_catch_all_on_post_and_one_label_on_the_trie`
and `a_catch_all_post_frontend_loads_from_toml_and_rejects_a_mixed_case_position`
pin this behaviour.

The `sozu frontend http add` and `sozu frontend https add` commands always
create a `TREE` rule and take no position argument, so a catch-all frontend can
only be declared in the configuration file. `sozu frontend http replace` and
`sozu frontend https replace` change one that exists, with `--position post` (see
"Replacing a frontend" below).

`sozu frontend http remove` and `sozu frontend https remove` take no position
argument either, and need none: they name a frontend by its address, hostname,
path, method, header predicates and cluster, and the main process sends the
workers the position of the frontend it holds under that name
(`ConfigState::align_frontend_removal`). A `PRE` or `POST` frontend is removed
from every running worker as a `TREE` one is. A removal sent over the command
socket with a `position` of its own, or read by `sozu state load` from a
file, has it replaced the same way.

### Rule order within `PRE` and `POST`

In this section too, the order counts between rules of the same `priority` only:
a `PRE` or `POST` rule of a higher priority is read first, whatever its hostname
and whenever it was added (see "Explicit priority" below).

The three positions are consulted in a fixed order: every `PRE` rule, then the
routing trie, then every `POST` rule. Inside the trie, hostname specificity
comes first and does not depend on the order of the frontends, except between
two regex segments that overlap, which are tried in the order they were
declared (see "Regex hostname segments"). The path rules of one hostname do: a
worker appends them to that hostname's list in the order they reach it
(`Router::add_tree_rule`), and a method-less `EQUALS`, `REGEX` or `REGEX_PATH`
rule loses to a later match, as described in "When declaration order decides"
above. `PRE` and `POST` are plain lists, one of each per listener, scanned from
the start, and the **first** rule whose hostname, path and method all match
answers the request (`Router::lookup`), whatever hostname it was declared on: a
protected `PRE` rule on `app.example.com` only protects it if it has a higher
`priority` than an open `PRE` rule on `*.example.com`, a regex hostname or `*`
that also matches, or the same one and comes before it. A worker puts each new
rule after those of its priority and ignores a second rule on the same hostname,
path and method (`Router::add_pre_rule`, `Router::add_post_rule`). The two spellings of a
hostname, `x.example.net` and `x.example.net.`, are two rules there, and the
one declared with the dot is passed over for a request that a rule of the same
priority declared without it also matches in the same list, even when it comes
first; see "A frontend
declared in both spellings still loads" under "Hostname case" below.

What decides that order, for the path rules of one trie hostname, for two regex
segments that overlap, and for a `PRE` or `POST` list, is when each rule reached
the worker, and that is not always the order of the configuration file:

- **A reload keeps the order of existing frontends.** Reordering frontends in the
  file changes nothing on a reload. A frontend whose settings or cluster changed
  is replaced and keeps its place; one whose `priority` changed goes after those of
  its new priority; one whose `position` changed is left as it is (see
  [Frontends on a reload](#frontends-on-a-reload)). A frontend deleted from the
  file is not removed.
- **Clusters start in cluster id order.** When Sōzu starts from its
  configuration file, and for the frontends a `sozu reload` adds, the main
  process sends the clusters sorted by cluster id, and the frontends of each
  cluster in the order of its `frontends` list. Rules declared in two clusters
  therefore arrive in the order of their cluster ids, not in the order the
  clusters appear in the file. When the rules route to different backends, and
  so cannot share a cluster, set a `priority`, or choose the cluster ids: they
  sort bytewise, so digits come before uppercase letters, uppercase before
  lowercase, and `10-x` before `9-x`. A protected `PRE` rule for `/admin` on
  `app.example.com` in cluster `web` and an open `PRE` catch-all on
  `*.example.com` in cluster `static` arrive catch-all first, because `s` sorts
  before `w`; naming the clusters `10-web` and `20-static` puts the protected
  rule first. Earlier releases sent the clusters in an order that could change
  from one start of the same file to the next (reproduced with the replay
  script: built from the code before this change, between 2 and 9 of 12
  starts of one file answered a protected `/admin` without credentials, over
  five runs; no test in this change starts an earlier release).
- **The frontends that several clusters share start last.** The `[[frontends]]` of the
  top level arrive after those of every cluster, in the order of the file, whatever
  clusters they name. To put one that protects a path before an open rule of a cluster,
  give it a `priority`.
- **A new worker gets the rules in the order they were added.** A worker that
  starts, restarts or is upgraded receives the state of the main process
  (`ConfigState::produce_initial_state`): the `PRE` rules of each address in
  the order they were added, whatever their hostname, then the trie rules
  hostname by hostname, each hostname's in the order they were added, then the
  `POST` rules of each address in the order they were added. The main process
  numbers every frontend when it is added, so the next worker gets them in the
  order the running ones did. Removing a frontend and adding it again moves it
  after the others of its priority, on the running workers and on the next one
  alike. Replacing it does not, unless its priority changes. The trie
  hostnames follow their key order, except those with a regex label: the next
  worker creates their regex segments in the order the running ones did, which
  is the order each segment entered the trie. A segment, such as `/app[0-9]+/`
  under `example.com`, enters the trie with the first rule of a hostname that
  crosses it (`/app[0-9]+/.example.com`, or `foo./app[0-9]+/.example.com`)
  while no other rule of that address does, and leaves it with the last such
  rule; in between it keeps its place, whichever of its rules are removed, and
  one that left and comes back is created last. With a protected `/admin` rule
  on `/app[0-9]+/.example.com` added before an open `REGEX /.*` on
  `/[a-z0-9]+/.example.com`, the running workers and the next one alike send
  `app1.example.com/admin` to the protected rule. The spellings of one hostname
  count as one trie hostname, as they do for the router (`bücher.test`,
  `BÜCHER.test` and `xn--bcher-kva.test`); a regex label is kept as written, as
  the router keeps it. The main process and each
  worker record a regex segment under its hostname from its regex label to the
  end, so a hostname takes a number of bytes quadratic in its regex labels: one
  at the 4,096-byte bound the main process checks, holding 1,365 empty regex
  labels (`//`), takes 2,815,995 bytes of keys in the main process and in each
  worker, as many again once a removal has counted the rules crossing its
  segments, and 2,822,821 bytes in the `sozu upgrade` payload
  (`the_regex_segments_of_the_longest_hostname_hold_a_quadratic_number_of_bytes`,
  `crates/command/src/state.rs`). `sozu state save` writes the frontends in that
  order. `sozu state load` is not a replay of the
  main process's state: it applies the requests of the file in the order the
  file lists them, to the main process and to every worker, as if they were
  added in that order.
- **A listener added back gets the rules in the order they were added.**
  Removing the last listener on an address keeps its frontends, and adding a
  listener for that protocol and address again replays them into the new
  listener (see "Removing the last listener on an address" in the listener
  section). Each worker replays them from its own state, in the order described
  in the previous point. Earlier releases replayed them sorted by address,
  hostname, path and method, so `sozu listener http remove` then `add` on the
  same address could hand the open rule of a hostname, or of a `PRE` list,
  first.
- **A state from an earlier release has no order.** Earlier releases kept the
  frontends sorted by address, hostname, path and method and replayed them in
  that order. A main process that inherits such a state, through the
  `sozu upgrade` that installs this release, numbers none of those frontends:
  it replays the `PRE` list, the rules of each trie hostname and the `POST` list
  in that sorted order, ahead of the frontends added since. The workers that
  `sozu upgrade` builds get that order, which is the order a restarted worker
  of the earlier release got, not necessarily the order its running workers
  had. Its regex segments have no order either: they are created in the
  sorted order of the first hostname crossing each, which is where that
  release's replay created them. The first add, removal or replacement of a rule
  with a regex label numbers them all in that order, ahead of every segment created
  since, so a hostname that later joins or leaves one of them leaves it in
  place, as the running workers' trie does. Where a
  list, a hostname or two overlapping regex hostnames depend on their order,
  either stop and start Sōzu from its configuration file, which numbers the
  file's frontends in cluster id order and file order, or remove every rule of
  that list or of those hostnames and add them again in the intended order. A
  frontend added outside the configuration file has no other record of its
  order. A `sozu state load` of a file an earlier release saved numbers its
  frontends in the sorted order that file lists them.
- **A removal that fails leaves the frontend in its place.** When every worker
  refuses the removal of a frontend, or none answers it within
  `worker_timeout`, the main process puts the frontend back in its state where
  it was, ahead of the rules added after it. A worker that refuses the removal
  does the same. It refuses it when its router does not hold the rule. A rule
  whose listener was removed is not such a case: it waits for the listener to
  come back, and its removal is accepted. Two workers do not put the rule back
  in its place: one that started between the removal and its failure, without
  the rule, and one that only did the removal once its time was over. Each then
  gets the rule last, and keeps it there until it is replaced.

Keep overlapping `PRE` rules, and overlapping `POST` rules, mutually exclusive, or
give them a `priority`, rather than relying on their order.

### Explicit priority

`priority` on an `http` or `https` frontend says which frontend answers when
several of them match one request
([#1963](https://github.com/sozu-proxy/sozu/issues/1963)). The highest value
answers. It is a signed 32-bit integer. A frontend without the key has the
priority 0, so a negative value ranks after the frontends that set none, and
`priority = 0` is the same as no key. A `tcp` or `udp` frontend that sets it is
refused when the file is loaded.

The usual reason is a protected path beside an open pattern:

```toml
[[clusters.admin.frontends]]
address       = "0.0.0.0:80"
hostname      = "app.example.com"
path          = "/admin"
required_auth = true
priority      = 10

[[clusters.web.frontends]]
address   = "0.0.0.0:80"
hostname  = "app.example.com"
path      = "/.*"
path_type = "REGEX"
```

Without the priority, `GET /admin/users` goes to `web`, whichever of the two was
declared first: the regex matches the whole path and the prefix only a part of
it. With it, `admin` answers every path that starts with `/admin`, and `web` the
others.

**It ranks the rules of one list.** A list is all the `PRE` rules of a listener,
all its `POST` rules, or the `TREE` rules of one hostname:

- In `PRE` and `POST` it ranks rules of different hostnames, regexes and `*`
  included. In `TREE` it ranks the rules of one hostname only: the exact name,
  the regex segments and the `*` wildcard are still tried in the order of
  "Hostname precedence", whatever their priorities, and so are two regex
  segments that overlap.
- It never crosses the positions. A `TREE` frontend of priority 1000 does not
  answer a request that a `PRE` frontend of priority -1000 matches.
- When no rule of the highest priority matches the request, those of the next
  priority are read, then the next hostname candidate or the next position.

**It comes before everything else in that list:** header predicates, a `method`
that matches, `EQUALS`, `REGEX` or `PREFIX`, the length of a prefix, the
spelling of the hostname (`x.test` or `x.test.`), and the order in which the
frontends reached the worker. Between frontends of one priority, all the rules
described in the other sections apply unchanged, so a configuration without
`priority` is routed as before. The check of "Non-canonical request paths" reads
the priorities too.

Four frontends of one hostname and path that each test another header have no
other way to be ranked. Here a request that carries several of these headers
reaches the first of `a`, `b`, `c` and `d` that it satisfies, whatever the order
in which they were added:

```toml
[[clusters.a.frontends]]
address  = "0.0.0.0:80"
hostname = "api.example.com"
priority = 40
header_predicates = [ { name = "X-A", match = "present" } ]

[[clusters.b.frontends]]
address  = "0.0.0.0:80"
hostname = "api.example.com"
priority = 30
header_predicates = [ { name = "X-B", match = "present" } ]

[[clusters.c.frontends]]
address  = "0.0.0.0:80"
hostname = "api.example.com"
priority = 20
header_predicates = [ { name = "X-C", match = "present" } ]

[[clusters.d.frontends]]
address  = "0.0.0.0:80"
hostname = "api.example.com"
priority = 10
header_predicates = [ { name = "X-D", match = "present" } ]
```

Leave room between the values, so that a later frontend fits between two of them.

On the command line, `sozu frontend http add` and `sozu frontend https add` take
`--priority <n>`, a negative value included (`--priority -5`), and
`sozu frontend list` shows the priority of each frontend.

> **Warning: raise the frontend that protects, never the open one.** A frontend
> that asks for credentials, denies or answers is skipped as soon as an open
> frontend of a higher priority matches the request, however broad that one is.
> The two spellings of a hostname make no exception: an open frontend declared
> as `x.test.` with a higher priority than the protected `x.test` answers both
> `Host: x.test.` and `Host: x.test`, and the protection is gone for both.

**Changing a priority.** Replace the frontend, with `sozu frontend http replace` or
`sozu frontend https replace`, or change the priority in the file and run
`sozu reload`. The frontend answers its requests all along, and goes after those of
its new priority. **Give every option of the frontend again, `--required-auth`
included: a replacement without it opens the frontend.** See
[Replacing a frontend](#replacing-a-frontend).

The priority is not part of what names a frontend, next to its address, hostname,
path, method and header predicates. So an add that only differs by its priority is
refused, as the frontend is already there, and `sozu frontend http remove` and
`sozu frontend https remove` take no priority. Do not remove a frontend to add it with
another priority: in between, **the next matching frontend answers its requests**, an
open one included.

**Mixed versions.** A frontend whose priority is not 0 is sent to the workers as
`AddHttpFrontendWithPriority` or `AddHttpsFrontendWithPriority`, whatever else it
carries (header predicates or a `redirect` policy, for example), except one whose
`redirect` is `see_other` or `temporary_redirect`: it keeps the order of these
policies, which carries the priority too. The others keep their orders. **Upgrade the main process and every worker before you set a
priority:**

- A worker that predates the key cannot read these orders and never answers
  them. The command fails once `worker_timeout` has passed (10 seconds by
  default, and up to ten times that for a reload or a `sozu state load`).
- When no worker accepted the frontend, the main process forgets it. When another
  one did, the main process keeps it: the older worker runs without it, and **may
  serve its path through a broader open frontend**.

**Downgrade.** First make the rules safe without priorities: in the example above,
`/admin` without its priority is answered by the open regex of `web`, so narrow that
regex, or move the protected frontend to `PRE`. Then remove every frontend that has a
priority, add it again without one if you still need it, and save the state again
(`sozu state save --file <path>`). An older version does not read a priority:

- `sozu state load`, and the load of `saved_state` at startup, stop at the first
  frontend that has a priority. What follows it in the file is lost: the other
  HTTP frontends, the certificates, the HTTPS, TCP and UDP frontends, and the
  backends.
- An older version refuses a configuration file that sets a `priority`: remove the
  key from the file too.
- `sozu upgrade` to 2.3.8 is refused, with or without priorities: stop Sōzu and start
  the older version (see
  [Hot upgrade protocols and compatibility](how_to_use.md#hot-upgrade-protocols-and-compatibility)).

`a_priority_beats_the_order_of_addition`,
`a_priority_beats_predicates_a_longer_prefix_and_an_exact_method`,
`a_priority_beats_the_spelling_of_the_hostname`,
`a_negative_priority_loses_to_a_frontend_without_one`,
`priorities_rank_rules_whose_predicates_hold_together`,
`a_priority_ranks_the_hostnames_of_pre_and_post`,
`a_priority_does_not_cross_positions_nor_the_hostnames_of_the_trie`,
`rules_of_one_priority_keep_their_historical_precedence` and
`the_divergence_check_selects_by_priority` in `crates/proto/src/router/mod.rs`, and
`a_worker_that_predates_priority_cannot_decode_a_frontend_that_has_one` in
`crates/command/src/request.rs`, pin this behaviour.

### Replacing a frontend

`sozu frontend http replace` and `sozu frontend https replace` change an `http` or
`https` frontend with one order
([#2181](https://github.com/sozu-proxy/sozu/issues/2181)). A worker applies it
between two requests: each request gets the old rule or the new one, and none falls
through to the next matching frontend. A removal followed by an add leaves that gap.

```bash
sozu --config /etc/sozu/config.toml frontend http replace --address 0.0.0.0:80 --hostname app.example.com --path-prefix /admin --required-auth --priority 20 id admin
```

> **Warning: a replacement is whole.** It takes every option of `add`, and an option
> that is left out returns to its default. **Without `--required-auth`, a protected
> frontend becomes open**, even when the order was only meant to change a priority or
> a tag. The same goes for `--redirect`, `--header`, `--tags`, `--priority` and the
> others. Read the frontend first with `sozu --json frontend list`, and give all its
> options again: the table that `sozu frontend list` draws does not show
> `required_auth`, the redirect, the rewrites, the headers nor HSTS.

**What names the frontend:** its address, hostname, path, method and header
predicates. The hostname is compared as it is written: `App.example.com` does not
name a frontend added as `app.example.com`. The order of the predicates and the case
of their names do not count. A frontend that does not exist is refused, never
created. To change one of these attributes, add the new frontend, then remove the
old one.

**Its position does not change.** An order that names another position than the one
the frontend holds is refused, and the error says which one that is. The command
names `TREE` unless it has `--position pre`, `--position tree` or `--position post`:
give the option for a `PRE` or a `POST` frontend. To move a frontend to another
position, remove it and add it there.

**Another cluster.** The cluster after `id` is the one the frontend routes to from
now on, and `deny` leaves it without a cluster. If the frontend belongs to another
cluster, the order is refused unless `--current-cluster` names that one, so that an
order given late does not take the route of a cluster that acquired it since:

```bash
sozu --config /etc/sozu/config.toml frontend http replace --address 0.0.0.0:80 --hostname app.example.com --path-prefix /admin --required-auth --current-cluster admin id admin-v2
```

`--current-cluster ""` stands for a frontend without a cluster. The option is ignored
when the frontend already routes to the cluster after `id`, so the same command can
be given twice. Sōzu does not check that the new cluster exists, as for an add: add it
and its backends first.

**Its place.** With the same priority, the frontend keeps its place among the
frontends of that priority. With another one, it goes after those of its new priority:
it answers after them in `PRE` and `POST`, but in `TREE` the last to arrive can be the
one that answers (see "Equal priorities" in
[Frontends on a reload](#frontends-on-a-reload)). The next worker gets the same order.
A regex segment of its hostname keeps its place in both cases (see "Rule order within
`PRE` and `POST`").

**What is open stays open.** The next request of an open connection, or the next
HTTP/2 stream, gets the new rule. A request already routed ends under the old one, on
its old backend: an HTTP/2 stream, a long response, and a WebSocket tunnel for as long
as it lasts. **A replacement that adds `required_auth` does not end them.**
`sozu cluster close-sessions --id <cluster>` closes the sessions of a cluster: a
WebSocket tunnel at once, and an HTTP session once its requests in flight have ended.
Each worker applies the order when it reads it, so two workers can answer differently
for a moment.

**HSTS.** An HTTPS frontend replaced without an `--hsts-*` option takes the default of
its listener again, and follows its later changes. A plain HTTP one with such an option
is refused.

**When a worker fails.** The command fails, and tells how many workers did not answer
in time.

- When no worker accepts the replacement, the main process takes the old frontend back,
  at its place.
- When at least one accepts it, the main process keeps the new frontend, and the
  workers that refused it or did not answer keep the old one: **a replacement that
  tightens the access is then not in force on them.** The same command, given again,
  reaches them too. If the priority changed, the frontend goes last of its new
  priority there at that moment, maybe behind frontends that it precedes elsewhere. A
  worker that missed a replacement can also refuse the next one, because it still
  has the old cluster. Restarting that worker (`sozu upgrade --worker <id>`) gives it the
  frontends of the main process, in their order.

**Mixed versions. Upgrade the main process and every worker before the first
replacement.** The orders are `ReplaceHttpFrontend` and `ReplaceHttpsFrontend`. A
worker that predates them cannot read them and never answers: it keeps the old
frontend, so a replacement that adds `required_auth` leaves the frontend open on that
worker, and the command fails once `worker_timeout` has passed (10 seconds by
default). Sōzu does not fall back on a removal and an add. A saved state never holds
these orders: it holds the frontends as they are, as adds.

A client that follows the events receives `FRONTEND_REPLACED`. The `sozu events` of
2.3.8 and earlier prints an event that it does not know as `backend down`: see
[`observability.md`](observability.md#replaced-frontends).

`a_replacement_takes_the_content_of_a_frontend_that_exists_whole`,
`a_replacement_moves_a_route_only_from_the_cluster_that_it_names`,
`a_replacement_on_another_position_is_refused_and_names_the_held_one` and
`a_replacement_gives_a_new_place_only_with_a_new_priority` in
`crates/command/src/state.rs`, `a_replaced_rule_keeps_its_place` and
`replacing_the_only_rule_of_a_regex_segment_keeps_the_segment` in
`crates/proto/src/router/mod.rs`, `a_replacement_that_no_worker_took_is_undone` in
`crates/bin/src/command/rollback.rs`, and
`a_replacement_has_verbs_that_older_workers_cannot_decode` in
`crates/command/src/request.rs`, pin this behaviour, and so do the tests of
`crates/testing/e2e/src/tests/frontend_replacement_tests.rs` on running workers.

### Sharing the requests of a frontend between clusters

A frontend can send a share of its requests to each of several clusters
([#2009](https://github.com/sozu-proxy/sozu/issues/2009)), for a progressive rollout for
example. It is written at the top level of the file, outside of any cluster, and
`weighted_clusters` names its clusters with a weight each:

```toml
[clusters.blue]
protocol = "http"
frontends = []
backends = [{ address = "10.0.0.1:8080" }]

[clusters.green]
protocol = "http"
frontends = []
backends = [{ address = "10.0.0.2:8080" }]

[[frontends]]
address = "0.0.0.0:80"
hostname = "app.example.com"
weighted_clusters = [
    { cluster_id = "blue", weight = 95 },
    { cluster_id = "green", weight = 5 },
]
```

```bash
sozu --config /etc/sozu/config.toml frontend http add --address 0.0.0.0:80 --hostname app.example.com weighted blue=95 green=5
```

The share of a cluster is its weight over the sum of the weights: here 95 requests in 100
go to `blue`. A weight is a whole number from 0 to 4294967295, and the sum does not have to
be 100.

**One draw per request.** A worker draws a cluster for each request, at random, once the
frontend is chosen. Two requests of one connection, or two HTTP/2 streams, can go to
different clusters, and so can two requests of one client: nothing ties a client to a
cluster. Over few requests, the shares that you measure differ from the weights.

**Then it is a request of that cluster.** Everything of the cluster applies as on its
own frontends: its load balancing, health checks, `max_connections_per_ip`,
`https_redirect`, `authorized_hashes`, `answers` and metrics. The access log names the
cluster drawn. What belongs to the frontend applies whatever the draw: `required_auth`, the
rewrites, the headers, the tags, HSTS. With `required_auth`, give the same
`authorized_hashes` to each cluster, or a client passes on some requests only.

- **A retry stays in the cluster drawn.** So does its share: when no backend of the
  cluster is available, its requests are answered 503, and the other clusters do not get
  them. To take a cluster out, change its weight.
- **Each cluster compares its own backends only.** The draw reads the weights of the
  frontend and no `load_metric`. So a cluster whose backends are slow, or fail, keeps its share,
  also with `REQUEST_LATENCY`, which then sends this share to those of its backends that
  answer best.
- **Sticky sessions are kept inside a cluster only.** The cookie chooses a backend of the
  cluster drawn, never the cluster. When a client goes from one cluster to another, a cookie
  that names no backend there is replaced, as for any unknown cookie: with `sticky_session`
  on several clusters, a client can lose its backend at each change.
- **NTLM and Negotiate do not suit such a frontend.** They authenticate a connection to a
  backend, over several requests, and each of these requests can go to another cluster.
- **`redirect` is `forward`,** or is left out. To redirect a part of the traffic, use another
  frontend.

**A weight of 0 gets no request,** and keeps the cluster in the list. The list is refused,
by the configuration file, the command line, the main process and the workers, when:

- every weight is 0;
- it names a cluster twice, or gives an empty name;
- the frontend also has a `cluster_id`, or a `redirect` other than `forward`.

**In the configuration file,** a `[[frontends]]` entry takes the options of an HTTP or HTTPS
frontend of a cluster, and `weighted_clusters`, which it must have. Every cluster that it names is an
`http` cluster of the file. The file is refused when a cluster declares a frontend with
`weighted_clusters`, whatever its protocol: several clusters never share a `tcp` or `udp`
frontend. The `[[frontends]]` come after the clusters and their own frontends, which matters
for two frontends of [one route](#entries-that-sōzu-leaves-out) and for the [order of the
rules](#rule-order-within-pre-and-post).

By a command, a cluster that does not exist is accepted, as for any frontend, and its share is
answered 503 until it is added, or 401 with `required_auth`, since it has no
`authorized_hashes`.

**Changing the weights.** Replace the frontend, with all its options (see [Replacing a
frontend](#replacing-a-frontend)), or change the file and run `sozu reload`. No connection
is closed, and the next requests follow the new weights:

```bash
sozu --config /etc/sozu/config.toml frontend http replace --address 0.0.0.0:80 --hostname app.example.com weighted blue=50 green=50
sozu --config /etc/sozu/config.toml frontend http replace --address 0.0.0.0:80 --hostname app.example.com id green
```

The frontend belongs to each of its clusters. `sozu frontend list` and `sozu cluster list`
show it for each of them. An order that names it by its cluster, such as `--current-cluster` or `sozu
frontend http remove … id <cluster>`, can name any of them, and a removal takes the whole
frontend.

**Removing a cluster is refused while a frontend shares its requests with it,** a weight of
0 included, and the error says how many do. Its removal would take their route from the
other clusters. Replace these frontends first.

**When an order fails.** If no worker takes the replacement or the removal of such a frontend, it
comes back with all its clusters, even if one of them was removed in the meantime. The share
of that one is then answered as that of any cluster that does not exist.

**Metrics.** `frontend_matching_time` is not recorded for these frontends: it belongs to the
cluster of a route, and theirs is drawn after the match. Each step of a rollout leaves its
weights in the audit trail (`weighted_clusters=blue:50;green:50`, see
[`observability.md`](observability.md)).

**Mixed versions. Upgrade the main process and every worker before the first one.** The orders
are `AddHttpFrontendWithWeightedClusters`, `ReplaceHttpFrontendWithWeightedClusters` and
their HTTPS twins, whatever else the frontend has. A worker that predates them cannot read them:
the command fails once `worker_timeout` has passed, and that worker keeps what it had. Read as an
ordinary one, the frontend would have no cluster there, and answer 401. Before a downgrade,
give each of these frontends one cluster, then save the state again (`sozu state save
--file <path>`): an older version stops loading a saved state at the first of them. It does
not know the `[[frontends]]` of the file, and starts without them.

`crates/command/tests/weighted_clusters.rs`, the tests of
`crates/proto/src/router/weighted.rs`,
`a_request_is_of_the_cluster_that_it_draws` and `a_retry_stays_on_the_drawn_cluster` in
`crates/proto/src/protocol/mux/router.rs`, and
`a_worker_keeps_a_cluster_that_shares_requests` in `crates/proto/src/server.rs`, pin this
behaviour, and so do the tests of
`crates/testing/e2e/src/tests/weighted_clusters_tests.rs` on running workers.

### Hostname case

A `hostname` is matched **case-insensitively**, per RFC 9110 §4.2.3. The route
table stores every configured hostname ASCII-lowercased, and the incoming
`Host:` header / HTTP/2 `:authority` is normalised the same way before the
lookup, so all of these reach the same frontend:

```
hostname = "case.example.com"

Host: case.example.com        -> routed
Host: CASE.EXAMPLE.COM        -> routed
Host: CaSe.ExAmPlE.cOm        -> routed
Host: CASE.EXAMPLE.COM:80     -> routed (the port is stripped first)
Host: case.example.com.       -> routed (the absolute form, see below)
Host: other.example.com       -> 404, as before
```

Writing the frontend itself in uppercase changes nothing — `hostname =
"CASE.EXAMPLE.COM"` is stored as `case.example.com` and answers the same five
routed requests. There is no configuration that makes hostname matching
case-*sensitive*.

Normalisation happens to the key *before* the precedence search above runs, so
the two compose in one direction only: case never decides which candidate wins.
`CASE.EXAMPLE.COM` picks the same exact / regex-segment / wildcard tier that
`case.example.com` picks, and reordering frontends still changes nothing
outside overlapping regex segments.

Consequences worth knowing:

- **A regex hostname segment is matched against the normalised host.** An
  uppercase literal inside one — `/API[0-9]/.example.com` — therefore matches
  `api7.example.com` as well as `API7.example.com`. Do not use a character
  class to distinguish case in a hostname segment; it cannot work, and a
  `Tree`-position frontend has always had its whole pattern lowercased at
  insert time anyway.
- **`$HOST[n]` captures carry the normalised host**, so a `rewrite_host`
  template emits lowercase regardless of what the client typed.
- **The value the client sent is not lost.** The normalisation happens inside
  the route lookup and nowhere else: the parsed authority every other consumer
  reads — the access log, the `X-Forwarded-Host` header a `rewrite_host`
  frontend injects, the redirect `Location:` — is untouched. The observable
  case is the builtin 404 answer, whose `route` field echoes the client's
  spelling (`GET OTHER.EXAMPLE.COM/`, not the lowercased key), because that is
  the diagnostic you need when a route misses.
- **One trailing dot names the same host.** `Host: case.example.com.` is the
  absolute form of the same name (RFC 1034 §3.1) and reaches the frontend
  declared as `case.example.com`, with that frontend's Basic auth, `redirect`
  policy and headers; a frontend declared as `case.example.com.` answers
  `case.example.com` as well. Routing removes exactly one dot that follows a
  label, from the request host and from every frontend hostname, at every
  `position`, so `*.example.com` and `/[a-z]+/.example.com` answer
  `foo.example.com.` too, and `*.` is the one-label wildcard `*`, not a
  catch-all. A frontend hostname ending in `。` (U+3002), `．` (U+FF0E) or
  `｡` (U+FF61), which IDNA maps to a dot, is the absolute form too, at every
  `position`
  (`a_trailing_unicode_full_stop_is_the_absolute_form_at_every_position` in
  `crates/proto/src/router/mod.rs`). Two dots (`case.example.com..`, or a Unicode full
  stop followed by a dot) and an empty inner label (`case..example.com`) are
  not the absolute form: they still match no frontend of that name and reach
  only a catch-all. A hostname regex still
  cannot end in a dot, and a `PRE` or `POST` hostname regex is compared with
  the host without its dot, so a regex written to match only a host ending in
  a dot, such as `/.+\./`, no longer matches any request. The `Host` forwarded
  to the backend keeps the client's dot, and so does a redirect `Location`
  built from the request's authority (`build_redirect_location` in
  `crates/proto/src/protocol/mux/router.rs`); a `rewrite_host` built from `$HOST[n]`
  does not carry it, because a capture, like the case, comes from the routing
  key. The TLS side already
  treated both spellings as one host (`crates/proto/src/https.rs`'s post-handshake SNI,
  `authority_matched_cert_name` in `crates/proto/src/protocol/mux/router.rs` and
  `crates/proto/src/protocol/tcp_preread/mod.rs`'s `normalize_sni`). Up to and
  including 2.3.8 routing did not: the dotted host missed the frontend and
  fell through to a `POST` catch-all or a hostname regex admitting the dot,
  which skipped the frontend's auth and deny policy. The path divergence
  check ("Non-canonical request paths") reads the host the same way, under
  every reading: `Host: admin.example.com.` with `/x/../admin/secret.txt`,
  beside an open `/` and a protected `/admin` on `admin.example.com`, is
  compared against those two frontends and refused
  (`an_absolute_form_host_is_checked_against_its_own_frontends` in
  `crates/proto/src/router/canonical_path.rs`).
- **A frontend declared in both spellings still loads.** Two frontends
  `x.example.net` and `x.example.net.`, as earlier documentation advised, are
  both accepted and stay two entries in the saved state; the router holds them
  as two rules on one host, each with its own tags. Within one `position` and one
  `priority`, the rule declared without the dot answers every request it matches, in either
  spelling; the rule declared with the dot answers only a request that no rule
  declared without it matches in that position, such as another path, another
  method or a header predicate only the dotted rule carries. The same holds
  for wildcard twins, `*.example.net` and `*.example.net.`. A higher
  `priority` on the dotted rule does change it: that rule then answers both
  spellings (see "Explicit priority" above). The order the two
  were added in does not change this, so a worker replaying the saved state,
  which adds the trie twins `x.example.net.` first and the `PRE` or `POST`
  twins in the order they were added, answers as the running workers do.
  Between two rules of one hostname in one position the spelling without the
  dot wins, rather than the more specific rule, because a request that
  spelling has a rule for keeps the rule that answered it, the dotted
  spelling gets what a client could already obtain by dropping the dot, and
  it is the spelling the certificate and SNI lookups use. A stricter rule
  declared only on the dotted spelling protected the dotted spelling alone,
  which a client could avoid by dropping the dot, and now protects neither
  (case (a) below): declare the policy without the dot. Removing either twin
  leaves the other answering both spellings; a request it serves is logged
  with its tags, and no request with the removed twin's. Keep one of them.
  `twins_that_differ_by_path_resolve_to_the_relative_spelling_in_either_order`,
  `twins_that_differ_by_method_resolve_to_the_relative_spelling_in_either_order`,
  `twins_that_differ_by_header_predicates_resolve_to_the_relative_spelling_in_either_order`
  and `wildcard_twins_resolve_to_the_relative_spelling_in_either_order` in
  `crates/proto/src/router/mod.rs`,
  `a_host_declared_in_both_spellings_is_two_state_entries_and_either_serves_both`
  and `the_relative_twin_answers_both_spellings_whichever_twin_is_protected`
  in `crates/proto/src/http.rs`, `removing_one_twin_drops_its_tags_for_both_spellings`
  in `crates/proto/src/protocol/mux/router.rs` and
  `removing_one_twin_drops_its_tags_and_keeps_routing_both_spellings` in
  `crates/proto/src/https.rs` pin this behaviour.
- **Twins in different positions follow the position order.** The dot does
  not move a rule out of the position it was declared in, and `PRE`, the trie
  and `POST` are consulted in that order for the one host. A `PRE` rule on
  `x.example.net.` therefore answers both spellings ahead of a `TREE` frontend
  on `x.example.net`, with its own `required_auth` and `redirect` policy, and a
  `TREE` frontend on `x.example.net.` answers both ahead of a `POST` rule on
  `x.example.net`. Up to and including 2.3.8 such a dotted rule answered only
  the dotted spelling. `twins_in_two_positions_follow_the_position_order` pins
  this behaviour.
- **A frontend declared with the dot now answers both spellings, and can open
  the spelling without it.** At its `position` it answers `Host:
  x.example.net` ahead of the rules that used to answer that spelling: a rule
  of the same hostname declared without the dot is still preferred, unless its
  `priority` is lower (the bullets above), but a wildcard, a hostname regex and every rule of a later
  position are not. Where those rules were stricter, the spelling without the
  dot loses their protection. The three cases, answering `Host:
  x.example.net` / `Host: x.example.net.`, where `P` is protected (Basic auth
  or a deny) and `O` open:

  | Frontends | Up to 2.3.8 | Now |
  |---|---|---|
  | (a) `x.example.net.` `P` and `x.example.net` `O`, in one `position` | `O` / `P` | `O` / `O` |
  | (b) `TREE` `x.example.net` `P` and `PRE` `x.example.net.` `O`, or `POST` `x.example.net` `P` and `TREE` `x.example.net.` `O` | `P` / `O` | `O` / `O` |
  | (c) only `x.example.net.` `O`, beside `TREE` `*.example.net` `P` or a `POST` `*` deny | `P` / `O` | `O` / `O` |

  In each case the new answer is one the previous release already gave one of
  the two spellings, so a client could already obtain it by choosing its
  spelling; what changes is that the other spelling no longer gets the
  stricter answer. Before upgrading, list the frontends declared with a
  trailing dot, a Unicode full stop included, and give each the policy of the
  spelling without it, or remove it:

  ```bash
  sozu -c /etc/sozu/config.toml frontend list --json \
    | jq -r '.. | objects | select((.hostname? | type) == "string") | .hostname
             | select(test("[.\u3002\uff0e\uff61]$"))' | sort -u
  ```

  `a_dotted_frontend_answers_the_undotted_spelling_ahead_of_the_rules_that_did`
  in `crates/proto/src/router/mod.rs` pins the table.

Certificate names follow the same rule on the TLS side: the worker
ASCII-lowercases every SAN / `names` entry before it enters the SNI lookup
table, because rustls hands the resolver an SNI it has already lowercased. A
certificate carrying `MiXeD.Example.COM` therefore serves `mixed.example.com`
instead of silently falling through to the default certificate.

**A certificate name may not carry a regex segment.** Frontend hostnames get
the slash-delimited grammar described in the next section; certificate names do
not. `sozu certificate add` refuses any `names` entry containing `/` — the
worker answers `could not add certificate: the SNI route table cannot host a
certificate name` and loads nothing — because the SNI lookup table is the same
trie as the router's, and a name such as
`/te.*/.example.com` would otherwise compile to a regex segment and bind one
certificate to every host the pattern happens to cover (`test.example.com` and
`tenant.example.com` alike). `/` cannot occur in a DNS name, so no legitimate
SAN is refused; a wildcard SAN such as `*.example.com` is not a regex segment
and still loads and still serves its subtree. This is the rule TCP SNI routes
have always had.

The refusal is per certificate, not per name: one bad entry rejects the whole
`AddCertificate` or `ReplaceCertificate`, before any main-process state or
worker resolver is mutated, so a partially-loaded certificate is not a state
the command can reach. When the `names` override is left empty the validator
derives the names from the certificate's own SAN / CN, so the refusal can also
fire on a certificate carrying no dNSName SAN and a Common Name that contains a
slash — reissue it with a proper dNSName SAN, or state the intended hostnames
explicitly in `names`.

### Regex hostname segments

A `hostname` may carry a regex in any one of its dot-separated segments by
wrapping that segment in slashes. The pattern is wrapped as `\A(?:...)\z` at
insert time (see the 2.0.0 upgrade note), so it matches that whole segment and
nothing else:

```toml
[[clusters.regional.frontends]]
address  = "0.0.0.0:443"
hostname = "/test[0-9]/.example.com"      # test4.example.com, not testAB

[[clusters.regional-foo.frontends]]
address  = "0.0.0.0:443"
hostname = "foo./test[0-9]/.example.com"  # foo.test4.example.com
```

The two frontends above share one regex segment, and the order in which they
are declared or added does not matter: either may be declared first, and both
resolve.

Two regex segments that **overlap** are decided by declaration order, whatever
the `priority` of their frontends, under the
same first-declared-wins rule as `REGEX` path rules above: a node holds its
regex segments in an ordered list, a lookup takes the first that matches *and
serves the request*, and a new segment is appended. With both of these
declared, `test4.example.com` routes to whichever came first:

```toml
[[clusters.numbered.frontends]]
address  = "0.0.0.0:443"
hostname = "/test[0-9]/.example.com"

[[clusters.any-suffixed.frontends]]
address  = "0.0.0.0:443"
hostname = "/[a-z]+[0-9]/.example.com"   # also matches `test4`
```

Declaring `numbered` first sends `test4.example.com` to `numbered`; declaring
`any-suffixed` first sends it to `any-suffixed`. If `numbered` carries no rule
for the request's path or method, `any-suffixed` answers it even when
`numbered` was declared first.

Before the fix shipped in the current release, declaring the deeper
`foo./test[0-9]/.example.com` first made the leftmost
`/test[0-9]/.example.com` un-addable for as long as the worker lived:
`sozu frontend http add` reported success and `sozu frontend list` listed it,
but the routing trie never served it, so requests for `test4.example.com`
missed the route.

**The next worker restart makes such a route live, and no operator action is
needed to get there.** The main process validates a frontend against a *fresh,
empty* router probe, which by construction cannot see an ordering conflict, and
then commits it to its `ConfigState` before fanning it out to the workers. In a
release build the worker reported success, so the safety net that reverts an add
no worker acknowledged never fired — it only triggers when *no* worker answers
`Ok`. The frontend is therefore recorded in the main process's authoritative
state, which is exactly why `sozu frontend list` lists it, and that state is
what is replayed into every worker at launch.

That replay walks the trie hostnames that cross one regex segment in map-key
order, and the key begins with the address and hostname — so
`/test[0-9]/.example.com` is replayed **before** `foo./test[0-9]/.example.com`,
which is the insertion order that always worked. (Overlapping regex segments
are created in the order they entered the trie, within one hostname the trie
rules follow the order they were added, and the `PRE` and `POST` rules follow
it whatever their hostname, see "Rule order within `PRE` and `POST`".)
That is why the divergence never survives a restart: it lasts exactly as long as
the worker that took the adds in the unlucky order. A `sozu upgrade --worker`, a
`sozu upgrade`, an automatic respawn after a worker death, or a full restart all
heal it, on the fixed build and on an older one alike. Upgrading is simply one
way to restart, not the thing that activates the route. Re-adding the frontend
is **not** required, and doing nothing does **not** leave it dormant.

(A debug build behaved differently and loudly: the worker panicked on the add
instead of reporting success, so nothing was recorded and there is nothing to
inherit.)

To find the shape before that restart: an HTTP/HTTPS frontend whose hostname
carries a regex segment, that `sozu frontend list` lists, and that is not
actually serving traffic. Each one will start routing at the next restart, so
remove the ones you do not want live — that is the only way to keep them off.
**Confirm each candidate before deleting it.** That predicate cannot tell a
route dormant because of this bug from one that is simply idle, and the fact
that separates them — that a deeper sibling sharing the regex segment was added
to that worker first — is not recoverable from `sozu frontend list`. A quiet
but healthy route looks identical.

Every branch of an alternation inside a segment is anchored, not just the first
and the last. `/a|b|c/.example.com` matches `a.example.com`, `b.example.com` and
`c.example.com`, and none of `axx.example.com`, `xxc.example.com` or
`zzbzz.example.com`.

**This narrows existing rules, and up to and including 2.2.1 it did not hold**
(sozu#1356). The segment was wrapped without a group, and `|` binds looser than
concatenation, so `\Aa|b\z` parsed as `(\Aa)|(b\z)`: the first branch kept
only its opening anchor, the last only its closing one, and a middle branch kept
neither, matching as a bare substring anywhere in the label. A frontend written
`/api|admin/.example.com` also served `apifoo.example.com` and
`xadmin.example.com`, neither of which the operator declared. If you were
relying on that, write the wildcards out: `/api.*|.*admin/`.

**A `.*` inside a segment does not stop at the label boundary, and where it
stops depends on the rule position.** A trie-routed frontend — the default —
matches each segment against one label, so `/api.*|.*admin/.example.com` there
matches `apifoo.example.com` and neither `api.foo.example.com` nor
`zz.admin.example.com`. A `Pre` or `Post` frontend is matched by a single
whole-host pattern instead, in which `.` matches the separator like any other
character, so the same rule also takes `api.foo.example.com` and
`zz.admin.example.com` — subdomains the operator did not write. This is not new
and is not introduced by the anchoring, but the remediation above is what walks
you into it: on `Pre`/`Post`, spell the boundary out with `[^.]*` rather than
`.*`.

**A `*` label in a hostname that also carries a regex segment is a wildcard on
the trie and a literal on `Pre`/`Post`**, and that divergence is a behaviour
change on the `Pre`/`Post` side. Same configured hostname
`*./x/.example.com`:

| rule position | `zz.x.example.com` | `*.x.example.com` |
|---------------|--------------------|-------------------|
| trie (default) | routes             | routes            |
| `Pre` / `Post` | does **not** route | routes            |

A trie-routed frontend splits the hostname into labels and a `*` label is the
ordinary single-label wildcard documented above, so it matches one label and not
two — `a.b.x.example.com` misses on both positions. A `Pre`/`Post` frontend is
matched by one whole-host pattern, and there the `*` is now escaped and matches
the literal character `*`. Up to and including 2.2.1 it was neither: it was a
regex quantifier over whatever preceded it, and since what preceded it was the
opening `\A` anchor, `*./x/.example.com` compiled to a pattern that was not
anchored at its start at all and took **any** host ending in `.x.example.com` at
any depth, `evil.attacker.x.example.com` included. If you want a wildcard on a
`Pre`/`Post` rule, write it as a regex segment — `/[^.]*/./x/.example.com` — or
declare the frontend on the trie, where `*` means what the wildcard section says
it means.

The group is **non-capturing**, so it changes no `$HOST[n]` index: in
`/cdn([0-9]+)/.example.com`, `$HOST[1]` is still the operator's own group
(`42` for `cdn42.example.com`), and `$HOST[0]` is still the whole hostname.

**Case inside a regex segment is preserved, and the segment is matched
case-insensitively.** Only the literal labels of a hostname are IDN-normalised;
the source between the slashes is stored byte for byte. So
`/API[0-9]/.example.com` still routes `api7.example.com` (a host is
case-insensitive, RFC 9110 §4.2.3, and the lookup key is lowercased), while
`\D`, `\W` and `\S` keep meaning what the regex grammar says they mean —
case-insensitivity does not reach a character-class escape. This is how `Pre`
and `Post` rules have always treated a hostname regex; the trie now agrees.

**Up to and including 2.2.1 it did not, and this changes existing rules**
(sozu#1377). A trie-routed hostname — the default position — went through IDN
normalisation *whole*, regex source included, and that ASCII-lowercases:
`/\D+/.example.com` was stored as `/\d+/.example.com` and
`/[^\D]/.example.com` as `/[^\d]/.example.com`. Lowercasing an uppercase escape
**inverts the character class it names** — `\D` is "not a digit", `\d` is "a
digit" — so the installed rule matched the exact **complement** of what was
written. It was invisible from configuration: the frontend loads, `sozu frontend
list` echoes the original spelling, and only the traffic disagrees. A
frontend written `/\D+/.example.com` served `777.example.com` and not
`abc.example.com`; after this change it serves `abc.example.com` and not
`777.example.com`. `\W`/`\w` and `\S`/`\s` inverted the same way.

Audit trie-routed hostnames carrying `\D`, `\W`, `\S` or `\B` before upgrading.
A rule whose behaviour was tuned against the folded form — `/\D+/` chosen
because it was observed to match digits — must be respelled with the lowercase
escape it actually meant. A segment with no uppercase escape is unaffected, and
an uppercase **literal** such as `/API[0-9]/` keeps matching exactly the hosts
it matched before. `Pre` and `Post` frontends never carried the defect.

They had another one up to and including 2.3.8: they copied the literal labels
too, and a host always comes in ASCII. `/[a-z]+/.bücher.example` therefore
matched no request on `Pre` or `Post`. It now matches
`shop.xn--bcher-kva.example` there, as it does on the trie. A label that is not
ASCII and that IDNA refuses is refused there too.

A segment regex must occupy a complete segment. `abc/[0-9]+/.example.com` is
rejected, because the regex does not start at a `.` boundary, as is a hostname
that starts with a dot, such as `.example.com` or `./test[0-9]/.example.com`. A
segment that is not a valid regex **on its own** is rejected too, even when the
wrapping would balance it: `/a)(b/.example.com` is refused rather than compiled
into `\A(?:a)(b)\.example\.com\z`, which would match `ab.example.com` — a host
the operator never wrote. A rejected frontend is reported as an error and leaves
the route table unchanged.

The first two rules are those of a trie-routed frontend. A `Pre` or `Post`
frontend takes such a hostname as it is written: `abc/[0-9]+/.example.com`
matches nothing there, since no host holds a `/`, and the other two match hosts
that start with a dot.

Captured segments are addressable from `rewrite_host` / `rewrite_path` as
`$HOST[n]` — see the redirect and rewrite section below.

### Header predicates — routing on request headers

A frontend can require request headers, on top of its hostname, path and
method ([#1253](https://github.com/sozu-proxy/sozu/issues/1253)). Each entry of
`header_predicates` names one header and how to test it; the frontend matches
only when **every** predicate holds. A frontend without `header_predicates`
behaves exactly as before.

| `match`   | `value`  | holds when the request's header…                                   |
|-----------|----------|--------------------------------------------------------------------|
| `exact`   | required | equals `value`, byte for byte (case-sensitive)                     |
| `regex`   | required | matches `value`, anchored at both ends like a `REGEX` path         |
| `present` | refused  | is carried, whatever its value (the empty one included)            |

The canonical use is a canary by header: the same hostname and path served by
two clusters, the canary reached only by requests that ask for it.

```toml
[clusters.api-stable]
protocol = "http"
frontends = [
  { address = "0.0.0.0:80", hostname = "api.example.com" },
]
backends = [ { address = "127.0.0.1:8001" } ]

[clusters.api-canary]
protocol = "http"
frontends = [
  { address = "0.0.0.0:80", hostname = "api.example.com", header_predicates = [
    { name = "X-Canary", match = "exact", value = "always" },
  ] },
]
backends = [ { address = "127.0.0.1:8101" } ]
```

`curl -H 'X-Canary: always' http://api.example.com/` reaches `api-canary`;
every other request, `X-Canary: never` included, reaches `api-stable`. The same
pair from the command line:

```bash
sozu frontend http add --address 0.0.0.0:80 --hostname api.example.com id api-stable
sozu frontend http add --address 0.0.0.0:80 --hostname api.example.com \
  --match-header exact=X-Canary=always id api-canary
```

`--match-header` takes `<match>=<name>[=<value>]` and repeats, one flag per
predicate: `--match-header regex=X-Region=eu-.* --match-header present=X-Beta`.

The rules:

- **Names** compare case-insensitively (RFC 9110 §5.1) and must be an RFC 9110
  token. `Host` and `Cookie` are refused: H1 folds `Host` into the request
  authority and H2 sends `:authority`, and both parsers move cookies into a
  jar, so neither is a header Sōzu could test — route on the hostname instead.
- **Only the first occurrence** of a header is tested, as the client sent it
  except for the spaces and tabs at either end of the value, which Sōzu
  removes over HTTP/1.1 and HTTP/2 alike: `X-Canary:  always ` holds
  `exact X-Canary=always` on both protocols. Whitespace inside the value is
  kept, and a value is not split on commas.
- **A trailer field is not a header.** A field sent behind the body satisfies
  no predicate, over HTTP/1.1 and HTTP/2 alike. A proxy in front of Sōzu that
  filters the headers of its clients thus decides alone which predicates their
  requests satisfy, whatever it does with their trailers.
- **A `regex` value is anchored at both ends**: `eu-.*` matches `eu-west` and
  not `us-eu-west`. It follows the same grammar as a `REGEX` path, so a value
  that does not compile, or only compiles once wrapped, is refused when the
  frontend is added.
- **Precedence.** For one hostname and one `priority`, a frontend whose
  predicates all hold outranks every frontend without predicates, whatever their
  paths and declaration order, and a higher priority comes before both
  (see "Explicit priority" above); among frontends of one kind the path and method
  precedence above applies unchanged. A frontend whose predicates do not all
  hold is skipped, like one whose method does not match, so a hostname whose
  only frontends are unsatisfied predicated ones hands the request to the next
  hostname candidate (a wildcard, for instance). `PRE` and `POST` lists apply
  the same rule within one `priority`: the first satisfied predicated rule in
  declaration order, else the first rule without predicates
  (`Router::lookup_with_headers`).
- **Identity.** Predicates are part of a frontend's identity, next to address,
  hostname, path and method: a canary and its base coexist, and removing a
  frontend — `sozu frontend http remove … --match-header …` — must name the
  same predicates. Order and header-name case do not matter, and a predicate
  repeated verbatim counts once. Removing one leaves the other.
- **HTTP and HTTPS only.** `header_predicates` is valid on `http` and `https`
  frontends. A `tcp` cluster frontend that sets it is refused at configuration
  load, never silently discarded.
- **Mixed versions.** A frontend with predicates is sent to the workers as
  `AddHttpFrontendWithHeaderPredicates` / `AddHttpsFrontendWithHeaderPredicates`
  (and removed with the matching `Remove…` verbs), not as the historical
  `AddHttpFrontend` & co. A worker that predates header routing would skip the
  unknown predicate field and install the route without its guard, sending
  every request for the host to the canary cluster; it cannot decode the new
  verbs, so it fails the request instead, and is counted as failed once
  `worker_timeout` expires. Frontends without predicates keep the historical
  verbs and work across versions as before. A frontend that also has a
  `priority` is added with the verbs of "Explicit priority" instead, and one whose
  `redirect` is `see_other` or `temporary_redirect` with the verbs of these policies.
  Such a worker cannot decode them either.
- **Visibility.** The predicate values appear in clear in the saved state and
  in the main process's state key, exactly as hostnames and paths already do;
  `Debug` logs carry only their count and lengths. The human-readable frontend
  and cluster listing tables show only the number of predicates, not their
  values. Do not put a secret in an `exact` value.

### Regex limitations — no look-around

Sōzu uses the standard Rust [`regex`](https://docs.rs/regex/) crate which does
not support look-around (negative or positive lookahead / lookbehind). Patterns
like `^(?!\/\.well-known\/acme-challenge)` will not compile or will be rejected
at frontend registration.

If you need "match all paths except X", decompose into two PREFIX rules per the
example above and rely on the longest-prefix rule, or give the rules for X a
higher `priority`, or declare an explicit list
of EQUALS rules.

The [`fancy-regex`](https://docs.rs/fancy-regex/) crate supports look-around but
is not currently a Sōzu dependency.
[#1222](https://github.com/sozu-proxy/sozu/issues/1222) tracks the discussion if
look-around becomes a real operator constraint.

### `send_proxy` applies to TCP clusters only

`send_proxy = true`, a key of the cluster, sends a PROXY protocol header to the
backends of a cluster with `protocol = "tcp"`. HTTP/HTTPS clusters use the
forwarding HTTP headers (`X-Forwarded-For`, `X-Real-IP` and RFC 7239
`Forwarded`, chosen per listener by `forwarded_headers`) instead.

`expect_proxy = true` is a key of the listener, and HTTP, HTTPS and TCP
listeners all support it: Sōzu then reads a PROXY protocol header at the start
of each connection the listener accepts.

Setting `send_proxy = true` on an HTTP/HTTPS cluster has no effect, and Sōzu
warns of it when it loads the file. This contradicts a literal reading of
[#1221](https://github.com/sozu-proxy/sozu/issues/1221); the documentation
tracks reality but operators upgrading from older configs should remove the
no-op flag from HTTP cluster definitions.

See [#PROXY Protocol](#proxy-protocol) below for the supported TCP-mode shape.

## Custom HTTP answer templates

Sōzu lets operators replace any default error response with a templated body.
Templates are specified as a `[listeners.answers]` map after the keys of a
`[[listeners]]` entry — the **global default** of that listener, which fires
whenever no cluster-level override matches — or as a `[clusters.<id>.answers]`
map at cluster scope, which overrides the matching listener entry on requests
routed through that cluster. Both layers accept the same key/value shape: the
key is the HTTP status code (e.g. `"503"`); the value is **either** an inline
literal body (the default — the value is taken verbatim) **or** `file://<path>`
to load the body off disk. The inline form is convenient for short canned
responses, secrets-free containers where mounting a template directory is
awkward, and test rigs that want to avoid disk dependencies.

```toml
# listener-level: global default for every status not overridden by a cluster.
[[listeners]]
protocol = "https"
address = "0.0.0.0:443"

[listeners.answers]
"401" = "file:///etc/sozu/templates/401.http"        # load from disk
"404" = "file:///etc/sozu/templates/404.http"
"503" = """HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 4\r\n\r\nbusy"""  # inline literal (no prefix)

# cluster-level: overrides the listener default for THIS cluster only.
[clusters.MyCluster.answers]
"503" = "file:///etc/sozu/templates/MyCluster.503.http"
```

Each template is a complete HTTP response (status line + headers + body) with
optional placeholders. Sōzu substitutes the placeholders at render time:

| Placeholder                                                  | Statuses                 | Scope         | Meaning                                                                |
| ------------------------------------------------------------ | ------------------------ | ------------- | ---------------------------------------------------------------------- |
| `%REQUEST_ID`                                                | all                      | header & body | Per-request ULID (matches `Sozu-Id`)                                   |
| `%ROUTE`                                                     | all                      | header & body | Request method + authority + path                                      |
| `%CLUSTER_ID`                                                | 429, 502, 503, 504, 507  | header & body | Cluster the request was routed to (or empty)                           |
| `%BACKEND_ID`                                                | 502, 503, 504, 507       | header & body | Backend the request was forwarded to (or empty)                        |
| `%REDIRECT_LOCATION`                                         | 301, 302, 303, 307, 308  | header & body | Resolved `Location` URL                                                |
| `%WWW_AUTHENTICATE`                                          | 401                      | header only   | The cluster's `www_authenticate`, such as `Basic realm="MyCluster"` (header is elided when empty) |
| `%RETRY_AFTER`                                               | 429                      | header only   | The cluster's `retry_after`, or the global one, in seconds (header is elided when it is `0`) |
| `%MESSAGE`                                                   | 400, 413, 502, 503, 507  | body only     | One sentence on what went wrong                                        |
| `%PHASE`                                                     | 400, 413, 502, 507       | header & body | Where the parser was in the request (400, 413) or in the response (502, 507): `StatusLine`, `Headers`, `Cookies`, `Body`, `Chunks`, `Trailers` or `Terminated` |
| `%SUCCESSFULLY_PARSED`, `%PARTIALLY_PARSED`, `%INVALID`      | 400, 502                 | body only     | The first line of the request, the octets of the header or cookie that the parser refused before the one at fault, and those from the fault to the end of its line. A long part keeps its first and its last 16 octets. `null` when no octet of the head is at fault, and always on a 502 |
| `%DURATION`                                                  | 408, 504                 | header & body | The timeout that ran out, such as `10s`                                |
| `%CAPACITY`                                                  | 413, 507                 | header & body | Size of the buffer that was full, in bytes: `buffer_size`, which can be rounded up by a few |

A placeholder that a status does not offer is left in the answer as it is
written: `%DURATION` in a 503 reads `%DURATION`. One that is used outside its
scope makes Sōzu refuse the template.

`%REDIRECT_LOCATION`, `%WWW_AUTHENTICATE`, `%RETRY_AFTER` and `%MESSAGE` can be
used once in a template: a template that repeats one is refused too. In a header,
a placeholder must be the whole value: `X-Request: %REQUEST_ID` is replaced and
`X-Request: id-%REQUEST_ID` is not.

The page of a 502 says where the parser stopped and why, and shows no octet of
the response: a client must not read there what the backend sent by mistake. The
page of a 400 shows the client two lines that it sent, the first one and the one
that was refused. It shows no other: a proxy in front of Sōzu can add a secret to
a request, and send that of another client behind it. The value of a refused
`Cookie`, `Authorization` or `Proxy-Authorization` is replaced by `*` (`2a`): a
browser hides them from the scripts of a page, and a script can read the answer
to the request that it made.

A value substituted into the **body** is escaped for the kind of document the
template declares, because some values carry bytes the client chose: `%ROUTE`
is its method, authority and path, and `%REDIRECT_LOCATION` carries its path.
The template's own `Content-Type` header decides:

| `Content-Type` of the template                 | A value in the body is written                                                                              |
| ---------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| none, `text/html`, `<type>/xml`, `<type>+xml`  | with `&`, `<`, `>`, `"` and `'` as `&amp;`, `&lt;`, `&gt;`, `&quot;` and `&#39;`                            |
| `application/json`, `<type>+json`              | as the inside of a JSON string: `\"`, `\\`, and `\u00XX` for control characters and for `<`, `>` and `&` |
| any other (`text/plain`, …)                    | as it is                                                                                                    |

The media type is compared without its parameters and without regard to case.
A template with no `Content-Type` is escaped as markup, because a browser
sniffs such a body and may render it as HTML; so is a template whose
`Content-Type` lines disagree. A value substituted into a **header** is never
escaped. `%SUCCESSFULLY_PARSED`, `%PARTIALLY_PARSED` and `%INVALID` are never
escaped either: Sōzu writes each as a literal, `null` or a quoted string, to be
used without quotes as a value in a script or a JSON document, as the built-in
400 and 502 pages do. The string holds two hexadecimal digits for each octet,
separated by a space, and ` … ` in place of the octets left out of a long part.

The markup escaping makes a value inert as the text of an element and inside a
quoted attribute value. It does not make it safe inside a `<script>` or
`<style>` element, in an attribute value written without quotes, or as a URL
(`href`, `src`): keep the escaped placeholders out of those places.

Declare what the body is. The built-in pages carry
`Content-Type: text/html; charset=utf-8` and `X-Content-Type-Options: nosniff`;
Sōzu adds neither to a custom template, which is sent with the headers it was
written with. A template whose body is plain text should say
`Content-Type: text/plain`, or a `&` in a route is shown as `&amp;`.

The body is everything after the first empty line of the template, and it is
always sent whole, except to a `HEAD` request, which gets the same headers
without it. When the template carries a `Content-Length: <N>` header, the
engine recomputes the value from the actual rendered body size after
`%`-substitutions and the conversion of line endings to CRLF, so `<N>` can be
any number: a literal value that drifted from the body length neither lands on
the wire (RFC 9110 §8.6 / RFC 7230 §3.3.2 anti-smuggling) nor cuts the body.
Nothing is synthesised in a template that omits `Content-Length`. Operators who
want a Content-Length include one; without one, the end of the answer is the
close of the connection (see below). A `Transfer-Encoding` header is
refused when the body is chunked, or when a `Content-Length` comes with it. A
`Host` line is left out of the answer.

When a template carries `Connection: close`, the response will close an
HTTP/1.1 frontend connection after delivery. So does a template that omits
`Content-Length`, whatever its `Connection` lines say: a client that is given no
length reads the page until the close (RFC 9112 §6.3), and it used to wait for
`front_timeout`. A custom template keeps frontend keep-alive on when it carries
a `Content-Length`, of any value, and does not ask for the close. The answer to
a `HEAD` request has no body, so only `Connection: close` closes behind it. On an
HTTP/2 frontend the header is stripped (RFC 9113 §8.2.2) and the answer ends only
its own stream, with or without a length; the connection and its other streams
continue. The value of `Connection` is read as a comma-separated list of
case-insensitive options, on every `Connection` line of the template, so
`Connection: keep-alive, close` and `Connection: close, x-custom` close too,
while `Connection: closed` does not. The HAProxy parallel is `errorfile NNN /path`.

The `"403"` and `"500"` keys are the templates of a `redirect = "answer"`
frontend (see "Frontend redirect, URL rewrite, and custom headers" below), which
renders only the listener-level one. Like every built-in status, each must
carry its own status line, and offers `%ROUTE` and `%REQUEST_ID`. Before they
had a built-in template, a `"403"` or `"500"` entry was accepted with any
status line and never rendered; one whose status line differs from its key is
now refused when the listener loads.

The legacy `answer_NNN = "/path"` per-status fields of a `[[listeners]]` entry
continue to work — they are merged into the new map at load time so existing
state files round-trip cleanly. New configs should prefer the
`[listeners.answers]` shape.

`sozu config check` compiles every template of the configuration file, as the
proxy does when it starts: the `answers` maps of the listeners and of the
clusters, and their `answer_NNN` files. Each template that does not compile is
named on the standard error, with its listener or its cluster and the reason,
and the command fails:

```
HTTP listener 0.0.0.0:80: answer page "429" does not compile: template variable RETRY_AFTER is not allowed in body
cluster MyCluster: answer page "503" does not compile: unexpected status code: 200
```

The proxy itself starts with such a file. It leaves out the whole listener or
cluster that carries the template, logs `Skipping invalid config entry`, and
serves the others. The packaged systemd units run the check before each start
and ignore its result (`ExecStartPre=-`), so its report is in the journal and
the service starts; a unit without the leading `-` refuses to start for one
such template. A `redirect_template` that does not compile (see the next
section) is named too, and the configuration stays valid: the frontend is
served, with the usual page of its redirect.

## Frontend redirect, URL rewrite, and custom headers

Each frontend can carry a routing decision richer than "forward to a cluster".
Three top-level knobs drive different policies:

```toml
[[clusters.MyCluster.frontends]]
address  = "0.0.0.0:80"
hostname = "old.example.com"
# Force a permanent 301 to the canonical name on a different port.
redirect        = "permanent"      # forward (default) | permanent | found | see_other | temporary_redirect | permanent_redirect | unauthorized | silent_close | answer
redirect_scheme = "use-https"      # use-same (default) | use-http | use-https
rewrite_host    = "new.example.com"
rewrite_port    = 8443             # paired with `cluster.https_redirect_port`
```

`redirect = "permanent"` returns a 301 with a resolved `Location` URL built from
`redirect_scheme`, the (optionally rewritten) host, the cluster's
`https_redirect_port` (or the rewritten `rewrite_port`), and the original
request path. `redirect = "found"`, `"see_other"`, `"temporary_redirect"` and
`"permanent_redirect"` share the same `Location`-resolution machinery and emit
302 (RFC 9110 §15.4.3), 303 (§15.4.4), 307 (§15.4.8) or 308 (§15.4.9)
respectively. The semantic distinction matters to clients: 301 and 302 permit
user agents to rewrite POST → GET on follow, 303 has them follow with a GET, and
307 and 308 MUST preserve the request method. Pick `see_other` (303) to send the
client to a result page after a POST, and `temporary_redirect` (307) for a
temporary move that must keep a POST a POST. Pick `permanent_redirect`
(308) when you want a stable cacheable redirect that keeps method semantics —
e.g. an API endpoint relocation. Pick `found` (302) for short-lived forwards
(login flows, A/B-testing gates). `redirect = "unauthorized"` returns 401
unconditionally — useful for blanket deny-by-default frontends that still want
to surface a login prompt with the cluster's `www_authenticate` realm.
`--redirect`, on the `add` and the `replace` of `sozu frontend http` and
`sozu frontend https`, takes the values of `redirect`.

A `see_other` or `temporary_redirect` frontend is sent to the workers as
`AddHttpFrontendWithExtendedRedirect` / `AddHttpsFrontendWithExtendedRedirect`.
It keeps this order when it has a `priority`. A worker that predates these two
policies would read them as `forward` and send the traffic to the cluster; it
cannot decode the new verbs, so it fails the request instead. When another worker
accepted the frontend, the main process keeps it: the older worker runs without it, and
**may serve its path through a broader open frontend**. After a replacement, the older
worker keeps the old frontend. Upgrade the main process and every worker before adding
one. It is removed with the ordinary `RemoveHttpFrontend` / `RemoveHttpsFrontend`.

Before a downgrade, remove these frontends from the configuration file and with
`sozu frontend http remove` or `sozu frontend https remove`, then save the state again
(`sozu state save --file <path>`). An older version refuses a configuration file that has one, and stops
loading a saved state at the first of them: what follows it in the file is lost.

`sozu frontend http replace`, `sozu frontend https replace` and a reload apply to
these two policies too: they turn a frontend that forwards into a `see_other` one, for
example. The replacement is sent as `ReplaceHttpFrontend` / `ReplaceHttpsFrontend`,
like any other. These orders are first released together with the two policies, so a
worker that reads one of them knows the others (see
[Replacing a frontend](#replacing-a-frontend)).

`redirect = "silent_close"` refuses the request without sending any response,
the equivalent of nginx's `return 444`: on an HTTP/1.x frontend Sōzu closes the
connection without writing a byte, and on an HTTP/2 frontend it resets only that
stream with `RST_STREAM(CANCEL)`, so the connection's other streams carry on. The
backend is never contacted, with or without a `cluster_id`, and the policy wins
over every other redirect, rewrite or authentication setting of the frontend. The
access log records the request with status `444` and message `silent_close`, not
as an error (`http.errors` is not incremented); the status counts in
`http.status.4xx`. Use it for traffic that should get no answer at all, such as
scanners hitting a blocked path. The CLI spelling is
`sozu frontend http add ... --redirect silent_close`.

`redirect = "answer"` makes the frontend answer a fixed status itself, without a
backend, the equivalent of HAProxy's `http-request deny deny_status <code>`
(sozu#1962). `answer_status` names the status, one of **403**, **404**, **500**
and **503**:

```toml
# Fence off a broken endpoint while the rest of the host keeps forwarding.
[[clusters.MyCluster.frontends]]
address       = "0.0.0.0:80"
hostname      = "api.example.com"
path          = "/v1/broken"
redirect      = "answer"
answer_status = 500
```

- **Validation.** `answer_status` is required with `redirect = "answer"` and
  refused with every other policy, and any status outside the four above is
  refused. The configuration file, the CLI, the main process (before it changes
  its state, whatever the request came from: the command socket, a saved state
  or a reload) and every worker check it, so an inconsistent frontend is never
  installed anywhere. A `tcp` frontend that sets `answer_status` is refused at
  configuration load.
- **No backend.** The request never reaches a backend, whether the frontend has
  a `cluster_id` or not. A clusterless answer frontend answers its own status,
  never the 401 a clusterless frontend answers otherwise. The more specific
  frontend wins as for any route of the same `priority`, so `/v1/broken` above
  answers 500 while the host's broader `/` frontend keeps forwarding.
- **Precedence.** The answer is decided after the HSTS settings are read and
  before the rewritten path and host checks, the clusterless deny, the 301 of a
  cluster's legacy `https_redirect` and `required_auth`. `rewrite_host`,
  `rewrite_path`, `rewrite_port`, `redirect_scheme`, `redirect_template` and
  `required_auth` play no part, as for an `unauthorized` frontend.
- **Response headers.** On HTTPS the answer carries the frontend's (or the
  listener's) HSTS header, like every answer Sōzu writes itself. The
  frontend's ordinary response header edits (`headers` at position `response`
  or `both`) are not applied, as for a redirect or a 401.
- **Body.** The answer is rendered from the listener's `answers` template for
  that status (`"403"`, `"404"`, `"500"`, `"503"`, see "Custom HTTP answer
  templates" above), or from the built-in one. A cluster's `answers` never
  apply, even when the frontend has a `cluster_id`, as for a 401 or a redirect.
  There is no per-frontend body. The built-in templates carry
  `Connection: close`, so an HTTP/1.x connection closes after the answer and the
  request body, if any, is never read further; on HTTP/2 the answer ends only
  its own stream.
- **Logs and metrics.** The access log records the request with the answered
  status. The answer counts in `http.<status>.errors` (`http.403.errors`,
  `http.404.errors`, `http.500.errors` or `http.503.errors`) like any other
  answer of that status.
- **CLI.** `sozu frontend http add --address 0.0.0.0:80 --hostname
  api.example.com --path-prefix /v1/broken --redirect answer --answer-status 500
  id MyCluster`, or `... deny` in place of `id MyCluster` for a clusterless one
  (the same flags on `frontend https add`). The CLI refuses `--answer-status`
  without `--redirect answer` and the reverse.
- **Mixed versions.** An answer frontend is sent to the workers as
  `AddHttpFrontendWithAnswer` / `AddHttpsFrontendWithAnswer`, never as the
  historical `AddHttpFrontend` & co. A worker that predates the policy would
  skip the unknown `answer_status` and `redirect` value and install the route
  as a forward to its cluster (or a 401 when clusterless); it cannot decode the
  new verbs, so it fails the request instead, and is counted as failed once
  `worker_timeout` expires. Before a downgrade, remove these frontends from the
  configuration file and with `sozu frontend http remove` or
  `sozu frontend https remove`, then save the state again
  (`sozu state save --file <path>`): an older version
  refuses a configuration file that has one, and stops loading a saved state at the
  first of them, so what follows it in the file is lost. One that
  also has a `priority` is sent with the verbs of "Explicit priority" instead,
  with the same effect. Upgrade the main process
  and every worker before adding one. It is removed with the ordinary `RemoveHttpFrontend` /
  `RemoveHttpsFrontend`. To change its `answer_status`, replace the frontend (see
  "Replacing a frontend" above) or change the file and reload.

`rewrite_host` and `rewrite_path` accept a small template grammar: `$HOST[n]`
references the n-th host capture (0 is the full hostname; 1+ are regex /
wildcard subgroups), and `$PATH[n]` references the n-th path capture.
On a `path_type = "REGEX_PATH"` frontend the path captures exclude the query
string, which is appended to the rewritten path instead — see "Matching the
path alone: `REGEX_PATH`" above.
Host captures are numbered left to right in the hostname, whatever the rule's
`position`, and the groups of one regex label keep their order: in
`/a([0-9]+)/./([a-z])([0-9])/.example.com`, `a1.x9.example.com` gives
`$HOST[1] = 1`, `$HOST[2] = x` and `$HOST[3] = 9`. Up to and including 2.2.1 a
`Tree` rule (the default) numbered its labels from the rightmost one instead
(`x`, `9`, `1` above); the changelog carries the migration (sozu#1595). When the
host is rewritten, Sōzu injects the original host into `X-Forwarded-Host` so
backends can reconstruct the request URL.

When the authority is rewritten, by `rewrite_host` or by a `Host` request
header (below), an HTTP/1.1 request whose target is in absolute form
(`GET http://admin.example.com/x HTTP/1.1`) reaches an HTTP/1.1 backend in
origin form (`GET /x HTTP/1.1`). RFC 9112 §3.2.2 has a server take the
authority of an absolute-form target over `Host`, and Go's `net/http` does, so
a target kept as sent would let the client, not the rewrite, choose the
backend's virtual host. The origin form is what follows the authority, which
ends at the first `/`, `?` or `#`; the scheme, any userinfo and the port leave
with it. A target with nothing after the authority becomes `/`, a remainder
that does not start with `/` gets a `/` in front (`http://host?k=v` becomes
`/?k=v`), and `OPTIONS http://host` becomes
`OPTIONS *`; `rewrite_path` still replaces the whole target. The backend
learns the listener's own scheme, not the one the client wrote, from
`Forwarded` (`proto`) under `forwarded_headers` `both` and `rfc7239`, and from
`X-Forwarded-Proto` under `both` and `x_forwarded`, which keep a client's
`X-Forwarded-Proto` in its place; under `none` Sōzu adds neither. Toward an
HTTP/2 backend nothing changes: `:authority` and `:path` were already built
from the rewritten authority and the parsed path, never from the request
target. The asterisk form of `OPTIONS` is forwarded as sent, and so is an
absolute-form target on a frontend that rewrites no authority, where it names
the same authority as `Host`. HTTP/2 requests have no absolute form and are
unchanged.

A `CONNECT` request, whose target is an authority and nothing else, never
reaches this step. Sōzu sets up no tunnel and refuses it before routing, with a
400 in HTTP/1.1 and a stream reset in HTTP/2.

The path `rewrite_path` produces is the request target sent to the backend and
the path of the `Location` of a frontend that redirects, and captures are copied into it as the client wrote them. It must be
an absolute path that stays under what the template wrote. One shape is
completed first: an empty rewritten path becomes `/`, and one that starts with
`?` (a query alone) gets `/` put in front of it, the request target RFC 9112
§3.2.1 requires for an empty path. Then Sōzu answers the request **400** —
before the redirect decisions (the frontend's own, and on an HTTP listener the
301 of a cluster's legacy `https_redirect`) and the `required_auth` one, so
neither the backend nor a `Location` ever sees it — when the rewritten path

- does not start with `/`: whatever a capture put first, or a fragment alone;
- contains a dot segment before its first `?`: a segment whose name is exactly
  `.` or `..` once `%2e` and `%2E` are read as `.` — `.`, `..`, `%2e`, `%2E`,
  `%2e%2e`, `%2E%2E`, `.%2e`, `%2e.` and their mixes — where segments are
  separated by `/`, `\`, `%2f`, `%2F`, `%5c` or `%5C`, so `..%2f`, `..\` and
  `..%5c` count too, and a segment's name ends at its first `;`, `%3b`, `%3B`
  or `#`, so `..;`, `..;x=1`, `.;`, `%2e%2e;` and `..%3b` count too. A servlet
  container splits a segment's parameters off at `;` before it resolves dot
  segments, and a backend that decodes before splitting reads `%3b` as `;`;
  a `.` or `..` name followed by an encoded `;` has no other use, so Sōzu
  refuses it rather than guess which backend it faces. A `#` does not end the
  checked part: a template can write one, and a backend that keeps it in the
  path resolves `/tenant-a/x#/../../tenant-b/secret` outside `/tenant-a/`, so
  that path is refused too. A `#` the request carries never gets this far: the
  HTTP/1.1 parser answers 400 to a request-target holding one, and HTTP/2 resets
  a stream whose `:path` holds one, both before routing. `/tenant-a/$PATH[1]` on
  `path = "/files/"` therefore refuses `/files/../tenant-b/secret`,
  `/files/%2e%2e/tenant-b/secret` and `/files/..;/tenant-b/secret` instead of
  sending `/tenant-a/../tenant-b/secret`, which a backend that resolves dot
  segments serves from outside `/tenant-a/`;
- contains a CR, LF, NUL or SP byte anywhere, query included.

`..b`, `b..`, `.hidden`, `...`, `%2e%2e%2e`, `..b;c` and `x;..` are ordinary
segment names, an empty segment (`//`) is not a dot segment, a `..` after the
first `?` is query, and a fragment the template writes with no dot segment
(`/docs#section`) is kept: none of them is refused. A rewritten path that starts
with `//` is forwarded as is. `%252e` is not decoded, so `%252e%252e` is an
ordinary name, which a backend that percent-decodes twice reads as `..`. A
segment named `..` followed by an encoded control byte or delimiter other than
`;` — `..%00`, `..%09`, `..%20`, `..%3f`, `..%23` — is an ordinary name too and
is not refused: only a backend that truncates the segment at that byte, or
strips it, after decoding reads `..` there, and Sōzu does not guess at one.
Apart from the empty-path completion above, nothing is decoded
or normalized: the rewritten path is sent exactly as the template built it, or
the request is refused. The check reads the rewritten path whatever its bytes
came from, so a request whose own path already carried a dot segment is refused
when the template copies it — `$PATH[0]` included — although the same request
on a frontend without `rewrite_path` is forwarded as written, unless a reading
of its path selects another frontend, in which case it is refused with a 400
as "Non-canonical request paths" describes. A `silent_close` frontend still
refuses without an answer. An `unauthorized` frontend, and a
forwarding frontend with no `cluster_id` (which Sōzu turns into one), carry no
rewrite at all — Sōzu drops `rewrite_host`, `rewrite_path` and `rewrite_port`
when it loads them — so they still answer 401. The 401 the check displaces is a
`required_auth` one: a request on such a frontend whose rewritten path is
refused gets the 400 whether or not it carries valid credentials. The template
itself is accepted at load time whatever its first part, because it cannot know
what its captures will hold. Each refusal is counted in
`http.rewritten_path_refused` (and `http.400.errors`) and logged at `warn` with
its reason (`not_absolute`, `dot_segment` or `forbidden_byte`) and the
rewritten path's length, never its bytes. The check runs once a frontend is
selected, so a dot segment that takes the request path itself out of its
frontend — `/files/../tenant-b/secret` and `/files/%2e%2e/tenant-b/secret`
above, and `/files/..%2ftenant-b/secret` and `/files/..\tenant-b/secret`, whose
`%2f` and `\` a reading decodes or reads as `/` — never reaches it: the
divergence check of "Non-canonical request paths" refuses that request first,
with its own 400, counter and log line. `..;`, which no reading resolves, and
a dot segment that stays inside the frontend (`/files/x/..`) or leaves it and
comes back (`/files/../files/x`, rewritten to `/tenant-a/../files/x`, and
`/files/..%2ffiles/x` or `/files/..\files/x`), are refused here, and so is any
dot segment on a host whose only frontend is a catch-all `path = "/"`.
`rewrite_port` is not checked this way, and `rewrite_host` has a check of its
own, described below.

A template that begins with a capture is the strip-prefix shape. On a prefix
rule `$PATH[1]` is the rest of the request target after the prefix, query
included, so `rewrite_path = "$PATH[1]"` on `path = "/api"` forwards `/api/x`
as `GET /x HTTP/1.1`, `/api` as `GET / HTTP/1.1` and `/api?x=1` as
`GET /?x=1 HTTP/1.1`, and answers 400 to `/apix`, whose rewritten path is `x`.
As a `redirect = "permanent"` frontend with `path = "/old"`, the same template
answers `/old` with `Location: http://<host>/` and `/old?x=1` with
`Location: http://<host>/?x=1` (`https://` on an HTTPS listener), and answers
400 to `/oldx`, which would otherwise redirect to `http://<host>x`. Writing
`rewrite_path = "/$PATH[1]"` on `path = "/api"` instead puts the slash twice:
`/api/x` becomes `//x`. To strip the prefix and keep the slash, match the
prefix with its slash and give the bare prefix a frontend of its own:

```toml
[[clusters.api.frontends]]
address      = "0.0.0.0:80"
hostname     = "example.com"
path         = "/api/"
rewrite_path = "/$PATH[1]"
# GET /api/x?y=1 reaches the backend as GET /x?y=1, GET /api/ as GET /

[[clusters.api.frontends]]
address      = "0.0.0.0:80"
hostname     = "example.com"
path         = "/api"
path_type    = "REGEX_PATH"
rewrite_path = "/"
# GET /api reaches the backend as GET /, GET /api?x=1 as GET /?x=1
```

The second frontend is a `REGEX_PATH` rather than an `EQUALS` one because an
`EQUALS` rule compares the whole request target, query included, and would
miss `/api?x=1`; the anchored `REGEX_PATH` matches `/api` alone, and its query
is appended to the rewritten `/`. `path_type = "EQUALS_PATH"` does the same
without a regex.

The host `rewrite_host` produces is the authority sent to the backend — the
`Host` of an HTTP/1.1 backend, the `:authority` of an HTTP/2 one — and the
authority of the `Location` of a frontend that redirects, and `$PATH[n]` captures are copied into it as the client wrote them.
It must be `host[:port]`: `host` is a non-empty sequence of labels of ASCII
letters, digits, `-` and `_` separated by single dots, with an optional single
trailing dot, at most 253 bytes long without that dot, or a bracketed IPv6
literal (`[::1]`, no zone identifier); `port`, when present, is `:` followed by
1 to 5 digits whose value is 1 to 65535. Sōzu answers **400** to a request
whose rewritten host is anything else, at the same point as the rewritten-path
check, so neither the backend nor a `Location` ever sees it and a
`required_auth` frontend answers 400 rather than 401. Nothing is decoded:
userinfo (`@`), a path (`/`, `\`), a query (`?`), a fragment (`#`), a
percent-encoding, a space, a quote and any byte above 0x7E are refused wherever
a capture put them, and so are an empty result, an empty label (`a..b`, `.a`)
and a port of 0, above 65535 or followed by more (`a:1:2`). Each refusal is
counted in `http.rewritten_host_refused` (and `http.400.errors`) and logged at
`warn` with its reason (`not_a_hostname`, `too_long` or `invalid_port`) and the
rewritten host's length, never its bytes. Without the check,
`rewrite_host = "$PATH[1].internal"` on `path = "/t/(.*)"` answered
`GET /t/a@evil.example/x` with
`Location: http://a@evil.example/x.internal/t/a@evil.example/x`, a redirect to
`evil.example`; a forwarding frontend of the same shape sent the backend
`Host: a@evil.example/x.internal` for `GET /t/a@evil.example/x`, and one on
`path = "/p/"` (`PREFIX`) sent `Host: evil.example?.internal` for
`GET /p/evil.example?`.

The check fixes the shape of the authority, not which host a capture names.
Capture a host label with an anchored group such as
`path = "/t/([a-z0-9-]+)/.*"`, never with `(.*)` or the tail of a `PREFIX` rule,
which cannot be constrained: `$PATH[1].internal` on `/t/(.*)` still sends
`/t/evil.example` to `evil.example.internal`, and a template such as `$PATH[1]`
or `tenant-$PATH[1]` still lets the client name any host that passes. A
`$HOST[n]` capture comes from the request's own host, which routing already
restricts to letters, digits, `-` and `.` (and `_` under the
`tolerant-http1-parser` feature), but its result is held to the same shape: an
empty capture, an empty label or a name over 253 bytes is a 400 too. Routing
looks the host up without the trailing dot of its absolute form, and `$HOST[n]`
is taken from what it looked up, so a frontend declared as `x.example.com.` with
`rewrite_host = "$HOST[0].internal"` makes `x.example.com.internal` of
`Host: x.example.com.` as of `Host: x.example.com`. An empty label inside the
host is kept: the same template on `a./[a-z]*/.example.com`, whose regex segment
accepts the empty string, makes `a..example.com.internal` of
`Host: a..example.com` and answers it 400.

A `rewrite_host` with no `$` placeholder is the host of every request. One that
is not `host[:port]` is still accepted when the frontend is added, from the
configuration file, `sozu frontend http add --rewrite-host`, the command socket
or a saved state, and every request to that frontend is answered 400 as above.
Adding it logs one `warn` in each process that builds the frontend (the main
process, then every worker): `Frontend[rewrite_host_bytes=<length>]: this
literal rewrite_host is not host[:port]; every request to this frontend will be
answered 400`. It is not refused there on purpose: the configuration file and a
saved state skip a frontend they refuse, and its requests would then fall to
whatever broader frontend matches them. A `silent_close` frontend closes before
the check and logs no such warning. An `unauthorized` frontend, and a
forwarding one with no `cluster_id`, drop `rewrite_host` when they load and log
none either.

`rewrite_port` is read by the redirect alone. Its `Location` takes the
rewritten host, removes any `:port` it ends with, and appends `rewrite_port`
(or the cluster's `https_redirect_port`) when one is set, port 80 on `http` and
443 on `https` left implicit: `rewrite_host = "$PATH[1]"` producing `a:1` with
`rewrite_port = 2` redirects to `a:2`, never `a:1:2`, and without either port
to `a`. A forwarded request ignores `rewrite_port` and sends the rewritten
host, its port included, as it is.

Custom headers attach to the same frontend:

```toml
[[clusters.MyCluster.frontends.headers]]
position = "request"               # request | response | both
key      = "X-Forwarded-Proto"
value    = "https"

[[clusters.MyCluster.frontends.headers]]
position = "response"
key      = "X-Cache-Backend"
value    = ""                      # empty value DELETES the header by name
                                   # (HAProxy `del-header` parity)
```

An entry is about the header section. A trailer field, sent behind the body, is
not a header (RFC 9110 §6.5.1): do not count on an entry that deletes a header
to keep out a trailer of the same name. Sōzu forwards one that comes after the
head, as HAProxy does, and a backend must not take it for the header.

A request header named `Host` is not a header block: the backend's one `Host`
(H1) or `:authority` (H2) is the request authority. A non-empty `Host` value
therefore replaces that authority, the last such entry winning, unless the
frontend also sets `rewrite_host`, which takes precedence; an empty `Host`
value cannot remove the authority. The backend never receives two `Host`
lines (#1908), and a non-empty `Host` value turns an absolute-form HTTP/1.1
target into its origin form toward an HTTP/1.1 backend, as `rewrite_host` does.

HAProxy parallels: `http-request redirect` (permanent / scheme), `set-uri` and
`set-path` (rewrite), `http-request set-header` and `http-request del-header`
(custom headers).

### HSTS for the HTTPS counterpart of an automatic redirect

When an HTTP listener carries a `redirect_scheme = "use-https"` frontend
that pushes traffic to an HTTPS counterpart, HSTS belongs on the **HTTPS**
side, **never** on the redirect itself. RFC 6797 §7.2 forbids
`Strict-Transport-Security` on plaintext-HTTP responses; conformant browsers
ignore the header on plain-HTTP and Sōzu refuses the configuration at
load time on HTTP listeners.

The recommended pattern is two paired frontends with HSTS attached to
the HTTPS one:

```toml
# Plain-HTTP frontend that pushes everything to HTTPS via 301.
[[clusters.api.frontends]]
address         = "0.0.0.0:80"
hostname        = "api.example.com"
redirect        = "permanent"     # 301 (or "permanent_redirect" for 308)
redirect_scheme = "use-https"
# NO hsts table on this frontend — Sōzu would reject it (RFC §7.2).

# HTTPS counterpart that serves traffic and pins HSTS.
[[clusters.api.frontends]]
address  = "0.0.0.0:443"
hostname = "api.example.com"

[clusters.api.frontends.hsts]
enabled            = true
max_age            = 31536000     # 1 year — preload list minimum
include_subdomains = true
preload            = false        # opt-in only
```

For convenience, declare HSTS once at the listener default and let every
HTTPS frontend inherit. It is written among the listener's own keys (not
as a bare `[hsts]` header, which would open a root table that Sōzu
refuses; see "HSTS — HTTP Strict Transport Security" above):

```toml
[[listeners]]
protocol = "https"
address  = "0.0.0.0:443"
hsts     = { enabled = true, max_age = 31536000, include_subdomains = true }
```

Per-frontend `hsts.enabled = false` suppresses the inherited default for
a single frontend that cannot commit to HSTS yet.

The header is emitted on every successful HTTPS response, including
proxy-generated 3xx redirects (e.g. `redirect_scheme = "use-https"` from
an HTTPS frontend, or a `redirect = "permanent"` shape served on the
HTTPS side), 401 auth-deny, and 502 / 503 / 504 default answers — RFC
6797 §8.1 requires HSTS on every response code from the host.

## HTTP Basic authentication on a frontend

Operators can require a valid `Authorization: Basic` header on a frontend and
validate it against a list of pre-hashed credentials on the cluster. The mux
iterates the entire authorized list in constant time (via
`subtle::ConstantTimeEq`), so neither the matching index nor a successful lookup
leak through the time spent validating.

An entry of `authorized_hashes` takes one of two forms:

- **salted** (recommended): `username:$hmac-sha256$<hex(salt)>$<hex(mac)>`,
  where the salt is 16 random bytes and
  `mac = HMAC-SHA256(key = salt, message = SHA-256(password))`. Generate one
  with `sozu config hash-password`, which reads the password on standard input,
  drops one trailing newline and needs no configuration file:

  ```bash
  printf %s 'secret' | sozu config hash-password --username admin
  ```

- **legacy**: `username:hex(sha256(password))`, unsalted. It is still accepted,
  but the main process salts it whenever it receives the cluster (at start, on
  a reload, on `sozu cluster add` and on `sozu state load`) before it reaches
  its state and the workers, so `sozu state save` and every query then write
  the salted form. A legacy entry whose password the state already holds
  salted keeps that salt, so reloading an unchanged configuration leaves the
  cluster identical. A state handed over by a main upgrade from an older
  release keeps its legacy entries until the next reload.

Only the password is hashed; the username appears verbatim before the first
`:`. Hex is lower case. The salt stops precomputed tables and makes identical
passwords store different values. It does not slow down a brute force of a weak
password if an entry leaks: the hash runs on every request inside the
single-threaded worker, so it is deliberately not a slow KDF. Use long random
passwords and keep the configuration file and saved states private. A salted
entry is not understood by a Sōzu older than the release that introduced it:
such a binary answers 401 to its credentials, so do not load a state saved by a
newer release into an older one, and finish upgrading every worker before
reloading the configuration or changing a cluster during an upgrade. A username
may be up to 209 bytes long in a salted entry.

```toml
[clusters.MyCluster]
# Realm rendered into `WWW-Authenticate: Basic realm="…"` on a 401.
www_authenticate = 'Basic realm="MyCluster"'
# The entry of `admin` / `secret` under the salt "0123456789abcdef".
authorized_hashes = [
    "admin:$hmac-sha256$30313233343536373839616263646566$5945231bef724058f9df21601ffaa010c173a273ea6801e43efc711dac850b82",
]

[[clusters.MyCluster.frontends]]
address       = "0.0.0.0:80"
hostname      = "secured.example.com"
required_auth = true               # gate this frontend on basic-auth
```

Failure modes:

- Missing `Authorization: Basic` header → 401 with the cluster's realm
- Malformed credential (bad base64, missing `:`) → 401
- Wrong username or password → 401
- Empty `authorized_hashes` while the frontend has `required_auth = true` → 401
  (closed-by-default policy)

The `WWW-Authenticate` header is rendered through the answer template's
`%WWW_AUTHENTICATE` placeholder; when no realm is configured the entire header
line is elided from the 401 response. HAProxy parallel:
`http-request auth realm Foo unless { http_auth(...) }`.

### Tuning the credential decode cap

A hostile peer can send arbitrarily long `Authorization: Basic <token>` values.
Sōzu base64-decodes the token in a transient allocation; an unbounded decode per
failed-auth attempt is a memory pressure vector. The worker caps the decoded
length to **4096 bytes by default** — well above the realistic
`username:password` shape (typical credentials are <100 bytes). Operators
running hardened tenants can lower this in the main TOML config:

```toml
# in the top-level config (alongside `buffer_size`, `max_connections`, etc.)
basic_auth_max_credential_bytes = 256
```

The override is committed once on each worker at boot and applies to every
cluster. Setting `0` is a no-op (the built-in default stays in force) so an
explicit zero in a config file does not accidentally disable the cap.

The config validator emits a `warn!` line at boot when the configured cap is
**>= `buffer_size / 3`**: at that point a single failed-auth attempt can pin
~33% of the per-frontend buffer's worth of bytes, which combined with in-flight
request/response framing pushes the buffer toward back-pressure under load. The
warning is informational only — operators with a deliberate trade-off can keep
the value, but the surprise stays visible in the boot log.

## Runtime patch — `sozu listener <protocol> update`

`sozu listener {http,https,tcp} update` patches a live listener **in place**
without cycling the listening socket. Only the fields you pass are written; all
others are preserved exactly as they are. Depending on the field, the new value
is used from the next connection, the next TLS handshake or the next HTTP/2
request on; the tables below say which. Use `sozu listener list` to inspect
current values before patching.

A patch is **all-or-nothing**. When any field is refused — an invalid
`sozu_id_header`, an unknown `forwarded_headers` mode or ALPN value, a flood
knob below its floor, an answer template that does not parse, an `hsts` block
without `enabled` — the whole patch is refused and none of its fields is
applied, neither in the main process (what `sozu listener list` and `SaveState`
report) nor on the workers. The main process and the workers run the same
checks, so a patch the workers would refuse is refused by the main process
before it reaches them. One refusal stays worker-only: a worker that fails to
rebuild its TLS context for a new `alpn_protocols` list keeps its listener
unchanged, but the main process has already recorded the patch.

> **Bind-only fields are not patchable.** The address, TLS crypto parameters,
> and the `active` flag can only be changed by removing and re-adding the
> listener:
>
> ```bash
> sozu listener https remove -a 0.0.0.0:8443
> sozu listener https add --address 0.0.0.0:8443 [...]
> ```
>
> Bind-only fields: `address`, `tls_versions`, `cipher_list`, `groups_list`,
> `certificate`, `certificate_chain`, `key`, `send_tls13_tickets`, `active`.

### Updatable fields

The mutability class of a field is the earliest point at which a patched value
takes effect for connections already in progress. All fields apply to new
sessions immediately after the patch is acknowledged. With `next H2 request /
H1 connection`, an open HTTP/2 connection uses the new value from its next
request on, while an open HTTP/1.1 connection keeps the old one until it closes
([When a patch takes effect on traffic already in flight](configure_admin_ops.md#11-when-a-patch-takes-effect-on-traffic-already-in-flight)).

#### HTTP and HTTPS listeners

| Field                                     | Type            | Mutability class     | Default                 | Notes                                                                                                                                                        |
| ----------------------------------------- | --------------- | -------------------- | ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `public_address`                          | `SocketAddr`    | session-at-accept    | —                       | Address announced to the backends in `Forwarded` (`by=`), its port in `X-Forwarded-Port`; unset, the listening address                                       |
| `expect_proxy`                            | `bool`          | session-at-accept    | `false`                 | Enable PROXY protocol v2 on new sessions                                                                                                                     |
| `proxy_protocol_trusted_sources`          | `string[]`      | session-at-accept    | `[]` (any peer)         | The peers allowed to send the PROXY protocol header; replaced whole, an empty list lets any peer in again. Requires `expect_proxy` (see "Restricting who may send a PROXY protocol header") |
| `sticky_name`                             | `string`        | next H2 request / H1 connection | `"SOZUBALANCEID"`       | Sticky-session cookie name                                                                                                                                   |
| `front_timeout`                           | `u32` (seconds) | session-at-accept    | `60`                    | Max idle time on the client socket. After a WebSocket upgrade, the shorter of the two timeouts applies, as on a TCP listener                                 |
| `back_timeout`                            | `u32` (seconds) | session-at-accept    | `30`                    | Max idle time on the backend socket, and of a backend connection that waits for its next request. After a WebSocket upgrade, the shorter of the two timeouts applies, as on a TCP listener                                |
| `connect_timeout`                         | `u32` (seconds) | session-at-accept    | `3`                     | Max time to establish a backend connection                                                                                                                   |
| `request_timeout`                         | `u32` (seconds) | session-at-accept    | `10`                    | Max time to send the head of an HTTP/1.1 request, which its bytes do not push out; also bounds the lingering close of an H1 connection answered before its request was received whole, or ahead of another one (RFC 9112 §9.6), and of an H2 connection after the final GOAWAY of a drain; one whose final GOAWAY carries an error code, or ends an idle connection, lingers at most 1 s and 256 KiB, never longer than this |
| `http_answers`                            | file paths      | next H2 request / H1 connection | built-in defaults       | The listener's pages, one `--answer-<status> <path>` flag each: 301, 401, 404, 408, 413, 421, 429, 502, 503, 504 and 507. Each one replaces the page that the listener was created with. A client of the command socket can also patch the 400, and every status of the `answers` map. Per-cluster `answer_503` overrides are preserved. |
| `sozu_id_header`                          | `string`        | next H2 request / H1 connection | `"Sozu-Id"`             | Correlation header name (RFC 9110 §5.1 token; reject empty or containing CR/LF/colon/space)                                                                  |
| `forwarded_headers`                       | enum            | next H2 request / H1 connection | `both`                  | `both` \| `x_forwarded` \| `rfc7239` \| `none` — forwarding header family added to requests (see "Forwarding headers")                                       |
| `elide_client_forwarding_headers`         | `bool`          | next H2 request / H1 connection | `false`                 | Remove the client's `X-Forwarded-Proto`, `-Port`, `-Host`, `X-Real-IP` and correlation header, and their `_` spellings, instead of trusting them (see "Headers a client sends to pose as a proxy") |
| `elide_x_real_ip`                         | `bool`          | next H2 request / H1 connection | `false`          | Remove the client's `X-Real-IP` (see "`X-Real-IP` injection and anti-spoof elision"). Patched through the command socket: `sozu listener http\|https update` has no flag for it |
| `send_x_real_ip`                          | `bool`          | next H2 request / H1 connection | `false`          | Add an `X-Real-IP` with the address of the client. Patched through the command socket, like `elide_x_real_ip` |
| `h2_max_rst_stream_per_window`            | `u32` (≥ 1)     | per-connection setup | `2000`                  | RST_STREAM flood cap — CVE-2023-44487, CVE-2019-9514                                                                                                         |
| `h2_max_ping_per_window`                  | `u32` (≥ 1)     | per-connection setup | `2000`                  | PING flood cap — CVE-2019-9512                                                                                                                               |
| `h2_max_settings_per_window`              | `u32` (≥ 1)     | per-connection setup | `1000`                  | SETTINGS flood cap — CVE-2019-9515                                                                                                                           |
| `h2_max_empty_data_per_window`            | `u32` (≥ 1)     | per-connection setup | `2000`                  | Empty DATA flood cap — CVE-2019-9518                                                                                                                         |
| `h2_max_continuation_frames`              | `u32` (≥ 1)     | per-connection setup | `20`                    | CONTINUATION flood cap — CVE-2024-27316                                                                                                                      |
| `h2_max_glitch_count`                     | `u32` (≥ 1)     | per-connection setup | `2000`                  | Cumulative protocol-anomaly budget                                                                                                                           |
| `h2_max_window_update_stream0_per_window` | `u32` (≥ 1)     | per-connection setup | `2000`                  | Unsolicited stream-0 WINDOW_UPDATE flood cap (two per DATA frame sent are not counted)                                                                       |
| `h2_max_rst_stream_lifetime`              | `u64` (≥ 1)     | per-connection setup | `200000`                | Floor of the received RST_STREAM cap (also needs the resets after a response or on a closed stream to exceed the streams a backend answered) — CVE-2023-44487           |
| `h2_max_rst_stream_abusive_lifetime`      | `u64` (≥ 1)     | per-connection setup | `1000`                  | Floor of the pre-response RST_STREAM cap (also needs the pre-response resets, received plus provoked, to exceed the streams a backend answered) — Rapid Reset signature |
| `h2_max_rst_stream_emitted_lifetime`      | `u64` (≥ 1)     | per-connection setup | `10000`                 | Floor of the peer-provoked server-emitted RST_STREAM cap (also needs the pre-response resets, received plus provoked, to exceed the streams a backend answered) — CVE-2025-8671 |
| `h2_stream_refusal_percent`               | `u32`           | per-connection setup | `50`                    | Share of the pre-response RST_STREAM cap's floor at which new streams get `REFUSED_STREAM`. `0` disables; `100` or more never refuses. |
| `h2_initial_connection_window`            | `u32`           | per-connection setup | `16777216`              | Connection receive window advertised to the peer (bytes, RFC 9113 §6.9.2); not enforced on inbound DATA                                                      |
| `h2_max_concurrent_streams`               | `u32` (≥ 1)     | per-connection setup | `100`                   | `SETTINGS_MAX_CONCURRENT_STREAMS`                                                                                                                            |
| `h2_stream_shrink_ratio`                  | `u32` (≥ 2)     | per-connection setup | `2`                     | Stream-slot Vec shrink threshold                                                                                                                             |
| `h2_max_header_list_size`                 | `u32` (≥ 1)     | per-connection setup | `65536`                 | HPACK decoded header budget, announced in `SETTINGS_MAX_HEADER_LIST_SIZE` and enforced. `0` refuses every request.                                           |
| `h2_max_header_table_size`                | `u32` (≥ 1)     | per-connection setup | `65536`                 | HPACK dynamic table size cap (`SETTINGS_HEADER_TABLE_SIZE`)                                                                                                  |
| `h2_max_header_fields`                    | `u32` (≥ 1)     | per-connection setup | `128`                   | Materialized header fields per HEADERS/trailers block, cookie crumbs included (RFC 9113 §8.2.3); also the H1 chunked request trailer bound. `0` refuses every request. |
| `h2_stream_idle_timeout_seconds`          | `u32`           | per-connection setup | `max(30, back_timeout)` | Per-stream idle timeout (slow-multiplex Slowloris defence). When unset, inherits `back_timeout` floored at 30 s, and a silent stream has the time of its backend connections on top (46.5 s with the defaults, see "The default stream idle timeout"); set explicitly to cap below `back_timeout`. |
| `h2_stream_read_grace_seconds` | `u32` | per-connection setup | `1` | How long an HTTP/2 stream may stay past its deadline until what its peers already sent is read (see "Streams past their deadline"). `0` = judged at once. At most `h2_stream_idle_timeout_seconds`, or 30 when that is unset. |
| `h2_graceful_shutdown_deadline_seconds`   | `u32`           | per-connection setup | `5`                     | Forced-close deadline after `GOAWAY(NO_ERROR)` on soft-stop. `0` = wait forever.                                                                             |
| `drain_timeout_seconds`                   | `u32` (seconds) | at soft stop         | `0` for WebSocket, `5` for idle HTTP/1.1 | How long a WebSocket session keeps forwarding, and an HTTP/1.1 connection between two requests stays open, after a soft stop; `0` closes both at once. Read while the soft stop runs, so it applies to sessions already open, those that are draining included (see "Draining TCP and WebSocket sessions on soft stop") |

#### HTTP-only fields

| Field                 | Type   | Mutability class  | Default | Notes                                                                                                                                                  |
| --------------------- | ------ | ----------------- | ------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `h2c_prior_knowledge` | `bool` | session-at-accept | `false` | Serve cleartext HTTP/2 to connections that open with the HTTP/2 preface (see "HTTP/2 over cleartext (h2c) by prior knowledge"); `false` answers it 400. |

#### HTTPS-only fields

| Field                | Type       | Mutability class | Default             | Notes                                                                                                                                     |
| -------------------- | ---------- | ---------------- | ------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `alpn_protocols`     | `string[]` | per-handshake    | `["h2","http/1.1"]` | Rebuilds the rustls `ServerConfig`. In-flight handshakes finish on the old config. Pass `--reset-alpn` on the CLI to restore the default. |
| `strict_sni_binding` | `bool`     | next H2 request / H1 connection | `true`              | Require `:authority`/`Host` covered by served cert SAN dNSName (RFC 6125 §6.4.3/6.4.4, CWE-346/CWE-444). When no certificate covers the SNI, the host must be the SNI itself. Miss → 421 (RFC 9110 §15.5.20). |
| `disable_http11`     | `bool`     | per-handshake    | `false`             | Drop clients that do not negotiate `h2` via ALPN                                                                                          |

The mTLS keys (`client_auth`, `client_ca_certificates`, `client_ca_crls`) change only together, through `client_auth_policy`. That field replaces the mode, the CAs and the CRLs in full, and is sent by `sozu reload` or by a client. The main process validates the new policy before it commits it. The patch travels on `UpdateHttpsListenerWithClientAuth`, which a worker that predates mutual TLS fails. A replacement can lower the policy, down to `none`, and it applies to new handshakes only. See [Refreshing CRLs and CAs](#refreshing-crls-and-cas).

#### TCP listeners

| Field             | Type            | Mutability class  | Default | Notes |
| ----------------- | --------------- | ----------------- | ------- | ----- |
| `public_address`  | `SocketAddr`    | session-at-accept | —       | Destination announced to the backends in the PROXY v2 header of a cluster with `send_proxy`; unset, the address the client connected to. On a listener that reads the ClientHello for SNI, the value is read once the backend is connected |
| `expect_proxy`    | `bool`          | session-at-accept | `false` |       |
| `proxy_protocol_trusted_sources` | `string[]` | session-at-accept | `[]` (any peer) | The peers allowed to send the PROXY protocol header; replaced whole, an empty list lets any peer in again. Requires `expect_proxy` |
| `front_timeout`   | `u32` (seconds) | session-at-accept | `60`    | Forms one idle timeout with `back_timeout`: a byte received from either side restarts both, and the shorter one closes the connection |
| `back_timeout`    | `u32` (seconds) | session-at-accept | `30`    | See `front_timeout`. To keep idle connections longer than 30 seconds, raise both |
| `connect_timeout` | `u32` (seconds) | session-at-accept | `3`     |       |
| `drain_timeout_seconds` | `u32` (seconds) | at soft stop | `0` | How long a TCP session keeps forwarding after a soft stop; `0` closes it at once. Read while the soft stop runs, so it applies to sessions already open, those that are draining included |

#### UDP listeners

Patched values apply to **new** flows; flows already in progress keep their
captured value. `address` and `active` are bind-only — change them with
`RemoveListener` + add.

| Field                  | Type            | Mutability class | Default | Notes                                                                 |
| ---------------------- | --------------- | ---------------- | ------- | --------------------------------------------------------------------- |
| `public_address`       | `SocketAddr`    | flow-at-admit    | —       | Destination announced to the backends in the PROXY v2 header of a cluster with `send_proxy_protocol`; unset, the bound address. With `proxy_protocol_every_datagram`, the next datagram of an open flow already carries the new value |
| `front_timeout`        | `u32` (seconds) | flow-at-admit    | `30`    | Client flow idle timeout                                              |
| `back_timeout`         | `u32` (seconds) | flow-at-admit    | `30`    | Upstream flow idle timeout                                            |
| `max_rx_datagram_size` | `u32` (bytes)   | flow-at-admit    | `1500`  | Clamped to the effective `buffer_size`                                |
| `max_flows`            | `u32`           | flow-at-admit    | `0`     | `0` = auto (~70% of soft RLIMIT_NOFILE, at most `max_connections`). A lowered cap closes no flow: new flows are dropped until the table is back down to it ([A full UDP flow table](#a-full-udp-flow-table)) |

### Examples

#### Tighten H2 flood thresholds under attack (CVE-2023-44487)

```bash
# Inspect current values first
sozu listener list

# Tighten the Rapid Reset budget on the HTTPS listener
sozu listener https update -a 0.0.0.0:8443 \
    --h2-max-rst-stream-per-window 500 \
    --h2-max-rst-stream-abusive-lifetime 250

# Confirm the new values are live
sozu listener list
```

Existing H2 connections continue with their original thresholds. New connections
opened after the patch acknowledge see the tighter limits.

#### Toggle `disable_http11` to enforce H2-only mode

```bash
# Require all clients to negotiate h2 via TLS ALPN
sozu listener https update -a 0.0.0.0:8443 --disable-http11

# Revert — allow HTTP/1.1 fallback again
sozu listener https update -a 0.0.0.0:8443 --enable-http11
```

The existing HTTP/1.1 sessions in progress are not disrupted; only new TLS
handshakes that omit `h2` from their ALPN offer are refused after the patch.

#### Rebrand the correlation header

```bash
# Rename "Sozu-Id" to "X-Edge-Id" organisation-wide
sozu listener http  update -a 0.0.0.0:80   --sozu-id-header "X-Edge-Id"
sozu listener https update -a 0.0.0.0:8443 --sozu-id-header "X-Edge-Id"
```

New connections use the new header name at once, and an open HTTP/2 connection
uses it from its next request on. An HTTP/1.1 connection opened before the patch
keeps `Sozu-Id` until it closes.

### Observability

The main process writes what became of an update in its audit log, at `info!`
level and in the `Command(...)` layout. An update it accepts has two lines, one
when it is sent to the workers and one when they have answered; an update it
refuses has one. A failure is a line with `result=err`, whose `error_code` and
`fanout` tell where it failed: no metric counts the failures alone. See
[`observability.md`](observability.md#control-plane-audit-trail) for the full
format.

Each of these lines also publishes a `LISTENER_UPDATED` event on the
`SubscribeEvents` bus, which carries the address of the listener, and counts once
in a metric of the main process:

| Metric                          | Incremented for each audit line of |
| ------------------------------- | ---------------------------------- |
| `config.http_listener_updated`  | `sozu listener http update`        |
| `config.https_listener_updated` | `sozu listener https update`       |
| `config.tcp_listener_updated`   | `sozu listener tcp update`         |
| `config.udp_listener_updated`   | `sozu listener udp update`         |

The same bus carries `EventKind::ClusterRecovered` (proto tag 29) on the
`AllDown → Available` transition for any cluster that previously emitted
`EventKind::NoAvailableBackends`. Subscribers that already track the all-down
event get the recovery side for free without polling
`cluster.available_backends`.

#### Access-log `message` field on timeout

When a timeout ends a request, the `message` field of its access log is a fixed
token that names the timeout, so that dashboards and log rules can tell which
side was late without reading the HTTP status:

| Token                            | Trigger | Status seen by client |
| -------------------------------- | ------- | --------------------- |
| `client_timeout`                 | Frontend timer of an HTTP/1.1 connection that waits for a request: its head did not arrive whole within `request_timeout`, or a kept-alive connection sent nothing for `front_timeout`. An HTTP/2 connection that waits for a request is closed without an access log | `408 Request Timeout` |
| `client_timeout_during_response` | Frontend timer while the request waits on a backend that has sent no response byte, including while the connections to the backends fail over; or while part of the response waits for a client that takes none of it | `504 Gateway Timeout`, or a cut response once it has started |
| `backend_timeout`                | Backend timer on an established backend connection before any response byte arrived (a connection still being established fails over to another backend instead, see `max_connection_attempts`) | `504 Gateway Timeout` |
| `backend_response_timeout`       | Backend timer after the response started. No answer can replace a response under way: HTTP/2 resets the stream with `RST_STREAM(INTERNAL_ERROR)`, HTTP/1.1 closes the connection | a cut response |
| `H2::IdleTimeout`                | An HTTP/2 stream moved no byte in either direction for `h2_stream_idle_timeout_seconds`, or for the longer default ("The default stream idle timeout") | `RST_STREAM(CANCEL)` |
| `H2::WindowStall`                | An HTTP/2 client kept its receive window closed on a response for `h2_stream_idle_timeout_seconds`, `max(30, back_timeout)` when it is unset | `RST_STREAM(CANCEL)` |

Every other HTTP request has a message too, which says how it ended:

| Message                         | Meaning |
| ------------------------------- | ------- |
| `H1::Complete`, `H2::Complete`  | The response has been written, whether a backend sent it or Sōzu answered itself (301, 401, 404, 503...). Read the status to tell a success from a failure |
| `H1::Upgrade`                   | The client has the `101` of an upgrade; the tunnel that follows logs its own line when it ends |
| `H1::Interim`                   | The backend was lost behind an interim response (`1xx`), and the connection closes without a final one |
| `H2::ResetFrame`                | The client reset the stream |
| `H2::Reset`                     | Sōzu reset the stream, for a request it refuses for example |
| `session close`                 | The client connection closed, or was closed, before the end of the response |
| `silent_close`                  | A `redirect = "silent_close"` frontend refused the request. The status is `444`, which never reaches the wire: the client gets a closed connection or an `RST_STREAM(CANCEL)` |

A TCP session has one line, at its end, and so has the tunnel that follows a
WebSocket upgrade. The line has no message when the client or the backend ended
the session by closing its connection. Any other end has one, and is logged as an
error:

| Message                                             | Meaning |
| --------------------------------------------------- | ------- |
| `session close`                                     | Sōzu was told to end the session, by a soft stop or by `sozu cluster close-sessions` for example |
| `frontend socket timeout`, `backend socket timeout` | Neither side sent a byte for `front_timeout`, or for `back_timeout`: the shorter one ends the session |
| `frontend socket error`, `front socket read error`, `front socket write error` | The connection of the client broke, on a reset for example |
| `back socket read error`, `back socket write error` | The connection of the backend broke |
| `backend connect timeout`                           | TCP only. The backend did not accept the connection within `connect_timeout` |
| `no backend available`                              | TCP only. No backend of the cluster can take a connection. The line names the last one that failed, if any |
| `backend connection attempts exhausted`             | TCP only. `max_connection_attempts` connections to the backends failed |
| `per-client connection limit reached`               | TCP only. The client is at `max_connections_per_ip` or `max_connections_per_subnet` |
| `too many open sessions`                            | TCP only. The worker has no room for a connection to a backend |
| `session loop limit reached`                        | The session kept the worker busy and moved nothing: a bug of Sōzu, whose log then holds the state of the session |

A TCP client that Sōzu refuses before it may call a backend has no line:
`proxy_protocol.errors` counts those with a wrong PROXY header, and
`tcp.sni_preread.rejected.*` those with a wrong or late ClientHello.

#### Backend health checks

You can optionally configure active health checks for backends: an HTTP
probe (the default) or a TCP connect probe. See
[health_checks.md](./health_checks.md) for full details. Upgrade the main
process and every worker, and use the new `sozu` CLI, before setting
`mode = "TCP"` or `accepted_statuses`: an older Sōzu ignores both and probes
`GET <uri>` accepting only 2xx. The same holds for `port`, and for `method`: an
older Sōzu ignores them, probes the backend's data port and sends a `GET`. An older
Sōzu refuses an order with `tls = true`. An
older `sozu` refuses a configuration file that has a key it does not know.

```toml
[clusters.NameOfYourCluster.health_check]
mode = "HTTP"             # or "TCP": healthy iff the TCP connection is established
uri = "/health"           # HTTP mode only (default: "/")
# method = "HEAD"         # HTTP mode only: "GET" (default) or "HEAD"
interval = 10
timeout = 5
healthy_threshold = 3
unhealthy_threshold = 3
expected_status = 0       # 0 = any 2xx; exclusive with accepted_statuses
# accepted_statuses = ["200-399", "404"]  # codes, ranges, "2xx" classes or "any"
# port = 9090             # probe this port on the backend's IP (default: the data port);
#                         # refused when a backend of the cluster has a `unix_path`

# Both modes: probe inside TLS. "HTTP" then sends an HTTPS request, and "TCP" needs
# the TLS handshake to complete.
# tls = true
# sni = "app.internal"    # the DNS name the certificate must be valid for, also sent as
#                         # SNI and Host (default: verify the IP address of each backend)
# ca_file = "/etc/sozu/backends-ca.pem"   # authorities to trust (default: the ones of
#                         # the system, see health_checks.md)
# verify = "none"         # accept any certificate; refused with ca_file and headers
# alpn = "h2"             # HTTP mode: "h2" or "http/1.1" (default: as `http2` says)

# HTTP mode: custom request headers, sent in this order. The configuration holds
# a reference to the value, never the value: parsing it does not open
# `value_file`. Use an absolute path.
# [[clusters.NameOfYourCluster.health_check.headers]]
# name = "Authorization"
# value_file = "/run/secrets/sozu-probe-authorization"
```

##### Custom request headers

`[[clusters.<id>.health_check.headers]]` is a repeatable table with exactly two
keys, both strings: `name`, the header name, and `value_file`, the path of the
file holding its value. There is no inline `value` key, and an unknown key is
refused. The headers are sent in declaration order; the rules are:

- at most 32 headers; names are RFC 9110 tokens, unique when compared
  case-insensitively; names starting with `:` and `Host`, `Connection`,
  `Keep-Alive`, `Proxy-Connection`, `Transfer-Encoding`, `Content-Length`, `TE`,
  `Trailer`, `Upgrade` and `Expect` are reserved and refused;
- `HTTP` mode only: the headers of a `TCP` health check are refused, and those of a
  check with `verify = "none"`;
- two distinct size limits: the headers (name + value + 4 bytes each) sum to at
  most 8192 bytes, and the HTTP/2 header block of the h2c probe (pseudo-headers,
  URI and headers) fits in 16384 bytes;
- the request is sent in clear, unless the health check has `tls = true`
  ([Probes inside TLS](./health_checks.md#probes-inside-tls));
- the file is read as is, except for one final `LF` and the `CR` right before
  it; no other whitespace is trimmed, and a value that begins or ends with a
  space or a tab, or holds a control byte, is refused.

Only the ordered `name` and `value_file` reference lives in the configuration,
kept as written, never a literal value: parsing the configuration validates the
names and opens no `value_file`, so use absolute paths. The hardened main
process may read a configured `value_file` into protected memory before it forks
or launches the workers; the typed capability query that precedes any read of a
header value, from a file or standard input, is a guarantee of the `sozu` CLI, not of this startup path. The fingerprint and the epoch below are produced by the main process, so
a configuration file never carries them, and the saved state never carries a
`value_file` path. A value is never carried by `SetHealthCheck`: it travels in a
protected request, for example
`sozu cluster health-check set --header-file NAME=PATH`, which first checks that
the main process and every worker support it. See
[health_checks.md § Custom request headers](./health_checks.md#custom-request-headers)
for the file and standard-input forms, the capability check, cold restarts and
upgrades.

What the state and the queries carry for a header is its name and its
fingerprint, in sending order:

```json
{ "name": "Authorization", "fingerprint": "sozu-hc-hmac-sha256:v1:<epoch>:<tag>" }
```

`<epoch>` is 32 lowercase hexadecimal digits naming the key of the main process
that made the fingerprint; `<tag>` is the full HMAC-SHA256, 64 lowercase
hexadecimal digits, of the header name and value. The key is generated by each
cold start and is never written anywhere, so an authoritative saved state
restored by a new process holds fingerprints of a foreign epoch: that health
check sends no probe, and counts `health_check.missing_secret`, until the values
are provided again with a complete ordered match. A saved state is authoritative
at startup, on reload and for `LoadState`, `RemoveCluster` included: for a
cluster it adds, removes or rewrites, a foreign or stale epoch cannot activate a
value by carrying the same cluster name, and the same-name `value_file` entry of
the configuration cannot resurrect a removed health check. The values come back
with `sozu reload`, when the configuration file declares the headers and the rest of the
reload succeeds, or with
`--header-file` and the exact ordered headers; the saved state never contains
them. A value never appears in the saved state, in a query response, in a log line
or in `Debug` output.

##### Fail-open and fail-closed

When the health checks mark **every** backend of a cluster down, primary and
backup tiers alike, Sōzu fails open by default: it routes to the backends whose
status is `Normal` and whose retry policy allows a try, health ignored, and
counts each such decision in `backends.fail_open`. That is right when the
probe itself may be wrong — a shared dependency of the health endpoint is down
while the backends still serve.

When the health check is authoritative — a sealed Vault cluster, a database
primary in recovery, a service drained for maintenance — forwarding only
produces slow or misleading failures. Set `fail_open = false` on the cluster
([#1986](https://github.com/sozu-proxy/sozu/issues/1986)):

```toml
[clusters.vault]
protocol  = "http"
fail_open = false                 # default true

[clusters.vault.health_check]
uri = "/v1/sys/health"
```

| `fail_open` | Every backend marked down |
|---|---|
| unset, `true` | Route to the backends anyway (historical behaviour), counted in `backends.fail_open`. |
| `false` | Select nothing: an HTTP request is answered `503`, a TCP connection is closed, a new UDP flow is not admitted. No backend is contacted. Each refusal is counted in `backends.fail_closed`. |

- **Recovery is immediate**: the first selection after a probe marks one
  backend up again routes to it. Requests are not retried while refused.
- **Backups still count**: a healthy backup is not the fail-open regime, so
  `false` keeps routing to it while the primaries are down.
- **Shuffle sharding**: with `shard_mode = "STRICT"` a cluster that fails open
  does so inside the client's shard only; `false` skips that too, and the
  refusal also counts `backend.shard.exhausted`. With `"FALLBACK"` there is no
  fail-open anywhere: the spill-over still takes a healthy backend outside the
  shard, and refuses when there is none.
- **Only the health check decides**: a backend held only by its retry policy
  (connection failures, see "Backend connection failover") is refused whatever
  the setting, since fail-open respects the back-off; `backends.fail_closed`
  counts only the refusals that `fail_open = true` would have routed.
- **Connections already open** keep their backend: a keep-alive HTTP/1.1
  connection or an HTTP/2 connection to a backend can carry further requests of
  the same client connection, and an admitted UDP flow stays pinned until its
  idle timeout. Health checks steer new selections only.
- The refusal is logged once per episode (`warn!` "fail-closed: all backends
  unhealthy, refusing …", `info!` on recovery); the counter is the per-request
  signal. The cluster's `NoAvailableBackends` event and
  `cluster.no_available_backends` counter fire as for any outage.

Unset, a cluster fails open, except a UDP cluster whose legacy
`[clusters.<id>.udp.health] fail_open` is set: that value applies while the
cluster key is unset (see "UDP clusters"). The setting is hot: an `AddCluster`
(a reload, `sozu cluster add`) applies it from the next selection, and one that
omits it restores the default. From the CLI:
`sozu cluster add … --no-fail-open` (or `--fail-open`). `sozu cluster list`
shows the effective value in its `fail_open` column.

## Metrics

Sōzu reports its own state to another network component through a `UDP` socket.
The main process and the workers are responsible to send their states. We
implement the [statsd](https://github.com/b/statsd_spec) protocol to send
statistics. Any service that understands the `statsd` protocol can then gather
metrics from Sōzu.

### Architecture

Metrics are collected via thread-local storage macros (`count!`, `gauge!`,
`gauge_add!`, `time!`, `incr!`, `decr!`) and dispatched to two drains:

- **Local drain**: Accumulates metrics in-memory with HDR histograms for latency
  percentiles. Queried via the CLI (`sozu metrics get`).
- **Network drain**: Sends metrics over UDP using the statsd protocol. Supports
  both plain dotted format and InfluxDB-style tagged format.

Metric types:

| Type    | Macro                      | StatsD suffix | Description                                                                                                                                         |
| ------- | -------------------------- | ------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| Counter | `count!`, `incr!`, `decr!` | `\|c`         | Monotonically increasing. Network drain: zeroed after each successful UDP send (per-interval delta). Local drain: cumulative since worker start.    |
| Gauge   | `gauge!`, `gauge_add!`     | `\|g`         | Snapshot value (absolute or delta). Last-value-wins; never automatically reset.                                                                     |
| Time    | `time!`                    | `\|ms`        | Latency in milliseconds. Local drain stores an HDR histogram (`Histogram<u64>`, sigfig=3); samples accumulate since worker start.                   |

Metrics have three scopes:

- **Proxy-level**: Global to the worker (no cluster or backend context)
- **Cluster-level**: Tagged with a `cluster_id`
- **Backend-level**: Tagged with both `cluster_id` and `backend_id`

### Configure metrics

In your `config.toml`, you can define the address and port of your external
service by adding:

```toml
[metrics]
address = "127.0.0.1:8125"
# use InfluxDB's statsd protocol flavor to add tags
# tagged_metrics = false
# metrics key prefix
# prefix = "sozu"
# cardinality knob — defaults to "cluster" (preserves historical behaviour)
# detail = "cluster"
```

`address` is on IPv4 or on IPv6, as in `"[2001:db8::1]:8125"`. Sōzu starts and
serves even when no route leads to the collector: the log says so, the counters
and the gauges wait, and they leave once the collector can be reached.

Metrics are sent at most once per second per key (if updated). Cluster/backend
metrics that have not been updated for 10 minutes are automatically dropped from
the network drain, except a gauge that is not zero, such as
`connections_per_backend` while a backend keeps its connections.

A name says which process sends the metric: `sozu.WRK-00.<key>` for the first
worker, `sozu.MAIN.<key>` for the main process, or the tag `origin=WRK-00` or
`origin=MAIN` with `tagged_metrics = true`. The main process sends the
`config.*` counters, the `configuration.*` gauges and the `events_socket.*`
metrics.

The id of a cluster or of a backend is a part of the name, or a tag. The
characters that statsd gives a meaning (`:`, `|`, `@`, `#`, `,`, `=`, spaces and
line breaks) are written `_` there. So a backend without a `backend_id` of its
own, whose id is `<cluster>-<number>-<ip>:<port>`, is sent as
`<cluster>-<number>-<ip>_<port>`. Only the network drain does this: the local
drain keeps the ids as they are.

A datagram holds whole lines and at most 502 bytes, unless one line is longer.
On Linux, a worker keeps up to 16 kB of lines in memory and sends them in
batches; the main process, which has few, sends each line at once. A worker that
ends a soft stop and a main process that stops send the last values of their
metrics first. While the collector refuses datagrams or the socket buffer is
full, a line that does not fit is refused whole. A counter or a gauge then stays
pending and is written again on a later turn of the event loop; the timing samples
queued at that moment are dropped.

#### Metrics scopes (local CLI vs network drain)

- The **network drain** (StatsD UDP) sends per-second deltas; counters are
  zeroed after each successful send. On `RemoveCluster` / `RemoveBackend`,
  the drain immediately drops the cluster's `cluster_metrics`,
  `backend_metrics`, and queued `MetricLine` entries — any unsent statsd
  interval for the cluster is discarded (no final flush). Without an
  explicit `RemoveCluster`, the existing 10-minute idle GC still applies, except
  to a gauge that is not zero.
- The **local drain** (queryable via `sozu metrics`) is **cumulative since
  worker start** for both `proxy_metrics` and per-cluster /
  per-backend `cluster_metrics`. There is no implicit hourly reset.
  Operators reset it explicitly with `sozu metrics clear`, which wipes
  everything (counts, gauges, histograms, proxy-wide and per-cluster, AND
  the master-process `main_metrics` aggregator).
- Per-cluster local-drain entries are dropped on `RemoveCluster` /
  `RemoveBackend` so the keyspace is bounded by the live configuration. A
  backend row is keyed by backend id alone, so `RemoveBackend` drops it only
  once no backend of that id remains in the cluster at any address.
- A remove then add of the same cluster id creates a new internal metrics
  incarnation. In-flight HTTP, WebSocket and TCP sessions retain the
  incarnation they were routed to, so their late cluster/backend emissions
  cannot update the replacement's rows even when backend id and address are
  reused. At `cluster` and `backend` detail, the incarnation check rejects
  those old labelled events. At `process` and today's `frontend` detail, they
  still contribute to the intentional worker aggregate after label removal,
  so a late decrement balances its earlier increment. Metrics emitted
  directly without cluster labels remain independent. A live `AddCluster`
  update, disabling and re-enabling collection, and `sozu metrics clear`
  preserve the current incarnation.
- Implication for dashboards: counters in `sozu metrics` output are
  monotonic. Charts must compute `rate()` / `irate()` rather than treat
  successive snapshots as windowed counts. Histograms accumulate every
  sample since worker start, so percentiles in the CLI snapshot are
  lifetime values, not windowed.

#### Merged value of a gauge

`sozu metrics get`, `sozu top` and the Prometheus connector show one value for
all the workers. Counters and histograms are added, and a percentile is the
highest of the workers. A gauge is added too, except these:

| Gauge                                                                                                       | Merged value                                                    |
| ----------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------- |
| `slab.usage_percent`, `slab.accept_threshold_percent`, `buffer.usage_percent`, `client.connections_percent` | the highest: the fullest worker                                 |
| `cluster.total_backends`                                                                                    | the highest: every worker has the same backends                 |
| `cluster.available_backends`, `health_check.healthy_backends`, `backend.available`                          | the lowest: the worker that finds the fewest backends available |
| `tls.cert.min_expires_at_seconds`                                                                           | the lowest: the first certificate to expire                     |
| `process.uptime_seconds`                                                                                    | the lowest: the worker started last                             |

A worker that has not given a gauge yet does not count. `server.live` and
`accept_queue.backpressure` are `0` or `1` on each worker, so their merged value
is the number of workers that accept traffic, or whose accept gate is closed.
A worker counts the available backends of a cluster again when it routes a request
to it, when a health check ends and when the configuration changes. Without a
health check, a worker that receives no request for the cluster keeps its last
value, so a merged `0` can come from that worker alone.
`sozu metrics get --workers` shows the value of each worker, and the network
drain sends the metrics of each worker unmerged.

#### Cardinality knob (`metrics.detail`)

Mirrors HAProxy's `extra-counters` opt-in: operators choose the lowest level
that satisfies their dashboards so the StatsD keyspace stays bounded. The level
filters the `(cluster_id, backend_id)` labels at emission time — both the local
CLI drain and the network drain see the same filtered labels, so dashboards stay
consistent.

Each level is a SUPERSET of the previous one:

| Level      | Behaviour                                                                                                                                                                                                                          | Use when                                                                                                   |
| ---------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------- |
| `process`  | Both `cluster_id` and `backend_id` are dropped — proxy-only counters.                                                                                                                                                              | The smallest possible keyspace; dashboards aggregate everything at the worker level.                       |
| `frontend` | Same as `process` today. Reserved for the per-listener (frontend) counters that are tracked as a follow-up — operators can opt in already, the value is just stored on `ServerMetricsConfig.detail` and applied on every emission. | Forward-compatible config that picks up per-listener counters when they ship without a config-file change. |
| `cluster`  | Keeps `cluster_id`, drops `backend_id`. **Default** — preserves the historical pre-knob behaviour.                                                                                                                                 | The current shape of every existing dashboard.                                                             |
| `backend`  | Keeps both labels. Highest cardinality.                                                                                                                                                                                            | Per-backend SLOs / hotspot debugging when the cluster has few backends.                                    |

At `process` and `frontend`, what Sōzu records for a cluster or a backend goes
to the metric of the proxy that has the same name: `requests` is then the total
over all the clusters. Four metrics have a value of the proxy at every level,
which stays as it is: `bytes_in`, `bytes_out`, `request_time` and
`service_time`. Four gauges say nothing there, because each cluster or backend
writes over the value of the others: `backend.available`,
`cluster.available_backends`, `cluster.total_backends` and
`health_check.healthy_backends`. Read those from `cluster` up.

Memory note for `Time` histograms: per-bucket counters are `Histogram<u64>`
(widened from `Histogram<u32>` to avoid saturation at sustained
high-RPS — `u32` saturates a single popular bucket in ≈72 minutes at
1 M samples/s in a 64-bit count). Memory footprint per Time histogram is
bounded by `hdrhistogram`'s sigfig=3 shape, roughly 16–32 KB per
histogram, doubled vs. the prior `u32` shape. With `cluster`-level
cardinality this multiplies by the number of live clusters × Time-key
distinct names; with `backend`-level, also by per-cluster backend count.
Plan capacity accordingly.

Filtering happens centrally in `Aggregator::receive_metric`
(`crates/proto/src/metrics/mod.rs`) via the pure helper `filter_labels_for_detail`,
unit-tested exhaustively across all four levels. Workers receive the level over
the SCM socket as a proto enum (`MetricDetail`); old binaries on either side
fall back to `cluster` so a mixed-version rollout keeps emitting the historical
metric shape.

The effective level is applied independently to each emission. A static
configuration change or runtime lease transition does not migrate or clear
metrics already stored under the previous label shape. Long-lived gauge
increments and decrements that straddle such a transition can therefore land
in different shapes by inspection of that emission-time policy; no separate
transition defect is asserted here. Cluster-incarnation filtering uses the
effective level at the time of the emission and does not add migration.

#### Runtime cardinality lease

Operators can elevate a worker's effective `metric_detail` for the lifetime of
an interactive session without rewriting `config.toml`. `sozu top` uses this
mechanism to enable `backend` detail while the TUI is attached, and reverts it
on exit. Other tooling (per-host scraper agents, ad-hoc debugging) can use the
same surface.

The lease is keyed by an operator-supplied `client_id` and stored on each
worker. The effective level is `max(configured, max(active leases))`, so a
lease never *lowers* the configured detail; it only elevates. A client MAY
renew its own lease at a lower level than its previous request — that is the
client voluntarily giving back cardinality it no longer needs, and the
effective level recomputes downward in response, same as any other apply;
it still never drops below the configured floor. When the last lease expires
(TTL pop) or is explicitly cleared, the effective level falls back to the
configured value.

The proto verb that exposes this surface is `SetMetricDetail` (request tag
`55`); the response shape is `MetricDetailStatus` carrying the master's
`(configured, effective, previous_effective)` triple plus a per-worker
`WorkerMetricDetailStatus` map. When a worker refuses the order, or does not
answer in time, the response is a failure whose message says what each worker
answered, and the map holds the workers that took it: the lease lives on there
until it is cleared or expires. Every apply, clear, and TTL expiry emits an
audit-log event of kind `MetricDetailChanged` (`EventKind::METRIC_DETAIL_CHANGED`,
tag `30`) on the text and JSON sinks, with `lease_id=` and
`metric_detail_reason=` as dedicated columns so operator-supplied strings
cannot smuggle a forged adjacent column.

Server-side caps and defaults (all defined in `crates/proto/src/metrics/mod.rs`):

| Knob                          | Default | Cap      | Notes                                                                                                                                                                                                                                                                                                                              |
| ----------------------------- | ------- | -------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ttl_seconds`                 | `60`    | `300`    | Lease lifetime. The TUI renews every `ttl/2` seconds; on TUI crash the lease self-expires within `ttl` plus the worker's 5 s janitor cadence and its 1 s poll timeout, with no further command. The master rejects out-of-range TTLs before fan-out so a buggy or malicious request cannot N×amplify worker-side rejections.                                                                            |
| `LEASE_TABLE_CAP`             | —       | `64`     | Maximum number of simultaneous leases per worker. Renewals of existing entries always succeed; only new inserts are subject to this cap. Mitigates the CWE-770 vector where a misbehaving client rolls `client_id` faster than expiry.                                                                                              |
| `LEASE_CLIENT_ID_MAX_BYTES`   | —       | `64`     | Maximum `client_id` length. Operator tooling should pick a stable identifier (the TUI uses `top:<pid>:<8-hex>`); arbitrary user input must be capped at this length before submission.                                                                                                                                              |

Trust model: the lease records the connecting peer's PID and master session
ULID (from `SO_PEERCRED` on Linux). Subsequent `clear` requests are
authorised against the apply-time binding — a different operator on the same
host cannot clear another operator's lease even if they guess the
`client_id`. Pre-binding callers and platforms without `SO_PEERCRED` degrade
to "binding unknown" → accept any clear. Clients NEVER set the peer fields
themselves; the master populates them from the `ClientSession` before
fan-out.

Reversibility: leases self-expire, so a crashed dashboard does not leave a
worker permanently emitting at elevated cardinality. The audit-log trail
records every transition; SOC tooling can reconstruct the cardinality
posture of every worker at any point in time without polling.

Renewals are not state transitions — `SetMetricDetail` is deliberately
*not* in the systemd `RELOADING=1` / `READY=1` bracket set, so a long-lived
TUI session does not flap the unit state. The audit-log event remains the
authoritative trail for cardinality changes.

#### StatsD wire format

**Untagged** (default, `tagged_metrics = false`):

```
sozu.WRK-00.http.requests:1|c
sozu.WRK-00.cluster.my-cluster.http.errors:0|c
sozu.WRK-00.cluster.my-cluster.backend.backend-1.backend_response_time:125|ms
```

**Tagged** (InfluxDB format, `tagged_metrics = true`):

```
sozu.http.requests,origin=WRK-00,version=1.1.0:1|c
sozu.cluster.http.errors,origin=WRK-00,version=1.1.0,cluster_id=my-cluster:0|c
sozu.backend.backend_response_time,origin=WRK-00,version=1.1.0,cluster_id=my-cluster,backend_id=backend-1:125|ms
```

### Available metrics

Sōzu emits the following metrics via statsd. All metrics are emitted by both
HTTP/1.1 and HTTP/2 code paths unless noted otherwise. The prefix (default
`sozu`) is omitted from metric names below.

#### Infrastructure

| Metric                                | Type    | Scope            | Description                                                                                                                                                                                                                                                              |
| ------------------------------------- | ------- | ---------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `panic`                               | counter | proxy            | Worker thread panicked (logged before crash)                                                                                                                                                                                                                             |
| `configuration.clusters`              | gauge   | proxy            | Number of configured clusters                                                                                                                                                                                                                                            |
| `configuration.backends`              | gauge   | proxy            | Number of configured backend servers                                                                                                                                                                                                                                     |
| `configuration.frontends`             | gauge   | proxy            | Number of configured frontends                                                                                                                                                                                                                                           |
| `client.connections`                  | gauge   | proxy            | Active frontend connections, counted from accept whether or not the client has sent anything |
| `client.connections_max`              | gauge   | proxy            | Configured `max_connections`. Renamed from `client.max_connections`                                                                                                                                                                                                      |
| `client.connections_percent`          | gauge   | proxy            | Percentage of `max_connections` in use. Renamed from `client.connections_percentage`                                                                                                                                                                                     |
| `connections.rejected_per_cluster_ip` | counter | cluster, backend | HTTP/HTTPS request answered with 429 because the per-(cluster, source-IP or subnet) connection limit was reached; a TCP session that limit closes is not counted. Labels carry `cluster_id` and `backend_id` (always empty: rejected before backend selection).          |
| `slab.entries`                        | gauge   | proxy            | Session slab allocator slots used, those of listeners, of UDP flows and of backend connections at rest included                                                                                                                                                                                                               |
| `slab.listener_entries`               | gauge   | proxy            | Slab slots held by listeners (HTTP, HTTPS, TCP and UDP), each from its `AddListener` to its `RemoveListener`. They are reserved on top of the capacity sized for connections and are not charged to the accept gate, so both percentages below leave them out, as they do the slot of each UDP flow (`udp.active_flows`) and of each backend connection at rest (`backend.pool.idle`) |
| `slab.capacity`                       | gauge   | proxy            | Physical slab capacity: at least `10 + slab_entries_per_connection * max_connections`, plus listener headroom grown in powers of two. Session-driven growth and listener headroom are both retained as high-water allocations until the worker exits                      |
| `slab.usage_percent`                  | gauge   | proxy            | `(slab.entries - slab.listener_entries - udp.active_flows - backend.pool.idle) * 100 / (10 + slab_entries_per_connection * max_connections)`: the share of the room sized for connections in use. The slots of listeners, of UDP flows and of backend connections at rest are left out, so a worker serving no connection reads close to 0 however many listeners it holds |
| `slab.accept_threshold_percent`       | gauge   | proxy            | `(slab.entries - slab.listener_entries - udp.active_flows - backend.pool.idle) * 100 / (10 + 2 * max_connections)`. Charts proximity to the `at_capacity()` accept gate, which closes at 100 % and can do so while `slab.usage_percent` still shows headroom (the room sized for connections is larger when `slab_entries_per_connection > 2`). The slots of listeners, of UDP flows and of backend connections at rest are not charged to the gate |
| `process.uptime_seconds`              | gauge   | proxy            | Seconds since the worker started. Captured once in `Server::new`; never reset on hot upgrade (the new worker starts its own counter)                                                                                                                                     |
| `server.live`                         | gauge   | proxy            | `1` while the worker accepts traffic, `0` once a graceful shutdown is requested. Mirrors Envoy `server.live` semantics — L4 health checks (HAProxy / cloud LBs) can poll this gauge to drain a worker before the OS-level termination signal lands                       |
| `server.drain.tcp_sessions`           | gauge   | proxy            | TCP sessions a soft-stopped worker keeps forwarding under their listener's `drain_timeout_seconds`. Set on every soft-stop pass, to `0` once the last one is gone; absent until the worker is soft-stopped                                                                 |
| `server.drain.websocket_sessions`     | gauge   | proxy            | WebSocket sessions (HTTP and HTTPS listeners) a soft-stopped worker keeps forwarding under their listener's `drain_timeout_seconds`. Set like `server.drain.tcp_sessions`                                                                                              |
| `server.drain.http1_sessions`         | gauge   | proxy            | HTTP/1.1 connections between two requests (HTTP and HTTPS listeners) a soft-stopped worker leaves open under their listener's `drain_timeout_seconds`, 5 seconds when it is not set. Set like `server.drain.tcp_sessions`                                             |
| `buffer.in_use`                       | gauge   | proxy            | Buffers currently checked out of the buffer pool. Renamed from `buffer.number`                                                                                                                                                                                           |
| `buffer.capacity`                     | gauge   | proxy            | Configured buffer pool capacity                                                                                                                                                                                                                                          |
| `buffer.usage_percent`                | gauge   | proxy            | `buffer.in_use * 100 / buffer.capacity`                                                                                                                                                                                                                                  |
| `zombies`                             | counter | proxy            | Zombie sessions detected and removed                                                                                                                                                                                                                                     |

#### Accept queue

| Metric                                                | Type    | Scope | Description                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| ----------------------------------------------------- | ------- | ----- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `accept_queue.connections`                            | gauge   | proxy | Sockets waiting in the accept queue                                                                                                                                                                                                                                                                                                                                                                                                              |
| `accept_queue.backpressure`                           | gauge   | proxy | `1` when the accept gate closes (max connections reached, slab at capacity, or the buffer pool unable to back one more session), `0` when accepting again |
| `accept_queue.wait_time`                              | time    | proxy | How long a socket waited in the accept queue (ms)                                                                                                                                                                                                                                                                                                                                                                                                |
| `accept_queue.timeout`                                | counter | proxy | Sockets that timed out in the accept queue and were closed                                                                                                                                                                                                                                                                                                                                                                                       |
| `accept_queue.saturated_seconds`                      | counter | proxy | Incremented at 1 Hz while `SessionManager::can_accept` is `false`. Distinguishes "queue spent N seconds at max" from "queue briefly hit max" — the binary `accept_queue.backpressure` gauge collapses that duration                                                                                                                                                                                                                              |
| `listener.accepted.total`                             | counter | proxy | Sockets accepted by the worker, all listeners combined                                                                                                                                                                                                                                                                                                                                                                                           |
| `listener.accepted.tcp`                               | counter | proxy | Sockets accepted on TCP listeners                                                                                                                                                                                                                                                                                                                                                                                                                |
| `listener.accepted.http`                              | counter | proxy | Sockets accepted on HTTP listeners                                                                                                                                                                                                                                                                                                                                                                                                               |
| `listener.accepted.https`                             | counter | proxy | Sockets accepted on HTTPS listeners                                                                                                                                                                                                                                                                                                                                                                                                              |
| `listener.connection_capped`                          | counter | proxy | Accepted sockets dropped unserved by `create_sessions` because the worker was full and no eviction made room: `SessionManager::check_limits` returned `false` (max connections reached or slab at capacity), or the buffer pool had fewer than two buffers free. Once per dropped socket. A socket served after eviction made room is not counted, nor one kept queued for the next event-loop turn because no silent session from an earlier turn was left to evict and some accepted during the current turn were |
| `client.connect.per_source.bucket_000` … `bucket_255` | counter | proxy | Per-accept counter bucketed by masked source subnet. Source IPs are masked to /24 (IPv4) or /48 (IPv6) and hashed (`DefaultHasher`) into 256 fixed buckets. The bucket noise is intentional: `incr!` requires `&'static str` keys, and a per-IP counter would be unbounded under SYN flood (OWASP A05, NIST SP 800-92). Operators wanting per-IP attribution should pair these counters with structured access logs or a downstream rate-limiter |
| `sessions.evicted`                                    | counter | proxy | Sessions force-closed to make room for a new connection when the worker is full, or for the request of one already accepted when the pool lacks its buffers, among those that hold what it lacks (a connection, a slab slot or pool buffers): sessions whose client has sent nothing (counted again in `sessions.evicted_silent`) whatever `evict_on_queue_full` says, then, with `evict_on_queue_full = true` only and once no silent session is left but the few new ones it spares, the least recently active ones. A worker that stops closes none of these, but all the idle HTTP/1.1 connections that it had left open (`drain_timeout_seconds`). Counts the distinct sessions each eviction round closed |
| `sessions.evicted_silent`                             | counter | proxy | The part of `sessions.evicted` that were sessions whose client had not sent a byte since it was accepted (no PROXY header, ClientHello, h2c preface or request), on an earlier event-loop turn. Evicted first, oldest first, with `evict_on_queue_full` on or off, save the few new ones that this option spares when it is on. A plain TCP session never counts as silent (its backend may speak first); one waiting for a PROXY header or a ClientHello to preread does. A steady rise means connections that hold a slot and send nothing (sozu-proxy/sozu#1960) |

The accept-loop telemetry above does **not** label by listener address. `incr!`
requires `&'static str` keys, and listener addresses can be added or removed at
runtime via the control plane — labelling by address would either require
runtime `Box::leak` of unbounded strings or a fixed bucket cap. We chose the
per-protocol breakdown (3 keys + aggregate) instead. Operators needing
per-listener-address attribution should run distinct workers per listener or
correlate via access logs.

#### Cluster availability

Per-cluster signals that pair the existing `EventKind::NoAvailableBackends` with
`EventKind::ClusterRecovered`. Latched on `BackendList` so the log + counter +
event fire exactly once per `Available` ↔ `AllDown` transition, not once per
request. Empty clusters (`total == 0`) emit the gauges but never log a
transition — avoids spam during cluster bootstrap when backends are still being
registered.

| Metric                          | Type    | Scope   | Description                                                                                                                                                                                                                                                                                   |
| ------------------------------- | ------- | ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `cluster.available_backends`    | gauge   | cluster | Backends currently passing the availability predicate (`status == Normal && health.is_healthy() && !retry_policy.is_down()`). Updated on every routing decision and every health-check tick                                                                                                   |
| `cluster.total_backends`        | gauge   | cluster | Backends configured for the cluster, regardless of state. Pairs with `cluster.available_backends` so dashboards can compute health ratios per cluster                                                                                                                                         |
| `cluster.no_available_backends` | counter | cluster | Incremented exactly once per `Available → AllDown` transition. Pairs with the existing `EventKind::NoAvailableBackends` event and the `error!` log line `cluster X: all N backends are down`                                                                                                  |
| `cluster.available_recovered`   | counter | cluster | Incremented exactly once per `AllDown → Available` transition. Pairs with `EventKind::ClusterRecovered` (proto tag 29) and the `info!` log line `cluster X: backends recovered (i/N available)`                                                                                               |
| `backend.available`             | gauge   | backend | `1` when the backend passes `is_available()` (health + retry policy + status), else `0`. Emitted when the health check, the `udp.health` prober or passive detection takes the backend out or lets it back, and when removing the health check resets a backend that a probe had marked DOWN. It always gives the whole verdict: a backend that passes its health check again stays at `0` until a success at its cluster's `observe` level, if failures there took it out too, and the other way round. Not per-request, so the cardinality cost is bounded by transition frequency |

The `health_check.healthy_backends` gauge is now labelled with `cluster_id`;
prior emissions overwrote each other across clusters because the unlabelled key
collapsed every cluster's value into a single bucket.

##### Works without an active health check

The tracker is driven by **both** the data-plane connect path and the active
health-check tick. Clusters that have **not** configured a
`[clusters.<id>.health_check]` block still see the full `cluster.*` and
`backend.available` surface — transitions are detected through the per-backend
retry policy as TCP connect attempts succeed or fail.

- Every TCP connect failure on the data path (`crates/proto/src/tcp.rs`,
  `crates/proto/src/protocol/mux/mod.rs`) calls `Backend::retry_policy.fail()`, arming an
  exponential-backoff window. After `max_tries` consecutive failures (default
  `6`) the policy reports `is_down() == true`. When every backend in the cluster
  reaches that state, the next routing call observes
  `available == 0 && total > 0`, flips the cell to `AllDown`, and emits the
  `error!` log line + `cluster.no_available_backends` counter +
  `EventKind::NoAvailableBackends` event.
- Every successful TCP connect calls `Backend::retry_policy.succeed()`, which
  clears `is_down()` immediately. The success arm of the routing call then
  re-evaluates and flips the cell back to `Available`, emitting the `info!` log
  line + `cluster.available_recovered` counter + `EventKind::ClusterRecovered`
  event.

Backends in the brief `WAIT` window (post-fail, pre-budget-exhaustion) are
intentionally counted as `available` because the predicate is
`!retry_policy.is_down()`, not `Backend::can_open()`. This avoids flapping
`AllDown ↔ Available` when every backend happens to be in a 1-second backoff at
the same instant. The `WAIT` state is transient by design; the cluster is still
healthy from the operator's perspective, just briefly throttled. Only budget
exhaustion (`current_tries >= max_tries`) drives the cell to `AllDown`.

Configuring an active health check on top of the data-plane signal adds a second
observation cadence — useful when a cluster is idle (no requests, so no passive
observations) but you still want timely up/down detection — but is not required
for the per-cluster availability surface to function.

#### Event loop

| Metric            | Type | Scope | Description                              |
| ----------------- | ---- | ----- | ---------------------------------------- |
| `epoll_time`      | time | proxy | Time spent in `epoll_wait`/`kqueue` (ms) |
| `event_loop_time` | time | proxy | Total event loop iteration time (ms)     |

#### Protocol state

These gauges track how many sessions are in each protocol phase. A session
transitions through phases (e.g., Expect → TLS Handshake → HTTPS → WSS).

| Metric                      | Type  | Scope | Description                                           |
| --------------------------- | ----- | ----- | ----------------------------------------------------- |
| `protocol.proxy.expect`     | gauge | proxy | Sessions expecting a PROXY protocol header            |
| `protocol.proxy.send`       | gauge | proxy | Sessions sending a PROXY protocol header to a backend |
| `protocol.proxy.relay`      | gauge | proxy | Sessions relaying a PROXY protocol header             |
| `protocol.tls.handshake`    | gauge | proxy | Sessions in TLS handshake (HTTPS only)                |
| `protocol.http`             | gauge | proxy | Active HTTP sessions                                  |
| `protocol.https`            | gauge | proxy | Active HTTPS sessions                                 |
| `protocol.tcp`              | gauge | proxy | Active TCP proxy sessions                             |
| `protocol.ws`               | gauge | proxy | Active WebSocket sessions (over HTTP)                 |
| `protocol.wss`              | gauge | proxy | Active WebSocket sessions (over HTTPS)                |
| `websocket.active_requests` | gauge | proxy | Active WebSocket requests (HTTP + HTTPS)              |

A session enters a phase's gauge only once the move cannot fail any more, and
leaves it exactly once, when it moves on or closes. A connection refused for
lack of buffers (the pool cannot back the first stream) builds no session and
raises no gauge. A TLS handshake whose upgrade is refused for the same reason
stays in `protocol.tls.handshake` until its session closes, and leaves it then,
once.

#### Request lifecycle

| Metric                 | Type    | Scope                   | Description                                                                                                                                                                                                                    |
| ---------------------- | ------- | ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `http.requests`        | counter | proxy, cluster, backend | Total HTTP requests received (incremented when headers are fully parsed)                                                                                                                                                       |
| `http.active_requests` | gauge   | proxy                   | Currently in-flight requests                                                                                                                                                                                                   |
| `http.e2e.http11`      | counter | proxy                   | Completed HTTP/1.1 request/response cycles                                                                                                                                                                                     |
| `http.e2e.h2`          | counter | proxy                   | Completed HTTP/2 request/response cycles                                                                                                                                                                                       |
| `http.errors`          | counter | proxy, cluster, backend | Requests that got no complete answer: an HTTP/2 stream reset by the client or by Sōzu, or an HTTP/1.1 connection closed after a parse error or behind a response that its backend cut. The answers Sōzu makes itself count in `http.<status>.errors` instead. Labels are filtered centrally per `metrics.detail`: `process` / `frontend` collapse to a proxy-wide counter, `cluster` (default) attributes per cluster, `backend` keeps the per-backend split |
| `tcp.requests`         | counter | proxy                   | TCP proxy connection requests                                                                                                                                                                                                  |

#### Byte counters

| Metric           | Type    | Scope | Description                          |
| ---------------- | ------- | ----- | ------------------------------------ |
| `bytes_in`       | counter | proxy | Bytes received from frontend clients |
| `bytes_out`      | counter | proxy | Bytes sent to frontend clients       |
| `back_bytes_in`  | counter | proxy | Bytes received from backend servers  |
| `back_bytes_out` | counter | proxy | Bytes sent to backend servers        |

Those of a cluster or of a backend that are also named `bytes_in` and `bytes_out`
count the other side, what Sōzu receives from the backends and sends to them: see
[Backend metrics](#backend-metrics-per-clusterbackend).

#### Timing / latency

These are recorded as HDR histograms locally (queryable as percentiles: p50,
p90, p99, p99.9, p99.99, p99.999, p100) and sent as `|ms` values over StatsD.

| Metric                    | Type | Scope            | Description                                                    |
| ------------------------- | ---- | ---------------- | -------------------------------------------------------------- |
| `request_time`            | time | proxy, cluster   | Total request time: first byte received to last byte sent (ms) |
| `service_time`            | time | proxy, cluster   | Internal processing time excluding backend I/O (ms)            |
| `backend_response_time`   | time | cluster, backend | Time from backend connection to last response byte (ms)        |
| `backend_connection_time` | time | cluster, backend | TCP connection establishment time to backend (ms)              |
| `backend_header_time`     | time | cluster, backend | Time from backend connection to response headers parsed (ms)   |
| `frontend_matching_time`  | time | cluster          | Cluster/frontend route matching time (ms), except for a frontend that [several clusters share](#sharing-the-requests-of-a-frontend-between-clusters) |
| `regex_matching_time`     | time | proxy            | Regex evaluation time for path-based routing (ms)              |

#### Response status classes

Incremented for each response, whether a backend sent it or Sōzu answered itself.
It counts under the cluster and the backend of the request, and for the whole
proxy when the request has none, such as the 404 of an unknown host.
Buckets are emitted for every response with a status; per-code counters below
are emitted in addition to the bucket for the eighteen short-listed codes Sōzu
either generates as a default answer or that operators routinely chart. Status
codes outside that list contribute only to their bucket so the metric keyspace
stays bounded.

| Metric                                                            | Type    | Scope            | Description                                                        |
| ----------------------------------------------------------------- | ------- | ---------------- | ------------------------------------------------------------------ |
| `http.status.1xx`                                                 | counter | cluster, backend | 1xx informational responses                                        |
| `http.status.2xx`                                                 | counter | cluster, backend | 2xx success responses                                              |
| `http.status.3xx`                                                 | counter | cluster, backend | 3xx redirection responses                                          |
| `http.status.4xx`                                                 | counter | cluster, backend | 4xx client error responses                                         |
| `http.status.5xx`                                                 | counter | cluster, backend | 5xx server error responses                                         |
| `http.status.other`                                               | counter | proxy            | Non-standard status codes                                          |
| `http.status.none`                                                | counter | proxy            | Responses without a status code                                    |
| `http.status.200` / `201` / `204`                                 | counter | cluster, backend | Common 2xx success codes (in addition to `http.status.2xx`)        |
| `http.status.301` / `302` / `304`                                 | counter | cluster, backend | Common 3xx redirect/cache codes (in addition to `http.status.3xx`) |
| `http.status.400` / `401` / `403` / `404` / `408` / `413` / `429` | counter | cluster, backend | Common 4xx client-error codes (in addition to `http.status.4xx`)   |
| `http.status.500` / `502` / `503` / `504` / `507`                 | counter | cluster, backend | Common 5xx server-error codes (in addition to `http.status.5xx`)   |

#### Default answer / error responses

Incremented when Sōzu generates a default error response instead of proxying. An
answer given while the request has no cluster counts for the whole proxy: no
frontend matches, or the frontend itself refuses or redirects. Once the request
has a cluster, and then a backend, the answer counts under them instead, as far
as [`metrics.detail`](#cardinality-knob-metricsdetail) keeps them.

| Metric                                 | Type    | Scope | Description                                                                                                              |
| -------------------------------------- | ------- | ----- | ------------------------------------------------------------------------------------------------------------------------ |
| `http.301.redirection`                 | counter | proxy, cluster | 301 Moved Permanently: `https_redirect` of a cluster, counted under it, or `RedirectPolicy::Permanent` of a frontend, counted for the proxy |
| `http.302.redirection`                 | counter | proxy | 302 Found (`RedirectPolicy::Found` — UA may rewrite POST → GET)                                                          |
| `http.303.redirection`                 | counter | proxy | 303 See Other (`RedirectPolicy::SeeOther` — followed with a GET)                                                         |
| `http.307.redirection`                 | counter | proxy | 307 Temporary Redirect (`RedirectPolicy::TemporaryRedirect` — method MUST be preserved)                                  |
| `http.308.redirection`                 | counter | proxy | 308 Permanent Redirect (`RedirectPolicy::PermanentRedirect` — method MUST be preserved)                                  |
| `http.redirect_template.compile_error` | counter | proxy | Operator-supplied per-frontend `redirect_template` failed to compile at request time; the listener default fired instead |
| `http.400.errors`                      | counter | proxy, cluster, backend | 400 Bad Request (cannot parse hostname)                                                                                  |
| `http.rewritten_path_refused`          | counter | proxy | Request answered 400 because the path its frontend's `rewrite_path` produced does not start with `/` once an empty path or a query alone is given its `/`, carries a segment named `.` or `..` (`%2e`-encoded included, the name ending at `;`, `%3b` or `#`) before its first `?`, or holds a CR, LF, NUL or SP byte; see "Frontend redirect, URL rewrite, and custom headers". Also counted in `http.400.errors` |
| `http.rewritten_host_refused`          | counter | proxy | Request answered 400 because the host its frontend's `rewrite_host` produced is not `host[:port]`: a name of ASCII letter, digit, `-` and `_` labels (at most 253 bytes) or a bracketed IPv6 literal, then an optional port 1..=65535; see "Frontend redirect, URL rewrite, and custom headers". Also counted in `http.400.errors` |
| `http.401.errors`                      | counter | proxy | 401 Unauthorized                                                                                                         |
| `http.403.errors`                      | counter | proxy | 403 Forbidden (a `redirect = "answer"` frontend with `answer_status = 403`)                                              |
| `http.404.errors`                      | counter | proxy | 404 Not Found (no matching cluster)                                                                                      |
| `http.408.errors`                      | counter | proxy | 408 Request Timeout                                                                                                      |
| `http.413.errors`                      | counter | proxy | 413 Payload Too Large (the head of an HTTP/1.1 request does not fit in `buffer_size`)                                    |
| `http.421.errors`                      | counter | proxy | 421 Misdirected Request (the request names a host that the certificate of its connection does not cover, see `strict_sni_binding`) |
| `http.500.errors`                      | counter | proxy | 500 Internal Server Error (a `redirect = "answer"` frontend with `answer_status = 500`)                                  |
| `http.502.errors`                      | counter | proxy, cluster, backend | 502 Bad Gateway                                                                                                          |
| `http.503.errors`                      | counter | proxy, cluster, backend | 503 Service Unavailable (no backend available, or `max_connection_attempts` spent on failed connections)                 |
| `http.504.errors`                      | counter | proxy, cluster, backend | 504 Gateway Timeout                                                                                                      |
| `http.507.errors`                      | counter | proxy, cluster, backend | 507 Insufficient Storage (the head of a response of an HTTP/1.1 backend does not fit in `buffer_size`)                   |
| `http.other.errors`                    | counter | proxy | Non-standard error response code (mux path only)                                                                         |

#### Parse errors

| Metric                                      | Type    | Scope | Description                                                                                                                                                                                     |
| -------------------------------------------- | ------- | ----- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `http.frontend_parse_errors`                 | counter | proxy | Frontend request parsing failures (malformed HTTP/1.1, an HTTP/1.1 head that does not fit in `buffer_size`, or HPACK decode errors in HTTP/2)                                                  |
| `http.frontend.transfer_encoding_smuggling`  | counter | proxy | H1 request rejected (400) for ambiguous `Transfer-Encoding` framing: more than one non-elided `Transfer-Encoding` header, or one that lists `chunked` more than once (e.g. `chunked, chunked`), or one in an HTTP/1.0 request, or one whose final coding is not `chunked` (e.g. `chunked, gzip`), or one present without kawa adopting chunked framing (RFC 9110 §7.6 / RFC 9112 §6.1; #726). Whitespace around a coding is not ambiguity — kawa >= 0.7.1 excludes it from the field value (RFC 9112 §5), so `chunked\t` frames as chunked and is forwarded canonically rather than counted here |
| `http.frontend.content_length_invalid`      | counter | proxy | H1 request rejected (400) by Sōzu's own check because its forwarded `Content-Length` value is not `1*DIGIT` — e.g. `+5`, which kawa 0.7.1 framed as 5 and forwarded verbatim (RFC 9110 §8.6 / RFC 9112 §6.3; #1652). Since kawa 0.7.2 the parser refuses such a value first, so the request is still answered 400 but this counter stays at zero unless kawa regresses (defense in depth). A leading-zero value such as `005` is `1*DIGIT` and is not counted. Also counted in `http.frontend_parse_errors` |
| `http.frontend.request_target_fragment`     | counter | proxy | H1 request rejected (400) before routing because its request-target carries a `#`, in any form: `/panel#`, `/a?b#c`, `http://host/panel#`, `http://host#/x`. RFC 9112 §3.2 leaves the fragment out of a request-target; routed raw, `/panel#` missed an `EQUALS`, an anchored `REGEX` or a `REGEX_PATH` rule for `/panel` and reached a broader frontend of the same host without its `required_auth` or deny. A percent-encoded `%23` is not a fragment and is not counted. The HTTP/2 counterpart is `h2.headers.rejected.invalid_path`. Also counted in `http.frontend_parse_errors` |
| `http.frontend.connect_method`              | counter | proxy | H1 request rejected (400) before routing because its method is `CONNECT`, in any case. `CONNECT` asks for a tunnel (RFC 9110 §9.3.6) and Sōzu sets up none: the request used to be forwarded as any other, to the cluster its authority routed to, and the backend's answer relayed as an ordinary response. The HTTP/2 counterpart is `h2.headers.rejected.connect_method`. Also counted in `http.frontend_parse_errors` |
| `http.backend_parse_errors`                  | counter | proxy | Backend response parsing failures, the HTTP/1.1 head that does not fit in `buffer_size` included                                                                                               |
| `http.trailer.field_limit_exceeded`       | counter | proxy | H1 chunked requests refused because their trailer section carried more fields than the listener's `h2_max_header_fields`, elided fields included (#1701). One increment per request; the request is answered 400, or its response cut if the backend already started it |
| `http.trailer.forbidden_field_elided`     | counter | proxy | Trailer fields elided from an H1 chunked request because RFC 9110 §6.5.1 keeps their name out of trailers: framing, routing, request modifiers, authentication, content processing or connection-specific fields, the list `TRAILER_FORBIDDEN_FIELDS` (#1701); or because their line also reads as a request line, such as `X-Note: /page HTTP/1.1`. One increment per field; the request is still forwarded. The H2 frontend counts the same drop in `h2.trailer.forbidden_field_elided` |
| `http.trailer.spoof_vector_elided`          | counter | proxy | Trailer fields elided from an H1 chunked request because their name is a forwarding header a trailer must not carry — `X-Real-IP`, `X-Forwarded-For`, `Forwarded`, `X-Request-Id`, `X-Forwarded-Proto`, `X-Forwarded-Port` or `X-Forwarded-Host`, in any case (RFC 9110 §6.5.1; #1689). One increment per field; the request is still forwarded. The H2 frontend counts the same drop in `h2.trailer.spoof_vector_elided` |
| `http.backend.content_length_invalid`       | counter | proxy | H1 backend response discarded and answered 502 by Sōzu's own check because its `Content-Length` value is not `1*DIGIT` (RFC 9112 §6.3; #1652). Since kawa 0.7.2 the parser refuses such a response first — still 502 — so this counter stays at zero unless kawa regresses (defense in depth). Also counted in `http.backend_parse_errors` |
| `http.backend.unsolicited_upgrade`          | counter | proxy | H1 backend `101 Switching Protocols` refused and answered 502 because the request Sōzu forwarded did not ask for an upgrade: not HTTP/1.1, no `Upgrade` field offering a protocol other than h2c, or no `upgrade` option in `Connection` (RFC 9110 §7.8). A 101 whose own `Upgrade` lists h2c counts too, even when the request asked, because it can only answer an h2c offer and Sōzu never forwards one (h2c smuggling). A 101 to a request that asked counts too when it names no protocol (no `Upgrade` field, or one with no element), names one that is not a token with an optional `/version` token (`"h2c"`, `h2c;q=1`), or names one the request did not offer, since a server MUST send `Upgrade` and MUST NOT switch to a protocol the client did not indicate (RFC 9110 §7.8): each protocol is compared by its name before any `/version`, ASCII case-insensitively, against the first eight distinct names the `Upgrade` lines of the request offer as forwarded, after the h2c strip and the operator's request edits. RFC 2817's `Upgrade: TLS/1.0, HTTP/1.1` answering a `TLS/1.0` offer counts, since `HTTP` was not offered. A backend that answers with the offered protocol and keeps reading HTTP is not detected: path-scoped access control in front of a backend that can be made to answer 101 must also live in the backend. A request from an HTTP/2 client never asks, since HTTP/2 has no 101 (RFC 9113 §8.6), so a backend's 101 to one always counts. Honouring it would pipe the client's later requests to that backend unrouted. The backend connection is closed. Also counted in `http.backend_parse_errors`. A defence-in-depth check that no response is expected to reach also counts here: should a 101 ever be written to an HTTP/1.1 client for a request that did not ask, the client connection is closed instead of tunnelled, with no 502 |

#### Backend health

| Metric                              | Type    | Scope            | Description                                                                                                                                                                                                                                                                                                                            |
| ----------------------------------- | ------- | ---------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `backend.connections`               | gauge   | proxy            | Open backend connections, those at rest included (`backend.pool.idle`) |
| `connections_per_backend`           | gauge   | cluster, backend | Open connections to this backend, those at rest included |
| `backend.up`                        | counter | cluster, backend | Backend marked as healthy (after successful connection, a success at its cluster's `observe` level, or the health check lifting a passive mark)                                                                                                                                                                                        |
| `backend.down`                      | counter | cluster, backend | Backend marked as unhealthy (retry policy triggered: its cluster's `error_limit` reached)                                                                                                                                                                                                                                              |
| `backend.passive.errors.connect`    | counter | cluster, backend | Failed backend connections counted toward the cluster's `error_limit`. A failed connection inside an open back-off window is not counted. See "Passive failure detection". |
| `backend.passive.errors.layer4`     | counter | cluster, backend | `observe = layer4` or `layer7`: established backend connections that were reset, reported a socket error, or died while a request on them still waited for its response. |
| `backend.passive.errors.layer7`     | counter | cluster, backend | `observe = layer7`: 5xx responses a backend sent. A 5xx Sōzu answers itself (502, 503, 504) is never counted. |
| `backend.passive.marked_down`       | counter | cluster, backend | `on_error = mark_down`: backends taken out of selection until their health check passes. Each one is also a `backend.down`, unless the backend was down already when its cluster switched to `mark_down`. |
| `backend.connections.error`         | counter | cluster, backend | Backend connections that failed to establish: failed at once, refused, timed out on `connect_timeout`, or reporting a socket error once dialled. Each one feeds the backend's retry policy. See "Backend connection failover".                                                                                                                         |
| `backend.connect.retries_exhausted` | counter | cluster, backend | Per-request backend connection attempt budget (`max_connection_attempts`, 5 by default, overridable per cluster) was exhausted. Emitted once per event at the TCP, HTTP/1, and HTTP/2-mux gates. Alert on this counter's rate instead of grepping `WARN` / `ERROR` logs — the underlying log line is `warn!` since the condition is peer-driven backpressure, not a Sōzu invariant break. |
| `backends.fail_open`                | counter | proxy            | A selection found no backend able to take a connection (every backend marked down by its health check) and routed to a `Normal` backend whose retry policy allows a try anyway. The `warn!` fires once per episode; this counter is the per-request signal. See "Fail-open and fail-closed". |
| `backends.fail_closed`              | counter | proxy            | A selection refused because the cluster sets `fail_open = false`: every backend was marked down by its health check, and fail-open would have routed to one of them. HTTP answers 503, TCP closes, UDP admits no flow. Not counted when the retry policy holds every backend too, since fail-open would refuse as well. See "Fail-open and fail-closed". |
| `backend.shard.spillover`           | counter | cluster          | Shuffle sharding `FALLBACK`: a selection found no backend of the client's shard able to take a connection and chose one outside the shard (a fail-open pick that lands back inside the shard is not counted). See "Shuffle sharding". |
| `backend.shard.exhausted`           | counter | cluster          | Shuffle sharding `STRICT`: a selection found no backend of the client's shard able to take a connection and chose none (HTTP 503, TCP close, UDP flow not admitted). See "Shuffle sharding". |
| `backend.max_connections.skipped`   | counter | cluster          | Per-backend connection caps: a selection left out at least one backend at its `max_connections` and selected another backend (a sticky client moved off its full backend counts too). See "Per-backend connection caps". |
| `backend.max_connections.exhausted` | counter | cluster          | Per-backend connection caps: every backend that could take a connection was at its `max_connections`, so the selection chose none (HTTP 503, TCP close). Not a health event: no backend is marked down and the cluster does not fail open. See "Per-backend connection caps". |
| `backend.retry.stale_upstream`      | counter | cluster, backend | A request written onto an HTTP/1.1 backend connection that had served before, and that then closed without answering, was sent again on a new connection instead of being answered `502 Bad Gateway`. Labelled with the **stale** backend — the one that did not answer. One client request can increment this more than once, when its backend is at `max_connections`. See "Stale-upstream retry" below, which covers how to read a rate that tracks the request rate. |
| `backend.unsolicited_data`          | counter | cluster, backend | An HTTP/1.1 backend connection closed because its backend sent bytes that no request asked for: past the end of a response, or while the connection was at rest. HTTP/1.1 matches a response to its request by position alone, so those bytes would have answered the next request written to the connection; RFC 9112 §9.2 forbids reading them as a response, and Sōzu closes the connection and dials the next request a new one. Labelled with the backend that sent them. Zero on a healthy backend. A rate here means a backend whose responses are mis-framed (a body after a `HEAD` or `304` head, a `Content-Length` shorter than the body), or that can be made to emit a second response (response splitting, a request-smuggling bug of its own). Each one also logs a `warn!` line (`H1 backend sent bytes …`). A backend that closes an idle connection is not counted, and neither is one that first writes the `408 Request Timeout` some servers send on a connection they time out: that connection is closed the same way, with a `debug!` line. A lower bound: a connection its backend has already closed is not examined, so stray bytes followed at once by the backend's own close are counted only when the poller reported them before the close. |
| `backend.retry.captures_armed`      | gauge   | proxy            | Request captures currently armed for a stale-upstream replay, summed over every live stream of this worker. Ceiling 512. To read the capture heap the bound is `2 * gauge * buffer_size`, not `gauge * buffer_size` — the write path grows a capture with `Vec::reserve`, so a multi-write capture can allocate twice what it carries. See "Capture budget" below. |
| `backend.retry.captures_declined`   | counter | proxy            | An idempotent request written onto an HTTP/1.1 backend connection that had served before was not captured because 512 captures were already armed on this worker. Nothing was refused: the request proceeds un-replayable, and answers normally unless its upstream turns out to be stale. An **upper bound on lost retries, not a count of them** — most declined requests never needed the capture. Compare against `backend.retry.stale_upstream` before reading anything into its rate. Non-idempotent requests are never captured, so they never appear here. Only moves while `backend.retry.captures_armed` sits at the ceiling. |

#### Stale-upstream retry

An HTTP/1.1 backend connection at rest can be closed by its
peer at any time, and Sōzu may not have processed that event when the next
request is routed. The request is then written onto a dead socket, the read
returns EOF, and there is no response to forward.

Sōzu re-issues that request on a new connection, to a backend chosen by the load
balancer, instead of answering `502 Bad Gateway`. The retry is allowed only while **no
response byte has been received** — nothing was observed by the client, so
re-issuing is unobservable — and only when all of the following hold:

- the connection had served a request before, and is not a fresh dial. Sōzu
  cannot tell *why* the upstream went away — a connection that closed at rest, a backend
  that half-closed after processing the request, and one that crashed
  mid-request all arrive as the same EOF — so this is a policy that narrows
  the retry to the case where an unobserved idle close is plausible, not a
  diagnosis. A fresh dial has not been idle, so it is never re-issued;
- the method is idempotent (RFC 9110 §9.2.2): `GET`, `HEAD`, `PUT`, `DELETE`,
  `OPTIONS`, `TRACE`. `POST`, `CONNECT` and any method Sōzu does not
  recognise — including `PATCH` — are never re-issued. Those six spellings
  are matched **case-sensitively**, exactly as the routing `method` rule above
  is: a client sending `get` carries a method Sōzu does not recognise, so it
  is not replayable. That is deliberate — the origin receives the `get` bytes
  and is free to treat them as an extension method with side effects of its
  own, so re-issuing them would not be the no-op RFC 9110 §9.2.2 promises;
- the serialized request fits in one front buffer. The bound the code applies
  is the front kawa's `storage.capacity()` (`ConnectionH1::capture_request`,
  `crates/proto/src/protocol/mux/h1.rs`), not the configured `buffer_size` itself: a
  checked-out buffer holds *at least* `buffer_size` (default 16393 bytes), and
  the pool rounds the per-entry extra up to `align_of::<Entry>`, so that
  default yields 16400 bytes of usable capacity (`crates/proto/src/pool.rs`). A request
  larger than that is not re-issued.

The re-issued request is byte-identical to the first attempt, `Sozu-Id`
included, so one client request still produces one access-log line. Retries
consume the same per-request budget as connection attempts
(`max_connection_attempts`, 5 by default); exhausting it answers `503` and increments
`backend.connect.retries_exhausted`.

The re-issued request goes on a connection that was never used, and a request
lost on such a connection is not sent again, so `backend.retry.stale_upstream`
counts it once. One case is different: a backend at its `max_connections` may have no
new connection, so the request takes another one at rest there, and can be lost
again. With a budget of `n` attempts that is at most `n` increments for one client
request, of which at most `n - 1` replays are written to a backend. The counter
moves in `ConnectionH1::end_stream` and `ConnectionH2::end_stream`, before
`Router::plan_connect` can refuse the last one, and the `503` of an exhausted
budget follows.

When the backend chosen for the retry refuses the connection, or does not
accept it within `connect_timeout`, the request goes on to the next backend
within the same budget, like any request that no backend took. That failure is
counted by `backend.connections.error`, not by `backend.retry.stale_upstream`.

**Reading the counter.** It says "an upstream went away before answering", not
"the connection at rest was closed already". If its rate tracks the request rate, check the
backends' own error rate and restart/OOM history first. Backends dying
mid-request land on this counter too, and for them raising the keep-alive idle
timeout changes nothing. If the backends are healthy, their keep-alive idle
timeout is shorter than Sōzu's and should be raised — the retry is correct, but
it is costing a dial per request.

This is deliberately narrower than nginx's default `proxy_next_upstream error
timeout`, which also re-issues an idempotent request that failed on a freshly
dialled upstream, and narrower than HAProxy's opt-in `retry-on
empty-response`. There is no configuration knob: the conditions above are not
tunable, and neither is the capture budget below.

#### Capture budget

Capturing a request costs memory that no `max_buffers` accounting sees. The
captures are plain allocations on the global allocator, deliberately NOT taken
from the buffer pool: pooling them would turn "we decline to retry, and the
client gets the `502` it would have got anyway" into "we refuse new sessions
with `503` and park frontends", under exactly the memory pressure the bound
exists to manage.

**What bounds it without a ceiling.** A capture can exist only on a live
request stream, and `Stream::new` takes exactly two `BufferSource::checkout` calls, each served by the worker's `Pool`, so
no more than `max_buffers / 2` captures can be armed at once. The capture heap
is therefore `(max_buffers / 2) * buffer_size` — about **8.2 MB carried** at
the defaults (`max_buffers` 1000, `buffer_size` 16393), and up to twice that
allocated for the `Vec` reason set out below. The obvious
`max_connections * buffer_size` estimate gives ~160 MB and is wrong by a factor
of 20: `max_buffers` does not permit 10000 concurrent requests. Reaching 160 MB
needs `max_buffers` raised to about 20000. That relationship is also stated on
the `max_buffers` row of the configuration table above, because it is where an
operator sizing that value will be looking.

**The ceiling.** `MAX_ARMED_REPLAY_CAPTURES` (`crates/proto/src/protocol/mux/stream.rs`)
caps the captures one worker holds armed at once at **512**. It is a constant,
not a configuration key: the value it wants is "high enough not to bite at the
stock defaults", the ceiling is a memory-safety bound rather than a tuning
knob, and `backend.retry.captures_declined` is the operational signal for the
case where it does bite. Sōzu states this class of bound as a constant
elsewhere too — `MIN_PENDING_RST_STREAMS`.

512 is chosen against the arithmetic above. The defaults can produce at most
500 concurrent captures, which fits under it, so a stock deployment replays
exactly what it replayed before the ceiling existed. What the ceiling removes
is the growth: the capture heap stops tracking `max_buffers` and becomes a
constant, where before it grew linearly with it.

**The size of that constant.** 512 captures carry at most `512 * 16400` ≈
**8.4 MB** at the defaults, and may have **allocated up to twice that, ≈16.8
MB**. Size RSS against the larger figure. The factor of two is real and is
part of the bound: `ConnectionH1::capture_request` grows a capture with
`Vec::reserve`, which allocates `max(2 * old_capacity, required)`, while the
guard beside it bounds the capture's *length* — not its capacity — by
`storage.capacity()`. Measured on this tree at the defaults, a single
16393-byte write gives `len 16393 / capacity 16393`, while writes of
`[8192, 8192, 9]` give `len 16393 / capacity 32768`. A request written in one
pass, the common case, costs the smaller figure.

**The budget counts captures, not bytes**, and that is still a memory bound
rather than a proxy for one, because each capture is independently bounded: a
write that would carry one past its front kawa's `storage.capacity()` drops it
whole (`ConnectionH1::capture_request`), the HAProxy rule stated above. The `Vec`
slack loosens the constant by a factor of two; it does not make it depend on
`max_buffers` again, which is the property the ceiling exists to deliver.

**Only idempotent requests are captured.** A capture for a non-idempotent
request could never be spent — the method veto above would refuse the replay —
so `Stream::arm_upstream_replay` does not take one, and does not spend a
budget slot on it. Without that, a workload of many POSTs would fill the
budget with charges no replay could ever use: at 80% POST only about one slot
in five would be spendable, and `backend.retry.captures_armed` sitting at 512
would tell an operator nothing about why.

**Past the ceiling nothing is refused.** `Stream::arm_upstream_replay` installs
no buffer, `backend.retry.captures_declined` is incremented, and the request
proceeds un-replayable; if its upstream then turns out to be stale it answers
the same `502 Bad Gateway` it answered before the retry existed. No session is
refused, no frontend parks, and no request fails *because of* the ceiling.

**Reading `backend.retry.captures_declined`.** It is an *upper bound* on lost
retries, not a count of them. It counts requests left un-replayable; the great
majority of those get a normal answer from an upstream that was never stale and
would never have used the capture. Only the fraction that then hits the
stale-connection race becomes a `502` the ceiling turned into a lost retry. Compare
its rate against `backend.retry.stale_upstream`, which is how often that race
actually fires on this worker, before reading anything into it.

The budget is per worker. A Sōzu worker is a single event-loop thread with its
own buffer pool, which is the same scope `max_buffers` has, so an `N`-worker
deployment's capture heap is at most `N * 2 * 512 * buffer_size` exactly as its
pool footprint is `N * max_buffers * buffer_size`.

#### Backend pool

These metrics are about the connections that the requests share, see "Shared
backend connections". `IdleBackends`
(`crates/proto/src/protocol/mux/idle_backends.rs`) has those at rest, and
`Router::backends` (`crates/proto/src/protocol/mux/router.rs`) those that a session
uses. A request takes the first of these that leads to the backend chosen for it:

1. An HTTP/2 connection of its session with room for a stream
   (`SETTINGS_MAX_CONCURRENT_STREAMS`, or the default limit until the backend has
   sent its SETTINGS): the one with the fewest streams, and the lowest token on a tie.
2. The connection at rest that came back last. Those that came back first then
   close first.
3. A new one.

The order never depends on a hash, so the same events give the same choice
(sozu-proxy/sozu#1338).

| Metric                          | Type    | Scope | Description |
| ------------------------------- | ------- | ----- | ----------- |
| `backend.pool.hit`              | counter | proxy | A request went on a connection that was already open: one of its session, or one at rest that any client of the worker left |
| `backend.pool.miss`             | counter | proxy | A request found no such connection. The worker then opens one, unless it found no backend to choose: such a request counts here too, and so does one whose new connection fails |
| `backend.pool.size`             | gauge   | proxy | The open connections to HTTP backends, those at rest included. It moves with `backend.connections`, which also counts the connections of TCP clusters |
| `backend.pool.idle`             | gauge   | proxy | The connections at rest: no session holds them, and they wait for a request. `backend.pool.size` minus this one is what the clients use. Set once in a turn of the worker |
| `backend.pool.evicted`          | counter | proxy | Connections that the worker closed while they were at rest: the sum of the reasons in the next row |
| `backend.pool.evicted.<reason>` | counter | proxy | Why a connection at rest closed: `expired` (no request came for it within `back_timeout`), `pressure` (a client or a new connection needed its descriptor), `over_cap` (its backend had more connections than its `max_connections`), `hung_up` (the backend closed it), `unusable` (the backend spoke out of turn or takes no more requests, or its configuration changed), `removed` (its backend was removed), `ordered` (a `CloseSessions` order named it) or `stopping` (the worker stopped) |
| `backend.flow_control.paused`   | counter | proxy | Direction-scoped counterpart of `h2.flow_control_stall`: emitted only when the converter stalls while writing toward an upstream backend (`Position::Client`) because the backend's HTTP/2 receive window is empty. |

Intentionally **not** emitted in this slice (no corresponding lifecycle exists):

- `backend.flow_control.resumed` — the converter has no "resumed" boundary; the
  next writable cycle just succeeds when the backend ACKs window updates.
  Plumbing an explicit marker through the write pass's flush was deferred.

#### Backend metrics (per cluster/backend)

These metrics are recorded with `cluster_id` and `backend_id` labels via the
`record_backend_metrics!` macro at the end of each request:

| Metric                    | Type    | Scope            | Description                                 |
| ------------------------- | ------- | ---------------- | ------------------------------------------- |
| `requests`                | counter | cluster, backend | Requests handled by this backend            |
| `bytes_in`                | counter | cluster, backend | Bytes received from this backend            |
| `bytes_out`               | counter | cluster, backend | Bytes sent to this backend                  |
| `backend_response_time`   | time    | cluster, backend | Response time for this backend (ms)         |
| `backend_connection_time` | time    | cluster, backend | Connection setup time for this backend (ms) |
| `backend_header_time`     | time    | cluster, backend | Response-header time for this backend (ms)  |

A raw-TCP cluster has no requests of its own: each session is one request of the
backend that accepted it, recorded when the session ends. The bytes of a
connection that stays open for an hour are therefore counted after that hour, all
at once. A session that no backend accepted has no request. There is no
`backend_response_time`, because how long a connection lasts is not a latency: read
that in the `request_time` of the cluster.

A WebSocket session is the request that opened it, recorded with its bytes and its
times when the backend switches protocols. The bytes that pass after that are added
to `bytes_in` and `bytes_out` when the session ends.

`backend_header_time` is the third of the three upstream timings nginx exposes
(`$upstream_connect_time`, `$upstream_header_time`, `$upstream_response_time`),
and it is emitted only where a response has headers to time — the HTTP/1.x and
HTTP/2 paths. A raw-TCP cluster has none, so the key is **absent** for it
rather than present as a zero. It is anchored on the FINAL response: after a
1xx informational response the back buffer is cleared and the timing is retaken
on the response that follows, which is the same response `backend_response_time`
ends on. `backend_header_time <= backend_response_time` therefore holds for
every request that reports both.

#### ALPN negotiation

| Metric                                | Type    | Scope | Description                                                                                                                                                                                                              |
| ------------------------------------- | ------- | ----- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `http.alpn.h2`                        | counter | proxy | TLS connections where client negotiated HTTP/2 via ALPN                                                                                                                                                                  |
| `http.alpn.http11`                    | counter | proxy | TLS connections where client negotiated HTTP/1.1 via ALPN (or no ALPN)                                                                                                                                                   |
| `http.h2c.prior_knowledge`            | counter | proxy | Cleartext connections an HTTP listener with `h2c_prior_knowledge = true` served as HTTP/2 because they opened with the connection preface — the cleartext counterpart of `http.alpn.h2`                                 |
| `https.alpn.rejected.http11_disabled` | counter | proxy | TLS connection refused on an H2-only listener because the peer offered `http/1.1` or no ALPN value                                                                                                                       |
| `https.alpn.rejected.unsupported`     | counter | proxy | TLS connection refused because the peer negotiated an ALPN protocol Sōzu does not recognise (anything other than `h2`, `http/1.1`, or absent ALPN). Add to the same SOC bucket as `https.alpn.rejected.http11_disabled`. |

#### TLS version and cipher suite

Incremented once per TLS connection after the handshake completes.

| Metric                      | Type    | Scope | Description                                    |
| --------------------------- | ------- | ----- | ---------------------------------------------- |
| `tls.version.SSLv2`         | counter | proxy | Connections using SSLv2                        |
| `tls.version.SSLv3`         | counter | proxy | Connections using SSLv3                        |
| `tls.version.TLSv1_0`       | counter | proxy | Connections using TLS 1.0                      |
| `tls.version.TLSv1_1`       | counter | proxy | Connections using TLS 1.1                      |
| `tls.version.TLSv1_2`       | counter | proxy | Connections using TLS 1.2                      |
| `tls.version.TLSv1_3`       | counter | proxy | Connections using TLS 1.3                      |
| `tls.version.DTLSv1_0`      | counter | proxy | Connections using DTLS 1.0                     |
| `tls.version.DTLSv1_2`      | counter | proxy | Connections using DTLS 1.2                     |
| `tls.version.DTLSv1_3`      | counter | proxy | Connections using DTLS 1.3                     |
| `tls.version.Unknown`       | counter | proxy | Unrecognized TLS version                       |
| `tls.version.unimplemented` | counter | proxy | TLS version not yet handled in code            |
| `tls.default_cert_used`     | counter | proxy | A handshake got the generated default certificate (no certificate matches the SNI; see "A name no certificate covers") |

Negotiated cipher suite (rustls):

| Metric                                                     | Type    | Scope |
| ---------------------------------------------------------- | ------- | ----- |
| `tls.cipher.TLS13_AES_128_GCM_SHA256`                      | counter | proxy |
| `tls.cipher.TLS13_AES_256_GCM_SHA384`                      | counter | proxy |
| `tls.cipher.TLS13_CHACHA20_POLY1305_SHA256`                | counter | proxy |
| `tls.cipher.TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256`       | counter | proxy |
| `tls.cipher.TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384`       | counter | proxy |
| `tls.cipher.TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256` | counter | proxy |
| `tls.cipher.TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256`         | counter | proxy |
| `tls.cipher.TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384`         | counter | proxy |
| `tls.cipher.TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256`   | counter | proxy |
| `tls.cipher.Unsupported`                                   | counter | proxy |

#### TLS handshake telemetry

Emitted by the rustls handshake driver at `crates/proto/src/protocol/rustls.rs`. Failure
counters sit next to the tiered log emission in `log_handshake_error` so every
`warn!`/`error!`/`debug!` about a broken handshake also bumps the matching
counter. The histogram is recorded when the session leaves the handshake: rustls
says that it is complete, and its last flight is written (both through the
`readable` and `writable` exit paths).

| Metric                                                 | Type    | Scope | Description                                                                                                                                                                                                                   |
| ------------------------------------------------------ | ------- | ----- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `tls.handshake.failed.alert_received`                  | counter | proxy | Remote peer sent a fatal TLS alert (`RustlsError::AlertReceived`). Typical causes: cert-pinning client, stale CA bundle, scanner. Logged at `debug!`.                                                                         |
| `tls.handshake.failed.peer_incompatible`               | counter | proxy | Peer advertised a version/feature mix we cannot negotiate (`PeerIncompatible`). Logged at `warn!`.                                                                                                                            |
| `tls.handshake.failed.peer_misbehaved`                 | counter | proxy | Peer deviated from the TLS state machine (`PeerMisbehaved`). Logged at `warn!`.                                                                                                                                               |
| `tls.handshake.failed.invalid_message`                 | counter | proxy | Wire-level record parse failure (`InvalidMessage`). Logged at `warn!`.                                                                                                                                                        |
| `tls.handshake.failed.inappropriate_message`           | counter | proxy | Peer sent a record type that was valid on the wire but not allowed in the current phase (`InappropriateMessage`). Logged at `warn!`.                                                                                          |
| `tls.handshake.failed.inappropriate_handshake_message` | counter | proxy | Peer sent a handshake sub-type the state machine did not expect (`InappropriateHandshakeMessage`). Logged at `warn!`.                                                                                                         |
| `tls.handshake.failed.oversized_record`                | counter | proxy | Peer sent a record larger than the RFC 8446 §5.1 cap (`PeerSentOversizedRecord`). Logged at `warn!`.                                                                                                                          |
| `tls.handshake.failed.no_alpn`                         | counter | proxy | ALPN negotiation failed (`NoApplicationProtocol`) — e.g. peer offered only protocols the listener does not serve. Logged at `warn!`.                                                                                          |
| `tls.handshake.failed.invalid_certificate`             | counter | proxy | Peer-supplied certificate failed verification (`InvalidCertificate`). Logged at `warn!`. Only relevant when mTLS is enabled.                                                                                                  |
| `tls.handshake.failed.decrypt_error`                   | counter | proxy | Record failed to decrypt (`DecryptError`) — almost always an attack or a broken middlebox. Logged at `warn!`.                                                                                                                 |
| `tls.handshake.failed.no_certificates_present`         | counter | proxy | mTLS: peer sent an empty Certificate message (`NoCertificatesPresented`). Logged at `warn!`.                                                                                                                                  |
| `tls.handshake.failed.other`                           | counter | proxy | Catch-all for local/config/provider failures (`General`, `Other`, `EncryptError`, `FailedToGetRandomBytes`, CRL errors, future rustls variants). Logged at `error!` — these indicate a server-side problem, not a bad client. |
| `tls.handshake_ms`                                     | time    | proxy | Wall-clock duration in milliseconds from the first TLS byte observed on the socket to the end of the handshake, its last flight written. Histogram — not a counter — so alert rules should use quantiles.                              |

#### TLS certificate expiration

| Metric                            | Type  | Scope | Description                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| --------------------------------- | ----- | ----- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `tls.cert.min_expires_at_seconds` | gauge | proxy | Unix-seconds timestamp of the soonest-expiring certificate currently loaded, over all the HTTPS listeners of the worker. Published by `HttpsProxy` (`crates/proto/src/https.rs`) after an order on a certificate and after the removal of a listener; keeps its last value while no certificate is loaded. Aggregate only — per-SNI granularity is intentionally omitted because statsd has no label support and a listener can hold tens of thousands of names; operators query per-cert detail through the command API. Already-expired certificates clamp to `0`, which dashboards should interpret as the "rotate now" alert condition. |

#### HTTP/2 specific

| Metric                                 | Type  | Scope | Description                                                                                                                                                                                                                                                                                                   |
| -------------------------------------- | ----- | ----- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `h2.connection.active_streams`         | gauge | proxy | **Aggregate** count of open HTTP/2 streams across every live H2 connection on the worker. Emitted as a signed lifecycle delta that `ConnectionH2::gauge_connection_state` returns and the H2 shell records; the per-connection contribution is subtracted on connection drop, so the value sums correctly under multi-connection load. |
| `h2.connection.window_bytes`           | gauge | proxy | **Aggregate** sum of available connection-level flow-control window bytes across every live H2 connection. Negative per-connection windows clamp to 0 — the aggregate measures available capacity, not deficit. Lifecycle-delta semantics as above.                                                           |
| `h2.connection.pending_window_updates` | gauge | proxy | **Aggregate** number of queued (un-flushed) per-stream WINDOW_UPDATE entries across every live H2 connection. Lifecycle-delta semantics as above.                                                                                                                                                             |

> **Migration note (renamed metrics).** The three keys above replace the earlier
> `h2.connection_window`, `h2.active_streams`, and `h2.pending_window_updates`
> gauges. The old keys had **per-connection snapshot** semantics implemented via
> absolute `gauge!`: under concurrent load every H2 connection clobbered the
> previous one's value, so the dashboard saw the last writer rather than the
> aggregate. The new keys emit lifecycle deltas via `gauge_add!`, so the value
> is the **sum across all live H2 connections** on the worker. Update dashboards
> and alerts accordingly — the new values typically rise into the hundreds or
> thousands under load instead of cycling 0…N.

| Metric                          | Type    | Scope | Description |
| ------------------------------- | ------- | ----- | ----------- |
| `h2.flow_control_stall`         | counter | proxy | Converter stalled due to flow control |
| `h2.streams.reaped.idle_timeout` | counter | proxy | Streams reaped by the per-stream bidirectional-idle guard (slow-multiplex Slowloris) |
| `h2.streams.reaped.window_stall` | counter | proxy | Streams reaped by the outbound flow-control-stall guard (a buffered response or backend upload the peer will not drain — the HTTP/2 window-stall / `WINDOW_UPDATE`-drip vector) |
| `h2.streams.reaped.stall_budget` | counter | proxy | Subset of `window_stall`: reaps where the stream dribbled progress below the 16 KiB cumulative-stall floor (the `WINDOW_UPDATE`-drip the budget closes) |
| `h2.close_with_active_streams`  | counter | proxy | H2 connections closed while streams were still active |
| `h2.window_update_dropped`      | counter | proxy | WINDOW_UPDATE frame dropped because the per-connection pending-update queue was already at capacity |
| `h2.rst_stream_dropped`         | counter | proxy | Proxy-emitted RST_STREAM never queued because `pending_rst_streams` was already at its bound — `MIN_PENDING_RST_STREAMS` (4000), or four per advertised `h2_max_concurrent_streams` when that is larger — within one pass. A non-zero value means the pending queue overflowed, so the connection is either on its way to `GOAWAY(ENHANCE_YOUR_CALM)` — the escalation only fires while the connection is not yet in `GoAway`/`Error` — or already past it and about to be force-disconnected. In the first case no dropped frame would have been serialised anyway; in the second the peer already holds a GOAWAY, so the dropped resets do not change what it can still believe about a stream |
| `h2.headers_no_stream.error`    | counter | proxy | header block completed after its stream was removed (the client cancelled the request, or the stream was reaped, while the block was being read): the block is decoded for HPACK and dropped and the connection stays up |
| `h2.frames.tx.headers`          | counter | proxy | HEADERS frames emitted by the H2 block converter (one per response, plus the first frame of any header block split into HEADERS+CONTINUATION when the encoded headers exceed the negotiated `max_frame_size`) |
| `h2.frames.tx.continuation`     | counter | proxy | CONTINUATION frames emitted by the converter when a single response's encoded headers cross `max_frame_size` (default 16 KB). Stays at zero for typical responses |
| `h2.frames.tx.data`             | counter | proxy | DATA frames emitted by the converter — both the normal data path and the empty `END_STREAM`-only marker emitted when the response has zero bytes after headers |

#### TLS / SNI binding

| Metric                        | Type    | Scope | Description                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| ----------------------------- | ------- | ----- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `http.sni_authority_mismatch` | counter | proxy | Request rejected because its `:authority` (HTTP/2) or `Host` header (HTTP/1.1) was not covered by any SAN dNSName of the certificate served on this TLS session (RFC 6125 §6.4.4, with RFC 6125 §6.4.3 wildcard handling). Default-cert handshakes fall back to legacy SNI exact-match. Defence against cross-tenant frontend confusion (CWE-346). Increment site: `crates/proto/src/protocol/mux/router.rs`. The historical `sni_*` prefix is preserved so existing operator dashboards keep working. |
| `h2.coalescing.accepted`      | counter | proxy | HTTP/2 stream accepted via RFC 7540 §9.1.1 / RFC 9113 §9.1.1 connection coalescing — `:authority` differed from the TLS SNI negotiated at handshake but matched a SAN dNSName of the served certificate (with RFC 6125 §6.4.3 wildcards). ALPN-gated to `h2` so HTTP/1.1 cross-`Host` keep-alive does not double-count. Multi-tenant observability for Firefox / Chrome coalescing on shared wildcard certs. Increment site: `crates/proto/src/protocol/mux/router.rs`.                                |

#### HTTP/2 frame counters

Per-frame-type counters split by direction. Receive side counts every H2 frame
the parser hands to `handle_frame` — single chokepoint, so adding a new H2 frame
type fails the build inside the metric helper. Send side covers the control
frames Sozu emits; HEADERS and DATA tx flow through the H2 block converter and
are not yet broken out per type (tracked as follow-up — pair with
`back_bytes_out` for the byte view today).

| Metric                       | Type    | Scope | Description                                                                                                                                                                                                    |
| ---------------------------- | ------- | ----- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `h2.frames.rx.data`          | counter | proxy | DATA frames received                                                                                                                                                                                           |
| `h2.frames.rx.headers`       | counter | proxy | HEADERS frames received                                                                                                                                                                                        |
| `h2.frames.rx.push_promise`  | counter | proxy | PUSH_PROMISE frames received (always rejected; see `h2.goaway.sent.protocol_error`)                                                                                                                            |
| `h2.frames.rx.priority`      | counter | proxy | RFC 7540 PRIORITY frames received                                                                                                                                                                              |
| `h2.frames.rx.rst_stream`    | counter | proxy | RST_STREAM frames received (paired with `h2.rst_stream.received.<code>` for per-error breakdown)                                                                                                               |
| `h2.frames.rx.settings`      | counter | proxy | SETTINGS frames received (both peer-settings and ACKs)                                                                                                                                                         |
| `h2.frames.rx.ping`          | counter | proxy | PING frames received (both probes and ACKs)                                                                                                                                                                    |
| `h2.frames.rx.goaway`        | counter | proxy | GOAWAY frames received (paired with `h2.goaway.received.<code>`)                                                                                                                                               |
| `h2.frames.rx.window_update` | counter | proxy | WINDOW_UPDATE frames received                                                                                                                                                                                  |
| `h2.frames.rx.continuation`  | counter | proxy | Reachable only via the defensive fallback path (RFC 9113 §6.10 standalone CONTINUATION) — the inline header parser absorbs CONTINUATION during HEADERS decoding, so under normal conditions this stays at zero |
| `h2.frames.rx.unknown`       | counter | proxy | Unknown frame type ignored per RFC 9113 §5.5. A non-zero rate is the early-warning signal for a peer trying H2 extensions                                                                                      |
| `h2.frames.tx.settings`      | counter | proxy | SETTINGS frames emitted (initial + later updates)                                                                                                                                                              |
| `h2.frames.tx.window_update` | counter | proxy | WINDOW_UPDATE frames emitted (per-frame in the queued-update flush loop)                                                                                                                                       |
| `h2.frames.tx.rst_stream`    | counter | proxy | RST_STREAM frames emitted (across both the queued flush loop and the end-stream cancel path)                                                                                                                   |
| `h2.frames.tx.goaway`        | counter | proxy | GOAWAY frames emitted: one per phase of a graceful drain, one per idle connection that its timeout closes, one per connection error                                                                                                                           |
| `h2.frames.tx.ping_ack`      | counter | proxy | PING ACK frames emitted in response to peer probes                                                                                                                                                             |

#### HTTP/2 edge-triggered wake-up instrumentation

LIFECYCLE `§9` invariant 15 compliance counters. Each firing records a site
where sozu paired `Ready::WRITABLE` with `signal_pending_write` so the
edge-triggered epoll scheduler re-runs `writable()` on the next tick — required
whenever bytes land in sozu-owned buffers (the kernel never signals WRITABLE for
buffers it does not own). Useful as a regression baseline: the first two
correlate with 504/500/400 rate and RFC 9218 PRIORITY_UPDATE rate respectively,
the last two correlate with backend-H2 traffic volume. A 10× spike on any
counter without a matching spike on the upstream driver is the early warning for
a hot loop regression.

| Metric                                                   | Type    | Scope | Description                                                                                                                                                                                                                                                                                                                  |
| -------------------------------------------------------- | ------- | ----- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `h2.signal.writable.rearmed.default_answer`              | counter | proxy | Fired in `mux/answers.rs::set_default_answer` (504 backend timeout, 500/400 parse errors). Rate should track the default-answer render rate closely.                                                                                                                                                                         |
| `h2.signal.writable.rearmed.forcefully_terminate_answer` | counter | proxy | Fired in `mux/answers.rs::forcefully_terminate_answer` when the proxy injects a default answer mid-response (e.g. backend disconnects after partial body). Companion to `default_answer`; the forcefully-terminate path is exercised on backend hard-failure and proxy-initiated stream resets.                              |
| `h2.signal.writable.rearmed.priority_update`             | counter | proxy | Fired in `mux/h2.rs::handle_priority_update_frame` whenever a PRIORITY_UPDATE mutates `Prioriser` state. Pairs with `h2.frames.rx.priority_update`. Low-to-zero on Firefox-only fleets (Firefox does not emit 0x10).                                                                                                         |
| `h2.signal.writable.rearmed.peer_data`                   | counter | proxy | Fired in `mux/h2.rs::handle_data_frame` when an H2 DATA frame wakes the linked peer. Non-zero only on clusters that use H2 to the origin.                                                                                                                                                                                    |
| `h2.signal.writable.rearmed.peer_headers`                | counter | proxy | Fired in `mux/h2.rs::handle_headers_frame` when an H2 HEADERS frame wakes the linked peer. Non-zero only on clusters that use H2 to the origin.                                                                                                                                                                              |
| `h2.signal.writable.rearmed.control_queue`               | counter | proxy | Fired in `mux/h2.rs::flush_pending_control_frames` when a queued WINDOW_UPDATE or RST_STREAM forces an extra writable pass. Pairs with `h2.frames.tx.window_update` / `h2.frames.tx.rst_stream`. Persistent non-zero rate without matching tx growth points to a control-frame queue that fills faster than it drains.       |
| `h2.streams.ready_incremental.by_urgency`                | gauge   | proxy | Sum across live connections of each connection's last post-scheduling-pass count of ready incremental streams, itself summed over that connection's urgency buckets (RFC 9218 §4). Emitted as a signed lifecycle delta with `impl Drop for H2Shell` teardown, so a connection's contribution leaves the aggregate when it closes. Debug hint for scheduler fairness — a consistently non-zero value under load means the round-robin is active.  |
| `h2.trailers_dropped_content_length`                     | counter | proxy | Fired in `ConnectionH1::drop_length_framed_trailers` (`crates/proto/src/protocol/mux/h1.rs`) when an H2 trailer block of a message framed by `Content-Length` (`BodySize::Length`) is about to be written to an H1 peer, a backend or a client: HTTP/1.1 carries trailers only with chunked coding (RFC 9112 §7.1), so the block is dropped (RFC 9110 §6.5.1) and nothing follows the body. An H2 peer receives these trailers. A `content-length` trailer field is still elided and counted in `h2.trailer.forbidden_field_elided`. Omit `Content-Length` to have trailers forwarded to an H1 peer. |
| `h2.trailers_dropped_no_body`                            | counter | proxy | Fired in `ConnectionH1::drop_bodiless_response_framing` (`crates/proto/src/protocol/mux/h1.rs`) when an H2 trailer block of a response to HEAD, a 204 or a 304 is about to be written to an H1 client: such a response ends with its header section on HTTP/1.1 (RFC 9112 §6.3), so the block and the last chunk are dropped (RFC 9110 §6.5.1) and, for a stream ended by that trailer HEADERS frame, nothing follows the head. A `Content-Length`-framed block is counted in `h2.trailers_dropped_content_length` instead. |
| `h2.bodiless_response_data_reset`                        | counter | proxy | Fired in `ConnectionH2::handle_data_frame` (`crates/proto/src/protocol/mux/h2.rs`) when an H2 backend sends DATA carrying a payload on a 204 or a 304 response, which cannot carry content (RFC 9110 §15.3.5, §15.4.5; RFC 9113 §8.1.1), or any DATA before the head of its final response, on a stream that has none yet or only an interim (1xx) one (RFC 9113 §8.1): the backend stream is reset with PROTOCOL_ERROR and the payload never reaches the client. The payload of a response to HEAD is discarded without a reset and not counted. |
| `h2.trailer.forbidden_field_elided`                      | counter | proxy | Request trailer fields elided by `pkawa::handle_trailer` (`crates/proto/src/protocol/mux/pkawa.rs`) because their name is one of `TRAILER_FORBIDDEN_FIELDS`, the list the H1 frontend counts in `http.trailer.forbidden_field_elided` (RFC 9110 §6.5.1; #1714), or because their line would also read as a request line for an H1 backend. One increment per field; the request is still forwarded. The connection-specific names of that list are refused earlier as a malformed field block (RFC 9113 §8.2.2) and are not counted here, except `te: trailers`: RFC 9113 §8.2.2 allows that value, so it passes that check and is then elided and counted here like any other forbidden name |
| `h1.backend_eof_before_message_complete`                 | counter | proxy | Fired in `ConnectionH1::terminate_close_delimited` (`crates/proto/src/protocol/mux/h1.rs`) when a `Connection: close` H1 backend closes the socket before the response body is fully delivered (a chunked body without its terminating zero chunk, or a `Content-Length` body short of its length), in `ConnectionH1::cut_response` (same file) when a backend that ends its response with the connection resets it, and in the close-delimited arms of `ConnectionH2::end_stream` (`crates/proto/src/protocol/mux/h2.rs`) and `ConnectionH1::end_stream` (`crates/proto/src/protocol/mux/h1.rs`) when such a backend goes away without that EOF being read (a socket error). Only a body with neither framing ends cleanly, at the close: a reset or a socket error cuts it too. The H2 frontend surfaces it as `RST_STREAM(InternalError)`; the H1 frontend closes the client connection without completing the response. Non-zero rate maps to backend application crashes or restarts mid-response. |

#### HTTP/2 GOAWAY and RST_STREAM by error code

Counters split by direction (sent vs received) and RFC 9113 §7 error code. Every
variant in the H2Error enum gets its own counter so SOC dashboards can
distinguish a sustained `protocol_error` (parser issue / fuzzer) from
`enhance_your_calm` (flood-detector trip) from `no_error` (graceful drain).
Codes the wire delivers but RFC 9113 does not define are bucketed under
`unknown_error` to keep cardinality bounded.

| Metric pattern                              | Type    | Scope | Description                                                                                                                                                                                                                                                                                                                                                                                                 |
| ------------------------------------------- | ------- | ----- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `h2.goaway.sent.<code>`                     | counter | proxy | GOAWAY emitted by Sozu. `<code>` ∈ `no_error`, `protocol_error`, `internal_error`, `flow_control_error`, `settings_timeout`, `stream_closed`, `frame_size_error`, `refused_stream`, `cancel`, `compression_error`, `connect_error`, `enhance_your_calm`, `inadequate_security`, `http_1_1_required`. The graceful drain (`graceful_goaway`) emits two `no_error` increments per connection — one per phase. `no_error` also counts one per idle HTTP/2 client connection that its timeout closes, and the answer to a client that sends a `GOAWAY` itself. |
| `h2.goaway.received.<code>`                 | counter | proxy | GOAWAY received from peer. Same code suffixes as sent, plus `unknown_error` for codes outside RFC 9113 §7. Useful on backend H2 connections to detect upstreams under pressure (`enhance_your_calm`) or with bugs (`internal_error`).                                                                                                                                                                       |
| `h2.rst_stream.sent.<code>`                 | counter | proxy | RST_STREAM emitted by Sozu. Same code suffixes. The `no_error` and `cancel` increments are graceful (stream recycle, propagated client cancel); the rest are server-side defences against attacker-crafted frames.                                                                                                                                                                                          |
| `h2.rst_stream.received.<code>`             | counter | proxy | RST_STREAM received from peer. Same code suffixes plus `unknown_error`.                                                                                                                                                                                                                                                                                                                                     |
| `h2.rst_stream.received.pre_response_start` | counter | proxy | Subset of `h2.rst_stream.received.*` where the RST arrived before the backend started answering. The canonical Rapid Reset signature (CVE-2023-44487). Emitted alongside the per-code counter, not instead of, so a Rapid Reset attack surfaces both as a `cancel` rate spike and as the pre-response signal.                                                                                               |

#### HTTP/2 header validation (HPACK rejections)

Counters emitted whenever the HPACK decoder in the H2→H1 converter rejects a
header. `h2.headers.rejected.total` is bumped on every reject; a per-reason
counter is bumped alongside so `total == sum(per_reason)`. Rejection is silent
on the wire (the mux either RSTs the stream or treats the request as malformed)
— this counter family is the only externally visible signal for
request-smuggling probes, HPACK fuzzing, and H2-specific protocol abuse.

| Metric                                           | Type    | Scope | Description                                                                                      |
| ------------------------------------------------ | ------- | ----- | ------------------------------------------------------------------------------------------------ |
| `h2.headers.rejected.total`                      | counter | proxy | Aggregate count of all HPACK rejections                                                          |
| `h2.headers.rejected.invalid_name_byte`          | counter | proxy | Header name with uppercase / CTL / separator / space byte (CWE-93)                               |
| `h2.headers.rejected.connection_specific_header` | counter | proxy | `connection`, `proxy-connection`, `transfer-encoding`, `upgrade`, `keep-alive` (RFC 9113 §8.2.2) |
| `h2.headers.rejected.te_not_trailers`            | counter | proxy | `te` with value other than `trailers` (RFC 9113 §8.2.2)                                          |
| `h2.headers.rejected.crlf_in_value`              | counter | proxy | CR or LF in a header value — request-smuggling vector (CWE-444)                                  |
| `h2.headers.rejected.nul_in_value`               | counter | proxy | NUL byte in a header value                                                                       |
| `h2.headers.rejected.oversized_pseudo_value`     | counter | proxy | Pseudo-header value exceeded storage cap                                                         |
| `h2.headers.rejected.cl_te_conflict`             | counter | proxy | `content-length` repeated with another value (RFC 9110 §8.6) — classic smuggling vector. A repeat with the same value is accepted, forwarded once and not counted |
| `h2.headers.rejected.duplicate_cl`               | counter | proxy | `content-length` value that is not `1*DIGIT`: empty, signed, padded or otherwise not a number (RFC 9110 §8.6) |
| `h2.headers.rejected.duplicate_pseudo`           | counter | proxy | Same pseudo-header appeared twice                                                                |
| `h2.headers.rejected.pseudo_after_regular`       | counter | proxy | Pseudo-header appeared after a regular header (RFC 9113 §8.3)                                    |
| `h2.headers.rejected.unknown_pseudo`             | counter | proxy | Unknown `:` -prefixed pseudo-header                                                              |
| `h2.headers.rejected.empty_pseudo`               | counter | proxy | Pseudo-header value was empty (RFC 9113 §8.3.1)                                                  |
| `h2.headers.rejected.invalid_method`             | counter | proxy | `:method` value was not a valid RFC 9110 §9 token                                                |
| `h2.headers.rejected.connect_method`             | counter | proxy | `:method` was `CONNECT`, in any case. Sōzu sets up no tunnel and sends `SETTINGS_ENABLE_CONNECT_PROTOCOL` as 0, so the stream is reset whether the request follows RFC 9113 §8.5 or carries `:scheme` and `:path` like an ordinary one |
| `h2.headers.rejected.invalid_scheme`             | counter | proxy | `:scheme` was not `http` or `https`                                                              |
| `h2.headers.rejected.invalid_path`               | counter | proxy | `:path` contained a `#` fragment or a space (SP), neither allowed on the wire                    |
| `h2.headers.rejected.invalid_status`             | counter | proxy | Response `:status` was not three ASCII digits, was 101, or was a 1xx that ended its stream       |
| `h2.headers.rejected.header_list_size`           | counter | proxy | HEADERS/trailer block exceeded `SETTINGS_MAX_HEADER_LIST_SIZE` (name + value + 32 octets/field, RFC 9113 §6.5.2) — the indexed-reference "header bomb" byte budget. Block-level reject (`ENHANCE_YOUR_CALM`) |
| `h2.headers.rejected.header_fields`              | counter | proxy | HEADERS/trailer block exceeded `h2_max_header_fields` materialized fields (cookie crumbs counted individually, RFC 9113 §8.2.3). Block-level reject (`ENHANCE_YOUR_CALM`) |
| `h2.headers.rejected.budget_overrun`             | counter | proxy | A message on its way out whose encoded field block passed 64 KiB: a request is answered 502, a response is ended with `RST_STREAM(INTERNAL_ERROR)`. Not part of `h2.headers.rejected.total`, which counts what Sōzu refuses to read |

A regular header or trailer value that starts or ends with a space or a tab,
malformed per RFC 9113 §8.2.1, is not rejected and not counted here: Sōzu
removes that whitespace and keeps the field, as HTTP/1.1 removes the optional
whitespace around a field value, so header predicates, `required_auth`,
`affinity_header` and the backend read the same value whichever protocol
carried it. A value made only of whitespace becomes empty. Responses from an
HTTP/2 backend are treated the same way. Pseudo-header values are not trimmed,
and `content-length`, `te` and `host` (compared with `:authority`) are judged
with their whitespace, so a padded one is still rejected.

#### Request-ID propagation

Sōzu preserves or generates an `x-request-id` header on every H1 request and
every H2 stream (both paths share the same H1 editor callback via `pkawa.rs`).
A client-supplied `x-request-id` takes priority and is forwarded verbatim;
otherwise Sōzu generates one from the request ULID, the value it also writes
in `Sozu-Id` and `%REQUEST_ID`. That ULID is fresh for every request, including
each request of an HTTP/1.1 keep-alive connection. The value also lands on the
access log's `x_request_id` field — same value Sōzu forwarded to the backend,
end to end. A client value that is not UTF-8 is forwarded unchanged too, and the
log writes `%XX` for each of its octets that is not text, as it does for a
`User-Agent` or an `X-Forwarded-For`
([what a client can write in a line](observability.md#what-a-client-can-write-in-a-line)).

| Metric                         | Type    | Scope | Description                                                                                               |
| ------------------------------ | ------- | ----- | --------------------------------------------------------------------------------------------------------- |
| `http.x_request_id.propagated` | counter | proxy | Request already carried an `x-request-id` header; Sōzu preserved it verbatim                              |
| `http.x_request_id.generated`  | counter | proxy | Request had no `x-request-id`; Sōzu generated one from the request ULID and injected it before forwarding |

The `x_request_id` access-log field (wire tag `ProtobufAccessLog.x_request_id`
#24) carries whichever value was sent to the backend.

#### TLS handshake metadata on access logs

Five additional access-log fields surface the negotiated TLS metadata and the
upstream-attested forwarded chain. They are wire-compatible appends to
`ProtobufAccessLog` (tags 25–29). Which of them are filled depends on the session:

- an HTTP request, over HTTP/1.1 or HTTP/2, has the five on an HTTPS listener,
  and only `xff_chain` on an HTTP listener;
- a WebSocket has no `xff_chain` on the line written when it ends, and has the
  four others if it runs over TLS;
- a TCP session routed by its SNI has the `tls_sni` it was routed on and, in
  `tls_alpn`, the first protocol the client offered. Sōzu does not terminate that
  TLS session, so `tls_version` and `tls_cipher` stay empty;
- any other TCP session has none.

| Field         | Wire tag                            | Source                                                                  | Notes                                                                                                                                                                                                                               |
| ------------- | ----------------------------------- | ----------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `tls_version` | `ProtobufAccessLog.tls_version` #25 | `rustls_version_label(handshake.session.protocol_version())`            | Short form (e.g. `TLSv1.3`). Captured once at handshake completion in `crates/proto/src/https.rs::upgrade_handshake`. `None` when rustls reports an unknown variant.                                                                         |
| `tls_cipher`  | `ProtobufAccessLog.tls_cipher` #26  | `rustls_ciphersuite_label(handshake.session.negotiated_cipher_suite())` | Short form (e.g. `TLS_AES_128_GCM_SHA256`). `None` when rustls reports an unsupported cipher.                                                                                                                                       |
| `tls_sni`     | `ProtobufAccessLog.tls_sni` #27     | `handshake.session.server_name()`                                       | Pre-lowercased, no port. Same value the routing layer uses to enforce the SNI ↔ `:authority` binding. `None` when the client omitted SNI. On an SNI-routed TCP session, the name read in the ClientHello.                           |
| `tls_alpn`    | `ProtobufAccessLog.tls_alpn` #28    | ALPN negotiation in `upgrade_handshake`                                 | `h2`, `http/1.1`, or `None` when no ALPN was negotiated. On an SNI-routed TCP session, the first protocol the client offered, when it is one of these two.                                                                          |
| `xff_chain`   | `ProtobufAccessLog.xff_chain` #29   | Verbatim `X-Forwarded-For` header value                                 | Snapshotted in `editor.rs::on_request_headers` _before_ Sōzu appends its own peer hop, so the log records the upstream-attested chain (e.g. `203.0.113.5, 198.51.100.10`). `None` when the request has no `X-Forwarded-For` header. |

On an HTTPS listener the TLS fields are connection-scoped: they are stamped once
on the mux `Context` at handshake time and propagated to every per-stream `HttpContext` via
`Context::create_stream`, so an H2 connection multiplexing N streams pays the
cost once. The labels are `&'static str` borrows into rustls's static label
tables — no per-request allocation.

#### Round-trip-time fields on access logs

`client_rtt` and `server_rtt` carry the kernel-measured TCP round-trip time on
each side of the proxy. Source: `getsockopt(TCP_INFO)` (Linux `SOL_TCP`, BSD
`IPPROTO_TCP`, Darwin `IPPROTO_TCP` opt `0x106`) wrapped in
`crates/runtime-mio/src/socket/stats.rs::socket_rtt`. Unit on the wire: microseconds
(`uint64`); on Darwin the kernel reports `tcpi_srtt` in milliseconds and the
helper multiplies by 1000 before exposing the same `Duration`.

| Access-log field | Wire tag                                               | Populated on                                                                             |
| ---------------- | ------------------------------------------------------ | ---------------------------------------------------------------------------------------- |
| `client_rtt`     | `ProtobufAccessLog.client_rtt` #9 (`optional uint64`)  | every protocol path: H1 and H2 (`mux`), Pipe (TCP/WS), TCP frontend                      |
| `server_rtt`     | `ProtobufAccessLog.server_rtt` #10 (`optional uint64`) | every protocol path that has a backend socket; `None` for the TCP frontend (no upstream) |

`None` on AF_UNIX or any FSM state where `TCP_INFO` is not usable
(pre-handshake, dead socket). Real implementations exist for Linux, FreeBSD,
NetBSD, OpenBSD, macOS and iOS; non-Unix stub builds short-circuit to `None`.

##### When each cell is measured

**On HTTP/1.x and HTTP/2, each cell is sampled once per connection, at the
first access log of that connection, and reused for every later request of the
same connection.** `client_rtt` is the frontend connection's SRTT when its first
request was logged; `server_rtt` is the backend connection's SRTT when the
first response that went through it was logged — a backend connection taken
back out of the keep-alive pool keeps the value it was first sampled at. A
keep-alive connection carrying twenty requests therefore costs one
`getsockopt(TCP_INFO)` per side, not twenty, and a connection that logs nothing
costs none.

The sample is not taken at `accept` or `connect`, although Linux already has a
handshake RTT on an accepted socket (27–34 µs on loopback straight out of
`accept`): the first access log costs nothing on a connection that never logs,
and a backend dial is still in flight when its non-blocking `connect(2)`
returns.

Consequences for anyone trending the field:

- **`client_rtt` and `server_rtt` mean "the SRTT at the first request of the
  connection", not "the SRTT when this request finished".** Every access line
  of one connection carries the same value in each cell, so repeated values are
  expected and are not a stuck measurement. The kernel's SRTT keeps moving over
  the life of a connection; the log does not follow it. A percentile computed
  over access logs is weighted by requests per connection.
- **The two cells of one line come from two different instants**, each the
  first access log of its own connection. Do not subtract one from the other
  and read the difference as a network asymmetry.
- **Pipe (TCP and WebSocket) and the TCP frontend** log once per session, at
  its end, and read both cells then: one sample per connection there too.

`Mux::close`, which logs the streams still in flight when a session is torn
down, asks for the connection's sample if it finds such a stream — a read only
when the connection had logged nothing before — and not at all otherwise.

The history: issue #1339 (question 11) made the HTTP/2 frontend value one per
readiness sweep, issue #1590 made that sample lazy (it had been taken at the
top of every sweep, 7.85 `getsockopt(TCP_INFO)` per H2 request), and the
per-connection sample removed the last per-request reads (about 2 per H1
keep-alive request). See `doc/h2_mux_internals.md` for the measurements.

#### HTTP/2 flood mitigations

Incremented once per connection at the moment the H2 flood detector trips its
threshold and the proxy escalates to `GOAWAY(ENHANCE_YOUR_CALM)`. Every CVE
mitigation in the H2 family (Rapid Reset, MadeYouReset, the CONTINUATION / PING
/ SETTINGS / empty-DATA flood family, oversized header lists, and the generic
`glitch` budget) routes through `ConnectionH2::handle_flood_violation`, which
emits both the contextual log line and the per-kind counter below.

| Metric                                                | Type    | Scope | Description                                                                                                                                                          |
| ----------------------------------------------------- | ------- | ----- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `h2.flood.violation.rst_stream_window`                | counter | proxy | Per-window RST_STREAM rate ceiling exceeded. Generic stream-cancel storm signal — usually a misbehaving client, sometimes Rapid Reset.                               |
| `h2.flood.violation.rst_stream_lifetime`              | counter | proxy | Lifetime received-RST cap exceeded: past the `h2_max_rst_stream_lifetime` floor, the resets received after a response started or on a closed stream outnumber the streams a backend answered (CVE-2023-44487). Pre-response resets are left to the next row. |
| `h2.flood.violation.rst_stream_pre_response_lifetime` | counter | proxy | Pre-response RST cap exceeded: past the `h2_max_rst_stream_abusive_lifetime` floor, more than half of the backend-routed streams were reset before their response. The canonical Rapid Reset signature (CVE-2023-44487). |
| `h2.flood.violation.rst_stream_emitted_lifetime`      | counter | proxy | Peer-provoked server-emitted RST cap exceeded: past the `h2_max_rst_stream_emitted_lifetime` floor, with the same more-than-half pre-response ratio. MadeYouReset mitigation (CVE-2025-8671) — peer kept feeding the server crafted frames that forced it to reset streams. |
| `h2.flood.violation.ping_window`                      | counter | proxy | Per-window PING flood (CVE-2019-9512).                                                                                                                               |
| `h2.flood.violation.ping_lifetime`                    | counter | proxy | Lifetime PING ceiling (200 000, not configurable) exceeded — catches sustained low-rate PING abuse that stays under the windowed cap.                                |
| `h2.flood.violation.settings_window`                  | counter | proxy | Per-window SETTINGS flood (CVE-2019-9515).                                                                                                                           |
| `h2.flood.violation.settings_lifetime`                | counter | proxy | Lifetime SETTINGS ceiling (200 000, not configurable) exceeded.                                                                                                      |
| `h2.flood.violation.empty_data_window`                | counter | proxy | Per-window flood of empty DATA frames (CVE-2019-9518).                                                                                                               |
| `h2.flood.violation.window_update_stream0_window`     | counter | proxy | Per-window flood of unsolicited connection-level (stream 0) `WINDOW_UPDATE` frames past `h2_max_window_update_stream0_per_window`; the two each DATA frame the proxy sends entitles the peer to are not counted. |
| `h2.flood.violation.continuation_per_block`           | counter | proxy | Single header block split across more CONTINUATION frames than the configured cap (CVE-2024-27316).                                                                  |
| `h2.flood.violation.header_size_per_block`            | counter | proxy | Single header block accumulated more bytes than the configured cap (CVE-2024-27316 sibling — header overflow).                                                       |
| `h2.flood.violation.glitch_window`                    | counter | proxy | Generic anomaly budget exceeded (unknown SETTINGS, WINDOW_UPDATE on closed stream, other low-severity protocol drift).                                               |

`h2.flood.stream_refused` (counter, proxy) is incremented once per new stream
refused with `RST_STREAM(REFUSED_STREAM)` because its connection is past
`h2_stream_refusal_percent` of the pre-response cap's floor. The connection
stays open; a rising rate is the early warning before
`h2.flood.violation.rst_stream_pre_response_lifetime`.

#### Protocol upgrade failures

Incremented when a session fails to transition between protocol phases:

| Metric                           | Type    | Scope | Description                                                |
| -------------------------------- | ------- | ----- | ---------------------------------------------------------- |
| `http.upgrade.expect.failed`     | counter | proxy | HTTP: PROXY protocol expect → mux transition failed        |
| `http.upgrade.h2c.failed`        | counter | proxy | HTTP: h2c preface sniff → mux transition failed (stream or H2 buffer allocation) |
| `http.upgrade.mux.failed`        | counter | proxy | HTTP: mux protocol upgrade failed                          |
| `http.upgrade.ws.failed`         | counter | proxy | HTTP: WebSocket upgrade failed                             |
| `https.upgrade.expect.failed`    | counter | proxy | HTTPS: PROXY protocol expect → handshake transition failed |
| `https.upgrade.handshake.failed` | counter | proxy | HTTPS: TLS handshake → mux transition failed               |
| `https.upgrade.mux.failed`       | counter | proxy | HTTPS: mux protocol upgrade failed                         |
| `https.upgrade.wss.failed`       | counter | proxy | HTTPS: WebSocket over TLS upgrade failed                   |
| `tcp.upgrade.pipe.failed`        | counter | proxy | TCP: pipe protocol upgrade failed                          |
| `tcp.upgrade.send.failed`        | counter | proxy | TCP: PROXY protocol send transition failed                 |
| `tcp.upgrade.relay.failed`       | counter | proxy | TCP: PROXY protocol relay transition failed                |
| `tcp.upgrade.expect.failed`      | counter | proxy | TCP: PROXY protocol expect transition failed               |
| `tcp.upgrade.sni_preread.failed` | counter | proxy | TCP: SNI-preread → pipe / PROXY-protocol-send transition failed (see below) |

#### TCP SNI preread (passthrough routing)

Emitted by the SNI+ALPN preread routing feature
([#1279](https://github.com/sozu-proxy/sozu/issues/1279)) on a TCP listener
with at least one `hostname`-scoped frontend. `tcp.sni_preread.active` is a
gauge and is guaranteed not to underflow: it is incremented exactly once per
session entering the preread state and decremented exactly once on whichever
of its three mutually-exclusive exits fires (reject / upgrade-to-backend /
teardown). A bare TCP health check (connect then close, zero bytes sent) is
**not** counted in any `rejected.*` reason — see the reject-policy note in
[Options specific to TCP listeners](#options-specific-to-tcp-listeners).

| Metric                                          | Type    | Scope | Description                                                                            |
| ------------------------------------------------ | ------- | ----- | --------------------------------------------------------------------------------------- |
| `tcp.sni_preread.routed`                          | counter | proxy | A cluster was chosen from the ClientHello's SNI (+ optional ALPN)                       |
| `tcp.sni_preread.active`                          | gauge   | proxy | Sessions currently prereading. Never underflows                                        |
| `tcp.sni_preread.duration`                        | time    | proxy | Wall-clock time spent prereading, recorded on every exit (including the defensive upgrade-time early-return paths, which record it immediately rather than waiting on the `active` decrement, since the latter may only land later, in `close()`) |
| `tcp.sni_preread.rejected.not_tls`                | counter | proxy | First TLS record's `ContentType` wasn't `handshake`                                    |
| `tcp.sni_preread.rejected.malformed_record`       | counter | proxy | Bad TLS record framing (declared length lies, or a non-handshake record interrupts an in-progress hello) |
| `tcp.sni_preread.rejected.malformed_handshake`    | counter | proxy | Not a ClientHello, or a length-prefixed field inside it lies about the bytes available |
| `tcp.sni_preread.rejected.fragmented`              | counter | proxy | The preread deadline (`sni_preread_timeout`) fired before a terminal verdict            |
| `tcp.sni_preread.rejected.too_large`               | counter | proxy | The ClientHello failed to complete within `sni_preread_max_bytes` (the preread never reads past the cap; a hello that completes within it routes even when coalesced bytes follow) |
| `tcp.sni_preread.rejected.no_sni`                  | counter | proxy | The `server_name` extension was absent, empty, or its `host_name` entry missing         |
| `tcp.sni_preread.rejected.ech_outer_absent`        | counter | proxy | Encrypted Client Hello (`0xfe0d`) was present with no usable outer SNI — distinct from `no_sni` |
| `tcp.sni_preread.rejected.sni_unmatched`           | counter | proxy | The normalized SNI matched no configured `hostname` on this listener                    |
| `tcp.sni_preread.rejected.alpn_unmatched`          | counter | proxy | The SNI matched a route but no entry's `alpn` accepted the client's offer (and no catch-all was present) |
| `tcp.sni_preread.rejected.proxy_header_invalid`    | counter | proxy | The inbound PROXY-v2 header (on an `expect_proxy` listener) failed to parse, or is too short for the addresses it announces |
| `tcp.sni_preread.rejected.front_closed`            | counter | proxy | The frontend closed before a decision was reached (bytes were seen; a bare zero-byte health check is silent, not counted here) |

See `crates/proto/src/protocol/tcp_preread/LIFECYCLE.md` for the full state lifecycle,
the four `proxy_protocol` handoff paths out of preread, and the reasoning
behind each reject reason.

> **`tcp.infinite_loop.error` on an SNI-routed listener.** Before
> [#1373](https://github.com/sozu-proxy/sozu/issues/1373), a session whose
> client coalesced its ClientHello with the first payload bytes — a TLS client
> writing a large request in one go — kept the frontend selected as readable
> while its backend was still connecting, even though a routed preread
> deliberately reads nothing more. The event loop re-entered that dispatch
> until the limit of 100 000 passes was reached: the worker logged
> `Handling session went through 100000 iterations, there's a probable infinite
> loop bug, closing the connection`, incremented `tcp.infinite_loop.error`, and closed a healthy
> connection that had delivered none of the client's bytes. The symptom is a
> `tcp.infinite_loop.error` rising in step with `tcp.sni_preread.routed` while
> `tcp.read.error` and `tcp.write.error` stay flat. Nothing to configure: the fix is in the datapath,
> and the wider the gap between a fast client and a slow backend connect, the
> more often the old behaviour fired.

#### Socket and I/O errors

| Metric                             | Type    | Scope | Description                                                                             |
| ---------------------------------- | ------- | ----- | --------------------------------------------------------------------------------------- |
| `socket.write.infinite_loop.error` | counter | proxy | TCP socket write loop safety breaker triggered                                          |
| `tcp.read.error`                   | counter | proxy | Read or splice that failed on a plain TCP socket, frontend or backend, with an error other than a peer reset (`tcp.read.reset`) or a refused connection: a peer that stopped answering, for instance |
| `tcp.read.reset`                   | counter | proxy | Peer reset seen by a plain TCP read or splice from the socket                           |
| `tcp.write.error`                  | counter | proxy | Write or splice that failed on a plain TCP socket, a peer reset met by a `send` included (one met by a splice is in `tcp.write.reset` alone) |
| `tcp.write.reset`                  | counter | proxy | Peer reset seen by a plain TCP write or splice to the socket                            |
| `tcp.infinite_loop.error`          | counter | proxy | TCP session event loop safety breaker triggered                                         |
| `rustls.read.error`                | counter | proxy | TLS frontend read that failed: an error of the socket other than a peer reset (`rustls.read.reset`), or, after the handshake, a record that does not decrypt or parse or a fatal alert from the client. A handshake that fails on what the client sent is in `tls.handshake.failed.*` |
| `rustls.read.reset`                | counter | proxy | Peer reset seen by a TLS frontend read, during the handshake or after it                |
| `rustls.write.error`               | counter | proxy | TLS write error, a peer reset included                                                  |
| `rustls.write.reset`               | counter | proxy | Peer reset seen by a TLS frontend write, during the handshake or after it               |
| `rustls.read.infinite_loop.error`  | counter | proxy | TLS read loop safety breaker triggered                                                  |
| `rustls.write.infinite_loop.error` | counter | proxy | TLS write loop safety breaker triggered                                                 |

A peer reset is a client or backend that aborts its connection with a TCP RST
instead of closing it cleanly: `ECONNRESET` (or `ECONNABORTED`) from the
`recv`, `send` or `splice` that meets it. It is not necessarily an error, so
the four `*.reset` counters report it on its own; the session still closes
exactly as before. The kernel reports the reset to one syscall only, so each
reset is counted once, on the read or the write side, whichever met it first.
A reset that reaches Sōzu only as a hang-up event, on a session that then
closes without reading or writing, is not counted: learning that it was a
reset would take an extra `getsockopt(SO_ERROR)` per closing session.

#### UDP

Emitted by `protocol = "udp"` listeners. `udp.active_flows` is a gauge and is
guaranteed not to underflow on close / timeout / shed / error paths.

| Metric                   | Type    | Scope            | Description                                                                                                                          |
| ------------------------ | ------- | ---------------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| `udp.datagrams.in`       | counter | proxy            | Client datagrams forwarded to a backend. The ones Sōzu drops on arrival are in `udp.datagrams.dropped`                              |
| `udp.datagrams.out`      | counter | proxy            | Backend datagrams returned to the client                                                                                           |
| `udp.bytes.in`           | counter | proxy            | Payload bytes of the datagrams counted in `udp.datagrams.in`, without the PROXY protocol header Sōzu adds                           |
| `udp.bytes.out`          | counter | proxy            | Payload bytes of the datagrams counted in `udp.datagrams.out`                                                                      |
| `udp.active_flows`       | gauge   | proxy            | Currently tracked flows (one connected upstream socket each). Never underflows                                                     |
| `udp.flows.created`      | counter | proxy            | Flows admitted and tracked                                                                                                          |
| `udp.flows.evicted`      | counter | proxy            | Flows torn down (idle timeout / `responses` reached / `requests` reached / drain / listener removal or soft-stop / an admitted flow whose upstream connect failed or found no backend / displaced from a full table) |
| `udp.flows.evicted.table_full` | counter | proxy      | Flows that were not yet a conversation and gave their slot to a new flow because the table was at `max_flows` (also counted in `udp.flows.evicted`). One per new flow admitted on a full table. See [A full UDP flow table](#a-full-udp-flow-table) |
| `udp.flows.shed`         | counter | proxy            | New flows dropped: at the `max_flows` cap when every flow of the table is a conversation (or the table is over a cap that was lowered), at a per-source flow limit, or on `EMFILE`/`ENFILE`. No existing flow is closed for a flow counted here |
| `udp.flows.shed.source_limit` | counter | proxy       | New flows dropped at the cluster's `max_connections_per_ip` / `max_connections_per_subnet` flow limit (also counted in `udp.flows.shed`) |
| `udp.datagrams.dropped`  | counter | proxy            | Datagrams dropped on arrival or lost on their way out: the sum of the reasons in the next row. One lost on its way out (`wq_full`, `send_error`, and `unknown_flow` when its socket is gone) is also in `udp.datagrams.in` or `udp.datagrams.out`, which count a datagram before it is sent |
| `udp.datagrams.dropped.<reason>` | counter | proxy    | Datagrams dropped for one reason: `invalid` (empty), `truncated` (larger than `max_rx_datagram_size`), `no_backend` (no cluster on the listener, or no backend to send to), `shed` (it would have opened a flow over a limit, or on a worker that is stopping), `unknown_flow` (its flow or its socket is gone), `wq_full` (too many datagrams already waited for the same socket to become writable), `send_error` (the system refused to send it, or the machine of the backend did because nothing listens on that port; several refusals in a row may count for one) |
| `udp.backend.health`     | counter | proxy            | Transitions seen by the `udp.health` probers: a backend marked UP or DOWN. The `backend.available` gauge says which backends are up    |
| `udp.flow.duration`      | time    | proxy            | Flow lifetime, from admission to teardown                                                                                          |

#### Other

| Metric                         | Type    | Scope            | Description                                                  |
| ------------------------------ | ------- | ---------------- | ------------------------------------------------------------ |
| `http.infinite_loop.error`     | counter | proxy            | HTTP event loop safety breaker triggered                     |
| `http.mux.loop_budget_yield`   | counter | proxy            | HTTP session paused at its loop iteration budget while moving bytes; the event loop resumes it after the next poll (not an error) |
| `http.failed_backend_matching` | counter | proxy            | Frontend matched but no backend could be selected            |
| `http.path_divergence`         | counter | proxy            | Request answered 400 because a reading of its path (a canonical form or a partial normalization, after one of the decodings of its escapes, of the path as sent or as a WHATWG URL parser leaves it) selects another frontend than the path as received, which selected one (a path that selects no frontend is answered 404 and not checked), or because its path does not start with `/` (other than an empty path, a bare query and `OPTIONS *`) (see "Non-canonical request paths"); not counted in `http.failed_backend_matching`. Increment site: `crates/proto/src/protocol/mux/router.rs` |
| `http.early_response_close`    | counter | proxy            | Never emitted since 2.0.0: `http.close.request_incomplete` counts a response that ends before its request |
| `http.close.request_incomplete` | counter | proxy          | H1 client connection closed because the response completed before the request was received whole (the rest of the body is never read as a request; it is drained and dropped for up to `request_timeout` and 4 MiB before the close) |
| `http.forwarded_malformed_elided` | counter | proxy          | Client `Forwarded` line removed as not RFC 7239 §4, once per line (`both` and `rfc7239` only) |
| `http.client_forwarding_header_elided` | counter | proxy     | Client forwarding header removed because the listener sets `elide_client_forwarding_headers`, once per field |
| `http.trusting.x_proto`        | counter | proxy            | Request had an existing `X-Forwarded-Proto` header (trusted) |
| `http.trusting.x_proto.diff`   | counter | proxy            | Trusted `X-Forwarded-Proto` differed from actual protocol    |
| `http.trusting.x_port`         | counter | proxy            | Request had an existing `X-Forwarded-Port` header (trusted)  |
| `http.trusting.x_port.diff`    | counter | proxy            | Trusted `X-Forwarded-Port` differed from actual port         |
| `pipe.errors`                  | counter | proxy            | Pipe/WebSocket protocol errors                               |
| `proxy_protocol.errors`        | counter | proxy            | PROXY protocol v2 parsing and framing errors                 |
| `proxy_protocol.untrusted_source` | counter | proxy         | Connections closed when accepted because their peer is not in the listener's `proxy_protocol_trusted_sources` |
| `unsent-access-logs`           | counter | proxy            | Access log entries that could not be sent                    |
| `access_logs.count`            | counter | cluster, backend | Access log entries emitted per cluster/backend               |

### Example of external services

- [statsd](https://github.com/etsy/statsd)
- [grad](https://github.com/geal/grad)

## OpenTelemetry (traceparent passthrough)

The `opentelemetry` compile-time feature flag enables **W3C Trace Context
passthrough**: Sōzu parses, generates, and forwards `traceparent` headers across
the proxy hop, and records the trace identifiers in its access logs. The feature
name is historic — the implementation is intentionally a propagator only. There
is no OpenTelemetry SDK dependency, no span lifecycle, and no OTLP exporter. See
"Out of scope" below.

### Enabling

Build Sōzu with the `opentelemetry` feature:

```bash
cargo build -p sozu --release --features opentelemetry
```

Or in `Cargo.toml`:

```toml
[dependencies]
sozu-lib = { path = "crates/lib", features = ["opentelemetry"] }
```

### How it works

When the `opentelemetry` feature is enabled, Sōzu acts as a **trace context
propagator** for both HTTP/1.1 and HTTP/2 frontends. The kawa H1 editor
(`crates/proto/src/protocol/kawa_h1/editor.rs`) runs on every request, including those
decoded from HPACK on the H2 mux path (`crates/proto/src/protocol/mux/pkawa.rs` calls
back into the same editor). On the wire the H2 backend leg re-encodes the
rewritten `traceparent` via `H2BlockConverter`.

1. **Incoming request with `traceparent` header**: Sōzu parses the W3C
   traceparent (format: `00-<trace_id>-<parent_id>-<flags>`), preserves the
   trace ID, generates a new span ID for the Sōzu hop, and rewrites the header
   before forwarding to the backend.

2. **Incoming request without `traceparent` header**: Sōzu generates a new
   random trace ID and span ID, and injects a `traceparent` header into the
   request before forwarding.

3. **`tracestate` header**: Preserved if a valid `traceparent` is present.
   Elided if no `traceparent` accompanies it (per W3C spec).

4. **Access logs**: The trace context (trace ID, span ID, parent span ID) is
   included in access log entries and in the protobuf `AccessLog` message,
   enabling correlation between Sōzu access logs and distributed traces in your
   observability platform.

### Access log fields

When OpenTelemetry is enabled, access logs include:

| Field            | Format                   | Description                                            |
| ---------------- | ------------------------ | ------------------------------------------------------ |
| `trace_id`       | 32 hex characters        | W3C trace ID (propagated or generated)                 |
| `span_id`        | 16 hex characters        | Sōzu-generated span ID for this hop                    |
| `parent_span_id` | 16 hex characters or `-` | Parent span ID from incoming `traceparent`, if present |

A request that Sōzu answers before it has read its whole head, such as a 400 or a
408, has no trace: these fields are absent, and a text access log says `None`.

### Out of scope

The `opentelemetry` feature is intentionally narrow. It does NOT:

- Pull `opentelemetry`, `opentelemetry-sdk`, `opentelemetry-otlp`, or
  `tracing-opentelemetry` as dependencies. The feature gate (`crates/lib/Cargo.toml`)
  wires no extra crates.
- Emit spans. There is no `Span::start`/`Span::end`, no in-process exporter, no
  OTLP/gRPC client. Use your access log pipeline to feed Jaeger, Tempo,
  Honeycomb, or Datadog with the per-request trace identifiers.
- Honour the sampled-flag bit of incoming `traceparent`. Today the rewritten
  header is always emitted with `-01` (sampled). Downstream backends that
  respect the sampled flag will see every request as sampled.
- Provide runtime configuration. The feature is selected at compile time only.

A real span model and an OTLP exporter are tracked separately and would land as
their own feature flag rather than expanding the scope of `opentelemetry`.

## PROXY Protocol

When a network stream goes through a proxy, the backend server will only see the
IP address and port used by the proxy as client address. The real source IP
address and port will only be seen by the proxy. Since this information is
useful for logging, security, etc, the
[PROXY protocol](https://www.haproxy.org/download/1.8/doc/proxy-protocol.txt)
was developed to transmit it to backend servers. With this protocol, after
connecting to the backend server, the proxy will first send a small header
indicating the client IP address and port, and the proxy's receiving IP address
and port, and will then send the stream from the client.

Sōzu support the _version 2_ of the `PROXY protocol` in three configurations:

- "send" protocol: Sōzu, in TCP proxy mode, will send the header to the backend
  server
- "expect" protocol: Sōzu receives the header from a proxy, interprets it for
  its own logging and metrics, and uses it in HTTP forwarding headers
- "relay" protocol: Sōzu, in TCP proxy mode, can receive the header, and
  transmit it to a backend server

More information here:
[proxy-protocol spec](https://www.haproxy.org/download/1.8/doc/proxy-protocol.txt)

### Configuring Sōzu to _expect_ a PROXY Protocol header

Configures the client-facing connection to receive a PROXY protocol header
before any byte sent by the client is read from the socket.

```txt
                           send PROXY                    expect PROXY
                           protocol header               protocol header
    +--------+
    | client |             +---------+                   +------------+      +-----------+
    |        |             | proxy   |                   | Sozu       |      | upstream  |
    +--------+  ---------> | server  |  ---------------> |            |------| server    |
   /        /              |         |                   |            |      |           |
  /________/               +---------+                   +------------+      +-----------+
```

It is supported by HTTP, HTTPS and TCP proxies.

The header may carry IPv4 or IPv6 addresses. A header of another address family,
`AF_UNIX` included, closes the connection and is counted in
`proxy_protocol.errors`, or in `tcp.sni_preread.rejected.proxy_header_invalid` on
a TCP listener that reads the ClientHello for SNI. A header without an address
(the family `AF_UNSPEC`, or the `LOCAL` command that a load balancer sends for
its own health checks) is accepted on a TCP listener, where the client is then
the peer of the connection. An HTTP or HTTPS listener closes the connection.

_Configuration:_

```toml
[[listeners]]
protocol = "http"
address = "0.0.0.0:80"
expect_proxy = true
```

### Restricting who may send a PROXY protocol header

A PROXY protocol header is not authenticated. A listener with
`expect_proxy = true` reads one from whoever connects to it, and from then on
the address the header carries **is** the client address: in the access log,
in `X-Forwarded-For`, `Forwarded` and `X-Real-IP`, for `max_connections_per_ip`
and `max_connections_per_subnet`, for client-address load balancing, and
towards the backend. A peer that can reach such a listener directly can
therefore be taken for any address it likes, and a fresh one per connection
defeats every per-address limit. The PROXY protocol specification leaves the
control to the receiver: "The receiver SHOULD ensure proper access filtering
so that only trusted proxies are allowed to use this protocol".

By default Sōzu applies no such filter: the listener must be reachable by the
trusted load balancer only (private network, firewall). To have Sōzu enforce
it, name the load balancers on the listener:

```toml
[[listeners]]
protocol = "https"
address = "0.0.0.0:443"
expect_proxy = true
# only these peers may send the PROXY protocol header
proxy_protocol_trusted_sources = ["192.0.2.7", "10.0.0.0/8", "fd00:1234::/48"]
```

- Available on `tcp`, `http` and `https` listeners, and only together with
  `expect_proxy = true`: a list on a listener that reads no header is refused
  when the configuration is loaded, and a `udp` listener refuses the key.
- A connection from a peer outside the list is closed when it is accepted,
  before a session, a buffer or a TLS handshake is spent on it. The peer reads
  an end of stream, or a reset if it had already sent bytes. Sōzu does not fall
  back to treating it as a direct client: a listener with `expect_proxy` serves
  proxies only.
- Each refusal counts in `proxy_protocol.untrusted_source`. The first one
  after the list is set is logged at `warn` level with the peer address, which
  is how a load balancer missing from the list shows up; the next ones are
  logged at `debug` level only, since the peer chooses how often it is refused.
- Unset or empty, the default: any peer may send the header, exactly as before
  the key existed.
- Entries are IPv4 or IPv6 addresses, or networks in CIDR notation, at most
  1024 per listener. The syntax is strict, since a typo in an allow-list fails
  without a word: a network must be written with its host bits at zero
  (`10.1.2.3/8` is refused, `10.0.0.0/8` is what to write), a host name is
  refused, and so is an IPv4-mapped IPv6 network (`::ffff:10.0.0.0/104`).
  Write the IPv4 form: an IPv4 peer is matched as IPv4 even when a dual-stack
  socket reports it as `::ffff:a.b.c.d`. One bad entry refuses the whole
  listener.
- The match is on the address of the TCP peer, so name the hop that connects to
  Sōzu, not the clients behind it. On a TCP listener it covers every way a
  header is read: a cluster that expects or relays one, and the SNI preread.
- At runtime, `sozu listener {tcp,http,https} update --address <addr>
  --proxy-protocol-trusted-sources 192.0.2.7,10.0.0.0/8` replaces the list and
  `--clear-proxy-protocol-trusted-sources` empties it. The change applies to
  connections accepted from then on; a session already open is left alone.
  Turning `expect_proxy` off on a listener that holds a list is refused unless
  the same command clears the list. As for every listener key but the mTLS
  policy, `sozu reload` does not apply a change made to the key of a listener
  that is already running: use the `update` command.

This does not make the content of a header from a trusted source any more
checked than before: Sōzu still believes what a listed load balancer says.

### Configuring Sōzu to _send_ a PROXY Protocol header to an upstream backend

Send a PROXY protocol header over any connection established to the backends
declared in the cluster.

```txt
                           send PROXY
    +--------+             protocol header
    | client |             +---------+                +-----------------+
    |        |             | Sozu    |                | proxy/upstream  |
    +--------+  ---------> |         |  ------------> | server          |
   /        /              |         |                |                 |
  /________/               +---------+                +-----------------+
```

_Configuration:_

```toml
[[listeners]]
protocol = "tcp"
address = "0.0.0.0:81"

[clusters]
[clusters.NameOfYourTcpCluster]
protocol = "tcp"
send_proxy = true
frontends = [
  { address = "0.0.0.0:81" }
]
backends = [
  { address = "127.0.0.1:1026" }
]
```

NOTE: Only for TCP clusters (HTTP and HTTPS proxies will use the forwarding
headers).

The header carries the address of the client as source. Its destination is the
`public_address` of the listener when the key is set, otherwise the local address
of the client's connection. Behind a NAT or a load balancer the local address is
a private one, so set `public_address` when the backend needs the address the
client reached. One header holds addresses of a single IP family: for a client of
the other family than `public_address`, the local address is announced. For an
IPv4 client that a listener bound to `[::]` accepted, an IPv4 `public_address` is
written in its IPv4-mapped form, as the client address is.

A listener with `expect_proxy = true` relays the header that it receives (see
below). One case still sends a new header: a cluster added at runtime with
`sozu cluster add --send-proxy`, without `--expect-proxy`, that such a listener
calls for a server name (`sni`). The new header names the client of the header
that Sōzu received and, unless the listener has a `public_address`, its
destination. When the received header has no address, it names the two ends of the
connection.

UDP clusters have the same rule, with their own key: see `send_proxy_protocol` in
the settings of UDP clusters.

### Configuring Sōzu to _relay_ a PROXY Protocol header to an upstream

Sōzu will receive a PROXY protocol header from the client connection, check its
validity and then forward it to an upstream backend. This allows for chains of
reverse-proxies without losing the client connection information.

```txt
                           send PROXY                       expect PROXY               send PROXY
                           protocol header                  protocol header            protocol header
    +--------+
    | client |             +---------+                      +------------+             +-------------------+
    |        |             | proxy   |                      | Sozu       |             | proxy/upstream    |
    +--------+  +--------> | server  |  +-----------------> |            | +---------> | server            |
   /        /              |         |                      |            |             |                   |
  /________/               +---------+                      +------------+             +-------------------+
```

_Configuration:_

This only concerns TCP clusters (HTTP and HTTPS proxies can work directly in
expect mode, and will use the forwarding headers).

```toml
[[listeners]]
protocol = "tcp"
address = "0.0.0.0:80"
expect_proxy = true

[clusters]

[clusters.NameOfYourCluster]
protocol = "tcp"
send_proxy = true
frontends = [
  { address = "0.0.0.0:80" }
]
backends = [
  { address = "127.0.0.1:1026" }
]
```
