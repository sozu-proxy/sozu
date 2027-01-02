# Configuring sozu via command line

The sozu executable can be used to start the proxy, and configure it: adding new backend servers, reading metrics, etc.
It talks to the currently running proxy through a unix socket.

You can specify its path by adding to your `config.toml`:

```toml
command_socket = "path/to/your/command_folder/sock"
```

A command writes its own log lines to its standard output, at the `log_level` of the configuration. It never opens `log_target` or `access_logs_target`, which are where the proxy writes: a command typed by root creates no log file and follows no symbolic link there. Only [the companion connectors](#run-a-companion-connector), [the exporter for Prometheus](#serve-the-metrics-to-prometheus) and [the exporter for Apache Pulsar](#publish-the-events-of-the-backends), which run as services, write there. `sozu config check` reads the two targets without opening them; what it can and cannot tell of them is in [`configure.md`](configure.md#privacy-note-on-logs-and-retention). It also writes on its standard error the warnings that the proxy logs about its configuration file when it starts, which no other command repeats.

## Add a cluster with an http and https frontends

First you need to create a new cluster with an id and a load balancing policy (`round_robin`, `random`,
`power_of_two`, `least_loaded`, `hrw` or `maglev`):

```bash
sozu --config /etc/sozu/config.toml cluster add --id <my_cluster_id> --load-balancing-policy round_robin
```

`hrw` and `maglev` pin each client to one backend, keyed on its source IP (on a
UDP cluster, the source IP or source IP and port, per its `affinity_key`). On an
HTTP/HTTPS cluster, `--affinity-header <name>` or `--affinity-cookie <name>` keys
it on that request header or cookie instead, falling back to the source IP when a
request does not carry it:

```bash
sozu --config /etc/sozu/config.toml cluster add --id <my_cluster_id> --load-balancing-policy hrw --affinity-header X-Tenant
```

`--shard-percent <1..=100>` shuffle-shards the cluster: each client is served by
the top `max(2, ceil(percent × N / 100))` backends of the HRW ranking of its key,
and the load-balancing policy picks inside that shard. `--shard-min-backends`
(default 8) is the backend count from which sharding applies, and
`--shard-strict` answers 503 instead of spilling over when a client's whole
shard is down (see "Shuffle sharding" in `doc/configure.md`):

```bash
sozu --config /etc/sozu/config.toml cluster add --id <my_cluster_id> --load-balancing-policy least_loaded --shard-percent 25
```

To create a cluster with HTTP/2 backend connections enabled:

```bash
sozu --config /etc/sozu/config.toml cluster add --id <my_cluster_id> --load-balancing-policy round_robin --http2
```

It won't show anything but you can verify that the cluster has been added successfully by querying sozu:

```bash
sozu --config /etc/sozu/config.toml cluster list
```

Then you need to add a backend:

```bash
sozu --config /etc/sozu/config.toml backend add --address 127.0.0.1:3000 --backend-id <my_backend_id> --id <my_cluster_id>
```

The cluster must exist first: a backend belongs to its cluster, and adding one
to a cluster that was never added, or was removed, is refused with
`Backend names a cluster that does not exist (cluster_id_bytes=<n>); add the cluster first`.
A frontend may still be added before its cluster.

A backend is identified by its backend id and address together. Two backends
of a cluster may share an address under distinct ids (an A/B variant, for
instance): `backend remove --id <cluster_id> --backend-id <id> --address <address>` removes only
the backend with that id at that address, from the saved state and from the
workers alike, and the other one keeps taking traffic.

A backend listening on a UNIX domain socket takes `--unix-path` with an
absolute path, or `@name` for a Linux abstract socket. `--address` is then
only its identity, unique in the cluster, and is never dialed (see "UNIX
domain socket backends" in `doc/configure.md`):

```bash
sozu --config /etc/sozu/config.toml backend add --address 127.0.0.1:10001 --unix-path /run/app/http.sock --backend-id <my_backend_id> --id <my_cluster_id>
```

`--max-connections <n>` caps the connections each worker keeps open to the
backend: at its cap it takes no new connection until one closes, and when every
usable backend of the cluster is at its cap, HTTP answers 503 and TCP closes.
Without the option the backend inherits the cluster's
`--max-connections-per-backend` given to `cluster add` (unlimited when that is
unset or `0`); `--max-connections 0` makes it unlimited whatever the cluster
default. The bound a backend sees is `worker_count × n` (see "Per-backend
connection caps" in `doc/configure.md`):

```bash
sozu --config /etc/sozu/config.toml cluster add --id <my_cluster_id> --load-balancing-policy least_loaded --max-connections-per-backend 64
sozu --config /etc/sozu/config.toml backend add --address 127.0.0.1:3001 --backend-id <my_backend_id> --id <my_cluster_id> --max-connections 16
```

`--weight <n>`, from `0` to `255`, is the share of the traffic of the backend
against the other backends of its cluster. Without the option it is `100`, as for
a backend of the configuration file that sets no `weight` (see "load balancing
policies" in `doc/configure.md`).

A command line without this option sent a weight of `0`. A backend that it added
keeps it, also in the saved state, and one of weight `100` beside it gets nearly all
the traffic of the cluster. Before you add a backend to such a cluster, send the
`backend add` of the earlier ones again, or give the new one `--weight 0` too.

Re-sending `backend add` for the same id and address replaces the whole backend
in place, with its weight, sticky id, backup flag, socket path and cap: give again
every option it needs. Re-sending `cluster add` replaces the cluster default: a
`cluster add` without `--max-connections-per-backend` leaves the backends
without a cap of their own unlimited.

### Add http frontend

And an http listener:

```bash
sozu --config /etc/sozu/config.toml listener http add --address 0.0.0.0:80
sozu --config /etc/sozu/config.toml listener http activate --address 0.0.0.0:80
```

The listener accepts connections once it is active. Give `--expect-proxy` to
`listener http add` when what stands in front of Sōzu sends the PROXY protocol
header.

Finally you have to create a frontend to allow sozu to send traffic from the listener to your backend:

```bash
sozu --config /etc/sozu/config.toml frontend http add --address 0.0.0.0:80 --hostname <my_cluster_hostname> id <my_cluster_id>
```

To route only a sub-path of a hostname to this cluster, add `--path-prefix`
(use `--path-regex` or `--path-equals` for the other matching modes, or
`--path-regex-path` and `--path-equals-path` for a regex or an exact value
matched against the path without its query string — see "Path matching
precedence within a frontend" in `doc/configure.md`; a frontend that guards
one exact path wants `--path-equals-path`, since `--path-equals /admin` does
not match `/admin?x`):

```bash
sozu --config /etc/sozu/config.toml frontend http add --address 0.0.0.0:80 --hostname <my_cluster_hostname> --path-prefix /api id <my_cluster_id>
```

To route only the requests that carry a header to a cluster — a canary by
header, for instance — add one `--match-header <match>=<name>[=<value>]` per
predicate, where `<match>` is `exact`, `regex` (anchored at both ends) or
`present` (no value). Every predicate must hold, and the frontend outranks the
predicate-free ones of its hostname that have the same priority:

```bash
sozu --config /etc/sozu/config.toml frontend http add --address 0.0.0.0:80 --hostname <my_cluster_hostname> --match-header exact=X-Canary=always id <my_canary_cluster_id>
```

Predicates are part of the frontend's identity, so `frontend http remove` takes
the same `--match-header` flags. See "Header predicates" in
[`configure.md`](./configure.md) for the full rules. The position is not:
`frontend http remove` removes the frontend at the position it holds, `PRE`,
`POST` or `TREE`.

To have a frontend answer a fixed status itself instead of forwarding — a
broken endpoint fenced off while the rest of the host keeps working — set
`--redirect answer` and `--answer-status`, one of 403, 404, 500 and 503. Use
`deny` in place of `id <my_cluster_id>` for a frontend without a cluster. See
"Frontend redirect, URL rewrite, and custom headers" in
[`configure.md`](./configure.md):

```bash
sozu --config /etc/sozu/config.toml frontend http add --address 0.0.0.0:80 --hostname <my_cluster_hostname> --path-prefix /broken --redirect answer --answer-status 500 id <my_cluster_id>
```

To say which frontend answers when several match a request, add
`--priority <n>`. The highest value answers; a frontend without the option has
the priority 0, and a negative value ranks after it. Raise the frontend that
protects a path, never the open one:

```bash
sozu --config /etc/sozu/config.toml frontend http add --address 0.0.0.0:80 --hostname <my_cluster_hostname> --path-prefix /admin --priority 10 id <my_admin_cluster_id>
```

`frontend https add` takes it too. `frontend http remove` and
`frontend https remove` do not need it. Upgrade the main process and every worker
before you use it. See "Explicit priority" in [`configure.md`](./configure.md).

To change a frontend, its priority for example, use `replace`. No request goes to
another frontend in between, as it would if you removed the frontend and added it
again:

```bash
sozu --config /etc/sozu/config.toml frontend http replace --address 0.0.0.0:80 --hostname <my_cluster_hostname> --path-prefix /admin --required-auth --priority 20 id <my_admin_cluster_id>
```

The whole frontend is replaced: an option that you leave out returns to its default.
**Without `--required-auth`, a protected frontend becomes open.** `sozu --json frontend
list` shows all the settings of a frontend; the table without `--json` does not. The
address, the
hostname, the path, the method and the header predicates name the frontend, which must
exist. Give `--position pre` or `--position post` for a frontend that is not at `TREE`.
To send its requests to another cluster, name the one it has now:

```bash
sozu --config /etc/sozu/config.toml frontend https replace --address 0.0.0.0:443 --hostname <my_cluster_hostname> --current-cluster <my_cluster_id> id <my_new_cluster_id>
```

Upgrade the main process and every worker before the first replacement: an older worker
keeps the old frontend, and the command fails. See "Replacing a frontend" in
[`configure.md`](./configure.md).

To share the requests of a frontend between several clusters, name them with their
weights after `weighted`, in place of `id <my_cluster_id>`. Here 5 requests in 100 go to the
new version. The second command moves the frontend to an even share, without closing a
connection:

```bash
sozu --config /etc/sozu/config.toml frontend http add --address 0.0.0.0:80 --hostname <my_cluster_hostname> weighted <my_cluster_id>=95 <my_new_cluster_id>=5
sozu --config /etc/sozu/config.toml frontend http replace --address 0.0.0.0:80 --hostname <my_cluster_hostname> weighted <my_cluster_id>=50 <my_new_cluster_id>=50
```

A weight of 0 gets no request. `sozu cluster remove` refuses a
cluster as long as a frontend names it this way. Upgrade the main process and every worker
before you use it. See "Sharing the requests of a frontend between clusters" in
[`configure.md`](./configure.md).

### Add https frontend

And an https listener:

```bash
sozu --config /etc/sozu/config.toml listener https add --address 0.0.0.0:443
sozu --config /etc/sozu/config.toml listener https activate --address 0.0.0.0:443
```

It accepts TLS 1.2 and TLS 1.3. To choose, give one `--tls-versions` per
version, `TLS_V12` or `TLS_V13`:

```bash
sozu --config /etc/sozu/config.toml listener https add --address 0.0.0.0:443 --tls-versions TLS_V13
```

Finally you have to create a frontend to allow sozu to send traffic from the listener to your backend:

```bash
sozu --config /etc/sozu/config.toml frontend https add --address 0.0.0.0:443 --hostname <my_cluster_hostname> id <my_cluster_id>
```

## Enable or disable HTTP/2 for backend connections

You can toggle HTTP/2 for backend connections on an existing cluster at runtime:

```bash
sozu --config /etc/sozu/config.toml cluster h2 enable --id <my_cluster_id>
sozu --config /etc/sozu/config.toml cluster h2 disable --id <my_cluster_id>
```

This queries the current cluster configuration, updates the `http2` flag, and re-applies it
to all workers without affecting other cluster settings. The next request to a backend closes
the connections at rest that speak the other version.

## Set the backend connection attempt budget

A request may try `max_connection_attempts` backend connections, the first included, before it
is answered `503` (a TCP session is closed instead); a connection that is refused, times out on `connect_timeout` or reports a
socket error is retried on another backend while attempts remain (5 by default, 1 to 255). See
"Backend connection failover" in `doc/configure.md`.

Per cluster, when the cluster is added or on an existing cluster:

```bash
sozu --config /etc/sozu/config.toml cluster add --id <my_cluster_id> --load-balancing-policy round_robin --max-connection-attempts 3
sozu --config /etc/sozu/config.toml cluster connection-attempts set --id <my_cluster_id> 3
sozu --config /etc/sozu/config.toml cluster connection-attempts unset --id <my_cluster_id>
```

`set` and `unset` query the current cluster configuration and re-apply it with only
`max_connection_attempts` changed, as `cluster h2` does for `http2`; `unset` makes the cluster use
the global budget again. The value is part of the cluster's state and is saved with it.

Globally, on every running worker:

```bash
sozu --config /etc/sozu/config.toml connection-attempts set 5
```

A cluster's own budget takes precedence. The global change is not saved: a worker started later
reads `max_connection_attempts` from the configuration file, so mirror the change there.

## Configure active health checks

```bash
sozu --config /etc/sozu/config.toml cluster health-check set --id <my_cluster_id> --uri /health --accepted-statuses 200-399,404
sozu --config /etc/sozu/config.toml cluster health-check set --id <my_cluster_id> --mode tcp
sozu --config /etc/sozu/config.toml cluster health-check set --id <my_cluster_id> --mode tcp --port 9090
sozu --config /etc/sozu/config.toml cluster health-check set --id <my_cluster_id> --uri /health --method HEAD
sozu --config /etc/sozu/config.toml cluster health-check set --id <my_cluster_id> --uri /health --tls --sni app.internal --ca-file /etc/sozu/backends-ca.pem
sozu --config /etc/sozu/config.toml cluster health-check list
sozu --config /etc/sozu/config.toml cluster health-check remove --id <my_cluster_id>
```

`--mode` is `http` (the default) or `tcp`, which only checks that a TCP connection is
established. `--method` is `GET` (the default) or `HEAD`, in upper case; it is refused with
`--mode tcp`, which sends no request. `--port` probes that port on each backend's
IP address instead of its data port, and is refused for a cluster with a `unix_path`
backend (a UNIX socket has no IP address or port to probe; without `--port` it is probed through its socket). The probe
runs inside TLS with `--tls`, in both modes: it trusts the authorities of `--ca-file`, or the ones
of the system without it, and the certificate must be valid for `--sni`, or for the IP address of the backend without
it. `--verify none` accepts any certificate, and `--alpn` (`http/1.1` or `h2`) chooses the
HTTP version. The probe
timeout is `--probe-timeout` (seconds); `--timeout` is the global
command timeout in milliseconds. See `doc/health_checks.md` for every flag and default.

## Remove a cluster

```bash
sozu --config /etc/sozu/config.toml cluster remove --id <my_cluster_id>
```

Removing a cluster also removes every frontend (HTTP, HTTPS, TCP and UDP) and every backend
that names it, in the main process state and in every worker. A request to one of its
hostnames then gets the listener's 404, unless another cluster's wildcard or catch-all route
also covers that hostname: that route then serves it. A new connection on one of its TCP
listeners is closed. The backend connections at rest close at once, and one that serves a
request, or a TCP or WebSocket session, closes when this ends. A frontend that names no cluster (a deny or answer route) stays, even on the
removed cluster's hostname.

The removal is refused, and changes nothing, while the cluster
[shares the requests of a frontend](configure.md#sharing-the-requests-of-a-frontend-between-clusters)
with others: replace or remove this frontend first.

There is no separate `frontend … remove` or `backend remove` to send afterwards. Sent anyway,
it answers ok and changes nothing, since its object went with the cluster; it never removes an
object another cluster owns, even one that took over the same address, hostname and path. To
serve the cluster again, add the cluster first, then its frontends and backends.

A frontend or backend removal naming a cluster that does not exist, because it was removed or
never added (a typo after `id`, or `id <cluster>` where the route was added with `deny`), gets the
same ok answer and
removes nothing. The answer says so, and names the cluster, or the route with no cluster, that
holds the same key:

```text
nothing to remove: cluster my_clstr does not exist (removed, or never added), and none of its
frontends or backends either; this key belongs to cluster my_cluster, left in place
```

To remove that route, send the removal again with `id <cluster>` for the cluster it names, or
with `deny` for a route with no cluster.

## Close the sessions of a cluster or of a backend

```bash
sozu --config /etc/sozu/config.toml cluster close-sessions --id <my_cluster_id>
sozu --config /etc/sozu/config.toml cluster close-sessions --id <my_cluster_id> --backend-id <my_backend_id>
sozu --config /etc/sozu/config.toml cluster close-sessions --id <my_cluster_id> --address 10.0.0.12:8080
```

Every worker closes the sessions that hold a backend connection to the cluster, connecting or
connected, and those that wait for their next request and whose last one the cluster answered.
It also closes the backend connections of the cluster that are at rest. `--backend-id` and
`--address` narrow it to one backend; given together, a backend
must match both. The configuration does not change: the cluster and its backends keep
routing, so a client that reconnects is served again, by whichever backend the load balancer
picks. To stop routing to a backend, remove it first, then close its sessions.

Each session closes the way a soft stop closes it, without waiting for the rest:

- an HTTP/1.1 session with no request in flight, a TCP session and a WebSocket session close
  at once, even when their listener sets `drain_timeout_seconds`: that drain applies to a soft
  stop only (see "Draining TCP and WebSocket sessions on soft stop" in `doc/configure.md`). The
  access log has a line for each of the last two, with the message `session close`;
- an HTTP/1.1 session with a request in flight finishes it: the response carries
  `Connection: close` only if the backend response headers are not parsed yet (once parsed,
  they go out as received), and the connection closes once it is sent;
- an HTTP/2 session receives a GOAWAY, finishes its open streams and closes. The listener's
  `h2_graceful_shutdown_deadline_seconds` bounds the wait only when it is nonzero; with `0`
  the session drains without bound, as it does on a soft stop.

A session counts as one of the cluster's while it holds a backend connection to it. An HTTP/2
session multiplexing several clusters is closed by a request naming any of them. An HTTP
session that holds none, between two requests, counts for the cluster and the backend that
answered its last one. The backend connections at rest belong to no
session, so they are in neither number below. UDP flows are not closed.

The answer gives, per worker, how many sessions closed at once and how many are draining:

```text
Success: Closed the selected sessions on every worker
Worker 0
3 sessions closed, 1 draining
```

The request is an action, not configuration: it is neither saved by `state save` nor replayed
by `state load` or an upgrade, and a session opened after it is not affected. The main process
and every worker must run a release that knows it: a worker that predates it closes nothing
and does not answer, so the command fails when it times out.

## Check the status of sozu

It shows a list of workers and show information about their statuses.

```bash
sozu --config /etc/sozu/config.toml status
```

## Check which recent orders a running Sōzu knows

After an upgrade of the main process, the workers of the former version serve on until each
is replaced. A worker that does not know a field of an order ignores this field and answers
`OK`: a frontend would be added without its `priority`, for example. This command asks the main
process and each worker what they know:

```bash
sozu --config /etc/sozu/config.toml capabilities
```

Here the worker 0 is one of 2.3.8, which has not been replaced yet:

```
Success: 1 of 2 workers did not say what they know: 0
┌────────────────────────┬──────────────┬──────────────┐
│ capability             │ known by all │ not known by │
├────────────────────────┼──────────────┼──────────────┤
│ https-client-auth      │ no           │ worker 0     │
├────────────────────────┼──────────────┼──────────────┤
…
No answer from worker 0: read it as "knows nothing".
```

- `known by all` is `yes` when the main process and every worker that takes orders said that
  they know it. A worker that stops counts until its last session ends, because it still
  receives the orders.
- **No answer is a "no", for everything that is new since 2.3.8.** A worker of 2.3.8 or before
  does not know the question and says nothing. Then no recent option is safe to use, also one
  that the table does not list, such as `--elide-client-forwarding-headers` or `fail_open`.
- A process that answers knows every option that existed when this command was added, whether
  the table lists it or not.
- A worker that starts in the place of another is not asked yet, and counts as one that did not
  answer. The command waits for `worker_timeout` only when a worker is stuck.
- A main process up to 2.3.8 does not answer either, and the command fails with
  `Timeout is reached`.
- The answer is only true when it is given. Ask again before each change that depends on it.

With `--json`, `main`, each entry of `workers` and `common` hold the list of what they know.
`common` is what everyone knows, and is `null` when a worker did not answer. A number in place
of a name is a capability that is newer than the command.

A program asks the same with the request `QueryCapabilities` of the command socket: see
`Capability` in `crates/command/src/command.proto`.

## Get metrics and statistics

It will show global statistics about sozu, workers and clusters metrics.

```bash
sozu --config /etc/sozu/config.toml metrics get

# two metrics of one cluster, and of its backends
sozu --config /etc/sozu/config.toml metrics get --clusters api --names bytes_in,bytes_out

# one backend, without the others of its cluster
sozu --config /etc/sozu/config.toml metrics get --backends api-0
```

What each filter does is in [metrics.md](metrics.md#retrieving-metrics).

## Query certificates

```bash
# every certificate the main process knows about
sozu --config /etc/sozu/config.toml certificate list

# the certificate with this fingerprint
sozu --config /etc/sozu/config.toml certificate list --fingerprint <hex>

# the certificate Sōzu would present for this host
sozu --config /etc/sozu/config.toml certificate list --domain foo.example.com

# ask the workers instead of the main process (slower)
sozu --config /etc/sozu/config.toml certificate list --domain foo.example.com --workers
```

With `--json`, the answer of the main process also has `by_address`: the names
and the fingerprints of the same certificates, under the address of each HTTPS
listener that holds them.

No list prints a private key: the `key` of a certificate says `[redacted]` with
`--json`, and so does the one of an HTTPS listener in `sozu listener list`. Only
`sozu state save` writes the keys, in a file of mode `0600`.

`--domain` answers **"which certificate would Sōzu present for this host?"**,
not "which certificates carry this exact SAN?". The host is resolved through
the same SNI trie the TLS resolver uses, so a `*.example.com` certificate
answers a query for `foo.example.com`. Consequences of that reading:

- The lookup is **wildcard-aware but not a prefix or substring search.**
  `*.example.com` answers for `foo.example.com`, and not for the apex
  `example.com`, nor for `deep.foo.example.com` — `*` covers exactly one
  label — nor for `.foo.example.com`, whose leftmost label is empty. Regex
  hostname labels resolve the same way they do at handshake.
- The host and the stored certificate names are compared **ASCII
  case-insensitively** (RFC 4343), so `--domain FOO.Example.COM` and
  `--domain foo.example.com` answer identically.
- **At most one certificate per HTTPS listener** comes back, because a trie
  lookup resolves to a single entry — the answer is the union over listeners,
  one entry each. A host served by two certificates on the *same* listener
  therefore reports one of them: the one that expires last (`expired_at` when
  it was given, else the end of its validity), and the one added last when they
  expire together, which is the choice of the workers. Add `--workers` to ask
  the resolver of each worker, for instance when one may have missed an order.
- Passing `--fingerprint` and `--domain` together is not a conjunction:
  `--domain` wins and `--fingerprint` is ignored. The one exception is
  `--fingerprint <hex> --domain <host> --workers`, where the worker answers
  the fingerprint query by **exact SAN equality** on the domain instead
  (`crates/proto/src/server.rs` intercepts any filter carrying a fingerprint). Query
  one filter at a time.

To ask the other question — "which certificates carry this exact SAN?" —
there is no flag today; list everything and filter on `names` with
`--json`.

## Dump and restore state

If sozu configurations (clusters, frontends & backends) are not written in the config file, you can save sozu state to restore it later.

```bash
sozu --config /etc/sozu/config.toml state save --file state.json
```

The main process writes the file, not the CLI. A relative path starts from the directory where the command is typed: the CLI sends the main process an absolute path. The dump holds every TLS private key and every cluster's Basic-auth hashes, so it is written to a new file with mode `0600`, then renamed over the destination. The main process therefore needs write access to the destination's directory, and a destination that exists must be a regular file: a symbolic link is not followed, and a device, a FIFO or a directory is refused.

Then shutdown gracefully sozu:

```bash
sozu --config /etc/sozu/config.toml shutdown
```

A successful soft shutdown reports that workers acknowledged their drain.
A worker stop request that fails or loses its reply makes the command fail,
even if the main can proceed with shutdown. Shutdown diagnostics report exits
proven by a SIGKILL wait status separately from acknowledgements. A soft
shutdown can wait indefinitely for the drain. `shutdown --hard` skips the
drain and applies the timeout.
The commands that apply the timeout wait `--timeout` milliseconds, or `ctl_command_timeout` (30000
by default) when the flag is absent, and `0` disables that timeout. It starts again at each message
of the main process. When a worker does not answer, a `state load` or a `reload` of more than about
2000 entries can outlast the default: the main process gives the workers 10 milliseconds more for each
entry, up to ten times `worker_timeout`.

Overlapping shutdown requests share the active result. A hard shutdown, or a
second `SIGTERM` during drain, escalates a soft shutdown and applies the hard
deadline. Fleet shutdown cancels unfinished worker upgrades and sends each
upgrade client a failure identifying the interrupted worker.
Worker stop failures recorded before escalation remain part of the shared
result. A hard-stop retry after a terminal failure starts a new attempt.

The main queues one terminal reply per accepted shutdown request, even when
several share a command connection. If the response buffer fills, it retries as
the client reads. On the same connection, a retried stop's progress reply
follows any earlier queued failure replies. Once the main is ready to exit,
this flush has a single `worker_timeout` deadline (at least one second), after
which the main closes any remaining command connections.
If the full shutdown message would exceed `max_command_buffer_size`, the
reply keeps its status and uses a shorter message, or empty text on the
smallest channels. The supervisor log records the full failure details.

Custom command-socket clients should wait for a terminal reply before sending
another command, as the CLI does. The server dispatches complete requests in
receive order. Reply frames carry no request ID, and asynchronous commands
can complete in a different order. The main replaces a reply that exceeds
`max_command_buffer_size` with a failure that names this key, and logs it. It
logs and closes a connection if its deferred reply queue exceeds twice that
size, counting identical consecutive replies once. If a main upgrade reports
deferred client replies, let the affected connection drain and retry the
upgrade.

After the worker drain, a replacement retained after failed
batched listener setup goes straight to process exit verification, even with
an open command socket. If its exit is still unconfirmed after one
`worker_timeout` (at least one second), shutdown logs the replacement's
worker ID and keeps the main up. `shutdown --hard` can retry against the same
child. An ordinary stopped worker also holds shutdown open until the main
observes exit, up to the same exit-check deadline when there is a waitable
child or a pidfd. If any exit remains unresolved, the supervisor logs the
worker IDs and the main stays up.

Restart sozu and restore its state:

```bash
sozu --config /etc/sozu/config.toml state load --file state.json
```

You should be able to request your cluster like before the shutdown.

### What a state file may hold

A state file holds configuration: listeners, clusters, frontends, backends, certificates and health checks, which is all `state save` writes. A record that is an order on running workers or a question to them is not configuration, and `state load` skips it: `SoftStop`, `HardStop`, `ReturnListenSockets`, `CloseSessions`, `Logging`, `ConfigureMetrics`, `SetMetricDetail`, `SetMaxConnectionsPerIp`, `SetMaxConnectionsPerSubnet`, `SetMaxConnectionAttempts`, `Status`, `CountRequests` and the `Query…` requests the workers answer. Send those on the command socket instead (`sozu shutdown`, `sozu logging`, `sozu connection-limit`, and so on).

Each skipped record is logged by the main process at `warn` and counted in `config.load_skipped_invalid`, and the client is sent the progress message `load_state: skipped N invalid entries`, which `sozu state load` does not print. The other records of the file are applied, and the final answer counts the workers' acknowledgements of those: a file that held nothing else reports `0 ok messages, 0 errors`. The same holds for the `saved_state` file read at startup, and for the batches `sozu-pulsar-connector` sends.

Releases up to 2.3.8 fanned such a record out to every worker like the configuration around it: one `HardStop` or `SoftStop` record stopped all the workers of the instance that loaded the file.

A record that is not the JSON of an order, or that is longer than six times `max_command_buffer_size`, ends the load: the client gets a failure, the records before it stay applied, and those after it are not read.

### Who may name a file

`state save --file`, `state load --file` and `reload --file` send a path, and it is the main process that opens it, with its own rights: root in the default deployment. The CLI makes a relative path absolute, from the directory where the command is typed; a client of the command socket that sends a relative path names a file in the working directory of the main process. A client that is root, or the user Sōzu runs as, names any path. Any other client that `command_socket_mode` admits (`"0660"` or wider) is confined, or it would borrow those rights to write or read a file it cannot reach by itself:

| Command | Path such a client may name |
|---------|-----------------------------|
| `state save --file` | the `saved_state` file of the configuration |
| `state load --file` | the `saved_state` file of the configuration, or a regular file the client's user owns |
| `reload --file` | the configuration file in use, the one a plain `reload` reads (and a plain `reload` needs no path) |

Anything else is refused before the main process reads, creates or writes anything, with the same message whether or not the path exists, and recorded in the audit log with `error_code=path_not_permitted`. The configured files are opened under the path of the configuration, never under the client's spelling of it. A state file owned by the client is how `sozu-client` batches requests, and keeps working for a connector that runs under its own account. Where the peer's user cannot be read (a platform without `SO_PEERCRED`), a socket only its owner can connect to (`0600`, the default) is taken to be reached by that owner, and a wider one confines every client.

### Watch events

This CLI command:

```bash
sozu --config /path/to/config.toml events
```

prints each event of Sōzu on its standard output, one line each, until it is
stopped:

- a worker saw a backend go down or come back, or a cluster run out of available
  backends or recover;
- a health check found a backend healthy or unhealthy;
- the main process received an order that changes the configuration;
- a worker died without being told to stop (`worker killed`), or the main process
  started one in its place (`worker relaunched`). The line ends with the
  identifier of that worker.

The kinds are the ones of `EventKind` in `crates/command/src/command.proto`. A line
has the date, the process that sent the event (`main`, or the id of a worker)
and what happened:

```
2026-01-02T03:04:05.000006Z 0, backend down, backend=api-0, cluster=api, address=127.0.0.1:8080
2026-01-02T03:04:07.000008Z main, worker killed, backend=, cluster=, address=, worker=0
```

With `--json`, a line is an object with the same information, always under the
same keys:

```json
{"time":"2026-01-02T03:04:05.000006Z","source":"0","kind":"BACKEND_DOWN","cluster_id":"api","backend_id":"api-0","address":"127.0.0.1:8080","worker_id":null,"metric_detail":null}
```

`log_level` and `RUST_LOG` have no effect on the events.

## Run a companion connector

`sozu` has two kinds of commands that run as a service beside the proxy. A
**connector** brings something into Sōzu: it changes its configuration. An
**exporter** gives something of Sōzu to another system and changes nothing: see
[the one for Prometheus](#serve-the-metrics-to-prometheus) and
[the one for Apache Pulsar](#publish-the-events-of-the-backends).

Three companion connectors change the configuration of a running Sōzu, over its
command socket. Each one is a program of its own, and also a command of the
`sozu` binary, when that binary has its feature:

| Command | Feature | What it does |
|---------|---------|--------------|
| `sozu connector acme` | `connector-acme` | Obtains certificates from an ACME server such as Let's Encrypt, renews them and loads them: see [below](#obtain-certificates-from-an-acme-server) |
| `sozu connector pki` | `connector-pki` | Loads the certificates of a directory, and follows its changes |
| `sozu connector pulsar` | `connector-pulsar` | Applies the requests it reads from a Pulsar topic: see [below](#apply-requests-from-a-topic) |

A default build from source has the last two. So do the published packages with
aws-lc-rs: the `-crypto-aws-lc-rs` archives, the Docker image, and the RPM and Arch
packages as their recipes build them by default. The `-crypto-ring` and
`-crypto-openssl` archives have neither, nor does an image or a package built with
ring or OpenSSL: take another one, or run the program of the connector.
`sozu connector acme` is in none of them: build Sōzu from source with
`--features connector-acme`. `sozu connector issuer` and `sozu connector token` are in
none of them either, and are no services: see
[below](#sign-the-tokens-of-the-http-and-admin-connectors).
`sozu --version` names each feature, with `+` when the binary has it. A build with
`--no-default-features` has to name those it wants:

```bash
cargo build -p sozu --release --locked --no-default-features --features jemallocator,simd,crypto-aws-lc-rs,connector-pki
```

Such a feature adds tokio and aws-lc-rs to the binary, also when it is built with
another crypto provider, `crypto-ring` for instance. In a `fips` build, the TLS of
these commands uses the FIPS module of AWS-LC, as that of Sōzu does.

A connector runs until it is stopped: give it a unit of its service manager,
beside the one of the proxy, with `Restart=on-failure`. It takes two files:

- `--config`, or `-c`, is the configuration of Sōzu, as for every command. It
  says where the connector logs, `log_target`, and from which level, `log_level`
  (see [`doc/configure.md`](configure.md#privacy-note-on-logs-and-retention)).
  There is no `-v`, which the programs of their own have, and debug and trace
  lines are never written, whatever `log_level` is.
- `--connector-config`, or `-n`, is the file of the connector. Its key
  `configuration`, in the section `[sozu]`, is the path of Sōzu's configuration
  too, and gives the command socket.

Name the same configuration of Sōzu in both, or the connector logs as one Sōzu and
configures another.

### Load certificates from a directory

This is the connector of `crates/connectors/pki`, in the binary of Sōzu.
[Its README](../crates/connectors/pki/README.md) says when a certificate is
loaded, replaced and removed; start from its
[`example.config.toml`](../crates/connectors/pki/example.config.toml). Fill in its
section `[sentry]` or remove it: the connector does not start with the `dsn` of the
example.

```bash
sozu --config /etc/sozu/config.toml connector pki --connector-config /etc/sozu/connector/pki.toml
```

The account of the connector has to read the private keys of the directory and to
use the command socket.

### Obtain certificates from an ACME server

This is the connector of `crates/connectors/acme`, in the binary of Sōzu. It orders
certificates from an ACME server, Let's Encrypt for example, renews them when two
thirds of their lifetime are over, and loads them into an HTTPS listener. No build has
it by default:

```bash
cargo build -p sozu --release --locked --features connector-acme
```

It proves to the ACME server that you control a domain with a DNS record (the DNS-01
challenge), wildcards included. It adds and removes this record with dynamic updates
signed with a TSIG key (RFC 2136), so the domain has to be in a zone whose primary name
server takes them, such as BIND, Knot DNS or PowerDNS. It answers no other challenge.

Start from its [`example.config.toml`](../crates/connectors/acme/example.config.toml),
which names the staging server of Let's Encrypt.
[Its README](../crates/connectors/acme/README.md) says how to create the TSIG key, what
each key of the file is, when a certificate is renewed, and what the connector does not
do.

```bash
sozu --config /etc/sozu/config.toml connector acme --connector-config /etc/sozu/connector/acme.toml
```

The connector keeps the private keys of its account and of the certificates in its
`state-directory`, which its own account alone can read. It does not start before you
accept the terms of service of the ACME server in its file.

## Sign the tokens of the HTTP and admin connectors

Two connectors are to come: `http`, which will serve a protected HTTP API for one Sōzu,
and `admin`, which will keep the configuration of a cluster of load balancers. Both will
take [Biscuit](https://www.biscuitsec.org) tokens and certificates of one authority.
`sozu connector issuer` signs them, and revokes the tokens. It is the only part that
exists today, with `sozu connector token`. The features of the two connectors,
`connector-http` and `connector-admin`, each add both commands, and no build has them by
default:

```bash
cargo build -p sozu --release --locked --features connector-http
```

It answers and ends. It needs no running Sōzu and reads no configuration of Sōzu: `-c`
changes nothing. Run it on a machine, or at least under an account, that no connector
uses, because it holds the private root key. A connector needs the public root key, and
never the private one:

```bash
sozu connector issuer init --lb-cluster jardin --address admin.example.com
sozu connector issuer member-certificate --member lb-03 --request lb-03.csr --address lb-03.example.com --out lb-03
sozu connector issuer account add alice --role operator --expires 30d --out alice.biscuit
sozu connector issuer show
```

A token is never printed: it goes to the file of `--out`, which only its owner can read.
`--state` names the directory of the keys and of the journal, `/var/lib/sozu-issuer` by
default, and the issuer does not start when another account has a right on it.
`--backend-cluster` keeps an account or a client to some clusters of Sōzu. A token that is
revoked is refused by the instances once they have the next list, which
`sozu connector issuer revocation-list` signs.

A client can give a script less than it holds, without the issuer and without a key.
`sozu connector token attenuate` makes, from the token of a client, one that is good for
some of its instances, operations or backend clusters, or for a shorter time. At least one
of these options is needed, and what they do not name stays as it was. The first token does
not change, and nobody can get back to it from the new one:

```bash
sozu connector issuer client-token --client ci --member lb-03 --allow config:read:backend --allow config:apply:backend --out ci.biscuit
sozu connector token attenuate --token-file ci.biscuit --allow config:read:backend --backend-cluster shop-web --expires 10m --out script.biscuit
sozu connector token show --token-file script.biscuit --root-key lb-03/jardin-1.pub
```

`sozu connector token show` says what a token allows, to whom and until when. Without
`--root-key`, nobody checked that it is true, and the answer says so.

[Its README](../crates/connectors/issuer/README.md) has the other commands, what each
file is, how to restore a copy of the journal, and what the issuer does not do.

## Serve the metrics to Prometheus

`sozu exporter prometheus` answers `GET /metrics` with the metrics of Sōzu, in the
format of Prometheus. This is `sozu-prometheus-connector`, the program of
`crates/connectors/prometheus`, in the binary of Sōzu. A default build from source
has it, and so do [the published packages with aws-lc-rs](#run-a-companion-connector):
`sozu --version` says `+exporter-prometheus` when the binary does. A build with
`--no-default-features` has to name the feature:

```bash
cargo build -p sozu --release --locked --no-default-features --features jemallocator,simd,crypto-aws-lc-rs,exporter-prometheus
```

As the features of the connectors, this one adds tokio and aws-lc-rs to the binary.
The command also runs until it is stopped: give it a unit of its service manager,
with `Restart=on-failure`. It takes two files, which name the same configuration of
Sōzu:

- `--config`, or `-c`, is that configuration. It says where the exporter logs,
  `log_target`, and from which level, `log_level`.
- `--exporter-config`, or `-e`, is the file of the exporter. Its key
  `configuration`, in the section `[sozu]`, gives the command socket. Without this
  option, the exporter looks for its file
  [where `sozu-prometheus-connector` does](../crates/connectors/prometheus/README.md#configure).

Start from
[`example.config.toml`](../crates/connectors/prometheus/example.config.toml). It
listens on `127.0.0.1:3000`, and the examples of the connectors use port 3000 too:
give each service a port of its own when several run on one machine. Fill in its
section `[sentry]` or remove it: the exporter does not start with the `dsn` of the
example.

```bash
sozu --config /etc/sozu/config.toml exporter prometheus --exporter-config /etc/sozu/connector/prometheus.toml
```

Whoever reaches `listening-address` reads the metrics, without authentication:
[the README](../crates/connectors/prometheus/README.md#exposure) says what they
hold and [how often Sōzu is asked](../crates/connectors/prometheus/README.md#scrape-cache).
While Sōzu is stopped, the exporter keeps running: a request to `/metrics` waits 30
seconds for the command socket, then gets an error in JSON and no metrics, with the
status 200.

Each request, a health check included, writes one line of information to
`log_target`: about 6 000 a day for a server that reads the metrics every 15
seconds. The line holds what the client sent: its method, URI, `Host`,
`User-Agent`, `Origin`, `Referer` and `Forwarded`. To leave these lines out and
keep the others, set a filter in the configuration of Sōzu, whose other lines do not
change, or in the variable `RUST_LOG` of the exporter alone:

```toml
log_level = "info,sozu_prometheus_connector::svc::http::server::layer=warn"
```

When the exporter cannot read its own file, or when the `dsn` of `[sentry]` is not
valid, it stops and says why on its standard error, and not in `log_target`. The
journal of systemd has it.

## Exchange with Apache Pulsar

Two commands link Sōzu and a Pulsar topic. `sozu exporter pulsar` publishes the
health events of the backends to a topic, and `sozu connector pulsar` applies the
requests it reads from a topic to Sōzu. Both run until they are stopped: give
each one a unit of its service manager, beside the one of the proxy, with
`Restart=on-failure`. Both write to the `log_target` of Sōzu's configuration (see
[`doc/configure.md`](configure.md#privacy-note-on-logs-and-retention)).
[Run a companion connector](#run-a-companion-connector) says what the second one
shares with the other connectors.

A default build from source has both, and so do
[the published packages with aws-lc-rs](#run-a-companion-connector). A build with
`--no-default-features` has to name the ones you need:

```bash
cargo build -p sozu --release --locked --no-default-features --features jemallocator,simd,crypto-aws-lc-rs,exporter-pulsar,connector-pulsar
```

### Publish the events of the backends

Set `events_socket` in the configuration of Sōzu, and write a file for the
exporter:

```toml
[pulsar]
url = "pulsar+ssl://pulsar.example.com:6651"
token = "..."
# The topic that receives the events
topic = "persistent://tenant/namespace/sozu-events"

# In milliseconds. The two backoff durations are also the shortest and the longest
# wait between two attempts to connect to the events socket.
[pulsar.retry]
timeout = 30_000
keep-alive = 600_000
min-backoff-duration = 100
max-backoff-duration = 10_000
max-retries = 15

# Optional: report the errors to Sentry
# [sentry]
# dsn = "https://key@sentry.example.com/1"
# environment = "production"
```

The section `[pulsar]` takes the same keys as the one of the connector, those for
[the certificate of the broker](../crates/connectors/pulsar/README.md#broker-tls)
included.

```bash
sozu --config /etc/sozu/config.toml exporter pulsar --exporter-config /etc/sozu/exporter.toml
```

Each message is a `BackendEvent` of `crates/command/src/command.proto`, and its
key is the cluster, which keeps the events of one cluster in order.
[`doc/health_checks.md`](health_checks.md#the-dedicated-events-socket) lists the
events and what they carry.

- While Sōzu is stopped, the exporter logs one warning and tries again until the
  socket is there. What happens meanwhile is not published.
- When the events come faster than Pulsar takes them, Sōzu drops some rather than
  wait. The exporter logs how many are missing.
- When it loses the broker, or cannot reach it at its start, the exporter logs an
  error and exits with code 1. The events that come before it runs again are not
  published.

### Apply requests from a topic

This is the connector of `crates/connectors/pulsar`, in the binary of Sōzu.
[Its README](../crates/connectors/pulsar/README.md) says how it batches and
acknowledges the messages, what it does when it loses the broker, and what the
keys mean; start from its
[`example.config.toml`](../crates/connectors/pulsar/example.config.toml), where
`configuration`, in the section `[sozu]`, is the path of Sōzu's configuration.

```bash
sozu --config /etc/sozu/config.toml connector pulsar --connector-config /etc/sozu/pulsar.toml
```

A message is a `Request` of `crates/command/src/command.proto`. Whoever can
publish to the topic configures the proxy. The connector has to run on the
machine of Sōzu, which reads each batch from a file, and under an account that
may use the command socket.

## Live operator TUI (`sozu top`)

The `top` subcommand is a btop/htop-style live dashboard. Build with the
optional `tui` Cargo feature (`cargo build -p sozu --features tui --release`);
`sozu --version` reports `+tui` when the subcommand is linked in. See
[`doc/sozu-top.md`](sozu-top.md) for the full operator guide (panes, key
bindings, skin format, threshold tuning).

```bash
sozu --config /path/to/config.toml top
```

Common flags:

| Flag | Effect |
|------|--------|
| `--refresh-ms <N>` | Data poll cadence in milliseconds (default `1000`). |
| `--detail <DETAIL>` | Cardinality lease level (`process|frontend|cluster|backend`, default `backend`). `frontend` gives the metrics of `process` today. |
| `--lease-ttl-seconds <N>` | Lease TTL, at most `300` (default `60`); auto-renewed at half-TTL. `0` uses the default of the workers. A larger value is an error of the command line. |
| `--skin <NAME>` | Resolve `$XDG_CONFIG_HOME/sozu/skins/<NAME>.toml` (`SOZU_TOP_SKIN` env wins). |
| `--glyphs <MODE>` | Force a glyph mode (`braille|block|tty`); auto-detect by default. |
| `--no-mouse` | Disable SGR mouse capture (helps with multiplexers that mis-route mouse events). |
| `--snapshot <N>`, `--tick-once` | Render N frames / one frame and exit (test affordances). The first frame waits for the metrics of the main process; without any within 5 seconds and a `--refresh-ms`, the exit status is not 0. `--snapshot` takes no terminal control and renders fixed 80x24 frames to stdout. |

Key bindings (operator quick reference; see `doc/sozu-top.md` for the
full list):

- `1`-`7` jumps to OVERVIEW · CLUSTERS · BACKENDS · LISTENERS · CERTS · H2 · EVENTS.
- `Tab` / `Shift-Tab` cycles tabs forward / backward.
- `s` / `S` cycles / reverses the sort column on CLUSTERS and BACKENDS.
- `q` / `Q` / `Ctrl-C` / `F10` quits, `?` / `F1` toggles help.
